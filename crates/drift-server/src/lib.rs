//! HTTP front end for the headless server: the same operations the desktop UI uses, behind a bearer token.
//! Everything of substance lives in drift-core; this file only translates HTTP to those calls.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use drift_core::errors::ApiError;
use drift_core::guard::Adapter;
use drift_core::manager::{GuardStatus, LimitsStatus};
use drift_core::model::{DetailPart, NetworkStatus, Priority, TorrentDetails, TorrentId, TorrentPreview, TorrentView};
use drift_core::netctl::FilterStatus;
use drift_core::queue::Move;
use drift_core::rules::Goal;
use drift_core::search::SearchReport;
use drift_core::service::{AddInput, Service};
use drift_core::settings::Settings;
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::broadcast;
use tower_http::services::{ServeDir, ServeFile};

/// A server-sent event: a name and a JSON payload.
#[derive(Clone, Debug)]
pub struct Event {
    pub name: &'static str,
    pub data: String,
}

impl Event {
    pub fn new(name: &'static str, payload: &impl serde::Serialize) -> Self {
        Self { name, data: serde_json::to_string(payload).unwrap_or_else(|_| "null".into()) }
    }
}

pub struct Shared {
    pub svc: Arc<Service>,
    pub token: String,
    pub events: broadcast::Sender<Event>,
    pub guard: Mutex<GuardStatus>,
    /// Served at `/` when set (the built web UI).
    pub ui_dir: Option<PathBuf>,
    /// Turns true when the server is about to stop: the event streams end, which would keep it running otherwise.
    pub stopping: tokio::sync::watch::Sender<bool>,
}

type S = Arc<Shared>;
type Res<T> = Result<Json<T>, HttpError>;

pub struct HttpError(ApiError, StatusCode);

impl From<ApiError> for HttpError {
    fn from(e: ApiError) -> Self {
        let status = match e.code {
            "not_found" => StatusCode::NOT_FOUND,
            "invalid_input" | "no_playlist" | "no_media" | "search" | "no_sources" | "plugin" | "registry_off" => StatusCode::BAD_REQUEST,
            "blocked" | "files_left" | "selection_changed" => StatusCode::CONFLICT,
            "timeout" => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(e, status)
    }
}

impl From<drift_core::engine::EngineError> for HttpError {
    fn from(e: drift_core::engine::EngineError) -> Self {
        ApiError::from(e).into()
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.1, Json(self.0)).into_response()
    }
}

/// Equal without leaking, through timing, how much of a guess matched.
fn same_token(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

async fn require_token(State(s): State<S>, req: Request, next: Next) -> Response {
    let given = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if given.is_some_and(|g| same_token(g.trim(), &s.token)) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, Json(ApiError::new("unauthorized", "Enter the access token for this server."))).into_response()
    }
}

/// Runs the request to its end even when the browser goes away meanwhile (a closed tab, a reload): dropping a move half
/// way would leave its torrent out of the list until the next start.
async fn to_the_end(req: Request, next: Next) -> Response {
    tokio::spawn(next.run(req)).await.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// What the pages may do: run only Drift's own files, and not inside another site's page. The styles as in tauri.conf.json.
const PAGE_RULES: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

async fn page_rules(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, PAGE_RULES),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        resp.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    resp
}

pub fn router(shared: S) -> Router {
    let api = Router::new()
        .route("/torrents", get(list).post(add))
        .route("/inspect", post(inspect))
        .route("/torrents/{id}", delete(remove))
        .route("/torrents/pause", post(pause_many))
        .route("/torrents/resume", post(resume_many))
        .route("/torrents/{id}/pause", post(pause))
        .route("/torrents/{id}/resume", post(resume))
        .route("/torrents/{id}/recheck", post(recheck))
        .route("/torrents/{id}/move", post(move_files))
        .route("/torrents/{id}/category", put(set_category))
        .route("/torrents/{id}/tags", put(set_tags))
        .route("/torrents/{id}/goal", put(set_goal))
        .route("/torrents/{id}/limits", put(set_torrent_limits))
        .route("/torrents/{id}/priority", put(set_priority))
        .route("/torrents/{id}/move", put(move_in_queue))
        .route("/torrents/{id}/files", put(set_files))
        .route("/torrents/{id}/details", get(details))
        .route("/torrents/{id}/playlist", post(playlist))
        .route("/settings", get(get_settings).put(put_settings).patch(patch_settings))
        .route("/limits", get(limits))
        .route("/guard", get(guard))
        .route("/adapters", get(adapters))
        .route("/network", get(network))
        .route("/filter", get(filter))
        .route("/filter/update", post(filter_update))
        .route("/search", post(search))
        .route("/search/test/{id}", post(test_search_source))
        .route("/plugins", get(plugins))
        .route("/plugins/{id}/settings", put(set_plugin_settings))
        .route("/plugins/{id}/secrets/{key}", put(set_plugin_secret))
        .route("/plugins/{id}/log", get(plugin_log))
        .route("/simulators", get(simulator_states))
        .route("/simulators/{id}/{hash}", put(set_simulation))
        .route("/simulators/{id}/{hash}/options", get(simulator_options))
        .route("/simulators/{id}/{hash}/status", get(simulator_status))
        .route("/events", get(events))
        .layer(middleware::from_fn_with_state(shared.clone(), require_token))
        // Torrent files arrive as JSON number arrays, so allow generous bodies.
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
        .route("/health", get(health))
        .layer(middleware::from_fn(to_the_end));

    let mut app = Router::new().nest("/api", api);
    if let Some(dir) = &shared.ui_dir {
        // Single-page app: unknown paths get index.html.
        app = app.fallback_service(ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html"))));
    }
    app.layer(middleware::from_fn(page_rules)).with_state(shared)
}

// --- handlers ---------------------------------------------------------------------------------------------------

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "name": "drift", "version": drift_core::VERSION, "auth": "bearer" }))
}

async fn list(State(s): State<S>) -> Res<Vec<TorrentView>> {
    Ok(Json(s.svc.manager.snapshot().await?))
}

#[derive(Deserialize)]
struct AddBody {
    input: AddInput,
    category: Option<String>,
}

async fn add(State(s): State<S>, Json(b): Json<AddBody>) -> Res<TorrentId> {
    Ok(Json(s.svc.add(b.input, b.category).await?))
}

#[derive(Deserialize)]
struct InspectBody {
    input: AddInput,
}

async fn inspect(State(s): State<S>, Json(b): Json<InspectBody>) -> Res<TorrentPreview> {
    Ok(Json(s.svc.inspect(b.input).await?))
}

async fn pause(State(s): State<S>, Path(id): Path<String>) -> Res<()> {
    Ok(Json(s.svc.manager.pause(&TorrentId(id)).await?))
}

#[derive(Deserialize)]
struct IdsBody {
    ids: Vec<TorrentId>,
}

/// Several torrents in one call ("Pause all"): one save and one scheduling round, however many.
async fn pause_many(State(s): State<S>, Json(b): Json<IdsBody>) -> Res<()> {
    Ok(Json(s.svc.manager.pause_many(&b.ids).await?))
}

async fn resume_many(State(s): State<S>, Json(b): Json<IdsBody>) -> Res<()> {
    Ok(Json(s.svc.manager.resume_many(&b.ids).await?))
}

#[derive(Deserialize)]
struct RelocateBody {
    dest: String,
}

async fn move_files(State(s): State<S>, Path(id): Path<String>, Json(b): Json<RelocateBody>) -> Res<()> {
    Ok(Json(s.svc.relocate(&TorrentId(id), &b.dest).await?))
}

async fn recheck(State(s): State<S>, Path(id): Path<String>) -> Res<()> {
    Ok(Json(s.svc.manager.recheck(&TorrentId(id)).await?))
}

async fn resume(State(s): State<S>, Path(id): Path<String>) -> Res<()> {
    Ok(Json(s.svc.manager.resume(&TorrentId(id)).await?))
}

#[derive(Deserialize)]
struct RemoveQuery {
    #[serde(default)]
    delete_files: bool,
}

async fn remove(State(s): State<S>, Path(id): Path<String>, Query(q): Query<RemoveQuery>) -> Res<()> {
    Ok(Json(s.svc.manager.remove(&TorrentId(id), q.delete_files).await?))
}

#[derive(Deserialize)]
struct CategoryBody {
    category: Option<String>,
}

async fn set_category(State(s): State<S>, Path(id): Path<String>, Json(b): Json<CategoryBody>) -> Res<()> {
    Ok(Json(s.svc.manager.set_category(&TorrentId(id), b.category)?))
}

#[derive(Deserialize)]
struct TagsBody {
    tags: Vec<String>,
}

async fn set_tags(State(s): State<S>, Path(id): Path<String>, Json(b): Json<TagsBody>) -> Res<()> {
    Ok(Json(s.svc.manager.set_tags(&TorrentId(id), b.tags)?))
}

#[derive(Deserialize)]
struct GoalBody {
    goal: Option<Goal>,
}

async fn set_goal(State(s): State<S>, Path(id): Path<String>, Json(b): Json<GoalBody>) -> Res<()> {
    Ok(Json(s.svc.manager.set_goal(&TorrentId(id), b.goal)?))
}

#[derive(Deserialize)]
struct TorrentLimitsBody {
    down_kib: u32,
    up_kib: u32,
}

async fn set_torrent_limits(State(s): State<S>, Path(id): Path<String>, Json(b): Json<TorrentLimitsBody>) -> Res<()> {
    s.svc.manager.set_torrent_limits(&TorrentId(id), b.down_kib, b.up_kib).await?;
    Ok(Json(()))
}

#[derive(Deserialize)]
struct PriorityBody {
    priority: Priority,
}

async fn set_priority(State(s): State<S>, Path(id): Path<String>, Json(b): Json<PriorityBody>) -> Res<()> {
    Ok(Json(s.svc.manager.set_priority(&TorrentId(id), b.priority)?))
}

#[derive(Deserialize)]
struct MoveBody {
    to: Move,
}

async fn move_in_queue(State(s): State<S>, Path(id): Path<String>, Json(b): Json<MoveBody>) -> Res<()> {
    Ok(Json(s.svc.manager.move_in_queue(&TorrentId(id), b.to).await?))
}

#[derive(Deserialize)]
struct FilesBody {
    selected: Vec<usize>,
    #[serde(default)]
    delete_unchecked: bool,
    confirmation: Option<drift_core::engine::FileDeletion>,
}

async fn set_files(State(s): State<S>, Path(id): Path<String>, Json(b): Json<FilesBody>) -> Res<()> {
    let confirmation = drift_core::engine::FileDeletion::from_request(b.delete_unchecked, b.confirmation)?;
    Ok(Json(s.svc.manager.set_files(&TorrentId(id), b.selected, confirmation).await?))
}

#[derive(Deserialize)]
struct DetailsQuery {
    /// `summary`, `files` or `peers` leaves out the lists the asker doesn't show; without it both are sent.
    #[serde(default)]
    part: DetailPart,
}

async fn details(State(s): State<S>, Path(id): Path<String>, Query(q): Query<DetailsQuery>) -> Res<TorrentDetails> {
    Ok(Json(s.svc.engine.details(&TorrentId(id)).await?.only(q.part)))
}

async fn playlist(State(s): State<S>, Path(id): Path<String>) -> Res<String> {
    match drift_core::service::write_playlist(s.svc.engine.as_ref(), &TorrentId(id)).await? {
        Some(p) => Ok(Json(p.display().to_string())),
        None => Err(ApiError::new("no_playlist", "A playlist needs at least two video or audio files.").into()),
    }
}

async fn get_settings(State(s): State<S>) -> Json<Settings> {
    Json(s.svc.settings.lock().unwrap().shown())
}

async fn put_settings(State(s): State<S>, Json(new): Json<Settings>) -> Res<Settings> {
    s.svc.apply_settings(new).await?;
    Ok(Json(s.svc.settings.lock().unwrap().shown()))
}

async fn patch_settings(State(s): State<S>, Json(patch): Json<serde_json::Map<String, serde_json::Value>>) -> Res<Settings> {
    s.svc.patch_settings(patch).await?;
    Ok(Json(s.svc.settings.lock().unwrap().shown()))
}

async fn limits(State(s): State<S>) -> Json<LimitsStatus> {
    Json(s.svc.manager.limits_status())
}

async fn guard(State(s): State<S>) -> Json<GuardStatus> {
    Json(s.guard.lock().unwrap().clone())
}

async fn adapters() -> Json<Vec<Adapter>> {
    Json(tokio::task::spawn_blocking(drift_core::guard::adapters).await.unwrap_or_default())
}

async fn network(State(s): State<S>) -> Res<NetworkStatus> {
    Ok(Json(s.svc.engine.network_status().await?))
}

async fn filter(State(s): State<S>) -> Json<FilterStatus> {
    let cfg = s.svc.settings.lock().unwrap().clone();
    Json(s.svc.net.filter_status(&cfg))
}

async fn filter_update(State(s): State<S>) -> Res<FilterStatus> {
    Ok(Json(s.svc.update_ip_lists().await?))
}

#[derive(Deserialize)]
struct SearchBody {
    text: String,
}

async fn search(State(s): State<S>, Json(b): Json<SearchBody>) -> Res<SearchReport> {
    Ok(Json(s.svc.search(&b.text).await?))
}

async fn test_search_source(State(s): State<S>, Path(id): Path<String>) -> Res<drift_core::search::SourceStatus> {
    Ok(Json(s.svc.test_search_source(&id).await?))
}

async fn set_plugin_settings(State(s): State<S>, Path(id): Path<String>, Json(values): Json<serde_json::Map<String, serde_json::Value>>) -> Res<()> {
    Ok(Json(s.svc.set_plugin_settings(&id, values).await?))
}

async fn set_plugin_secret(State(s): State<S>, Path((id, key)): Path<(String, String)>, Json(b): Json<KeyBody>) -> Res<()> {
    Ok(Json(s.svc.set_plugin_secret(&id, &key, &b.key).await?))
}

async fn plugin_log(State(s): State<S>, Path(id): Path<String>) -> Res<String> {
    Ok(Json(s.svc.plugin_log(&id)?))
}

async fn simulator_states(State(s): State<S>) -> Json<Vec<drift_core::plugins::SimulatorState>> {
    Json(s.svc.simulator_states().await)
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
    /// The per-torrent settings the user chose, if the plugin has any.
    #[serde(default)]
    options: Option<serde_json::Value>,
}

async fn set_simulation(State(s): State<S>, Path((id, hash)): Path<(String, String)>, Json(b): Json<EnabledBody>) -> Res<drift_core::plugins::SimulatorState> {
    Ok(Json(s.svc.set_simulation(&id, &hash, b.enabled, b.options).await?))
}

async fn simulator_options(State(s): State<S>, Path((id, hash)): Path<(String, String)>) -> Res<serde_json::Map<String, serde_json::Value>> {
    Ok(Json(s.svc.simulator_options(&id, &hash).await?))
}

async fn simulator_status(State(s): State<S>, Path((id, hash)): Path<(String, String)>) -> Res<drift_core::plugins::SimStatus> {
    Ok(Json(s.svc.simulator_status(&id, &hash).await?))
}

async fn plugins(State(s): State<S>) -> Json<Vec<drift_core::plugins::PluginInfo>> {
    Json(s.svc.list_plugins())
}

#[derive(Deserialize)]
struct KeyBody {
    key: String,
}

/// Snapshots every tick plus `completed`, `guard` and `watch` events. A client that falls behind skips ahead:
/// the next snapshot replaces everything it missed.
async fn events(State(s): State<S>) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = s.events.subscribe();
    let first = s.svc.manager.snapshot().await.ok().map(|l| Event::new("snapshot", &l));
    let live = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(e) => return Some((e, rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    let mut stopping = s.stopping.subscribe();
    let stopped = async move { drop(stopping.wait_for(|s| *s).await) };
    let all = stream::iter(first).chain(live).take_until(Box::pin(stopped)).map(|e| Ok::<_, Infallible>(SseEvent::default().event(e.name).data(e.data)));
    Sse::new(all).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use drift_core::engine::fake::FakeEngine;
    use drift_core::engine::TorrentEngine;
    use drift_core::library::MemoryMetaStore;
    use drift_core::manager::Manager;
    use drift_core::netctl::NetControl;
    use drift_core::search::config::Secrets;
    use drift_core::settings::JsonFileStore;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const TOKEN: &str = "test-token-0123456789";
    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn app(tag: &str) -> (Router, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("drift-srv-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine: Arc<dyn TorrentEngine> = Arc::new(FakeEngine::new());
        let settings: drift_core::manager::SharedSettings = Arc::new(Mutex::new(Settings::default()));
        let manager = Arc::new(Manager::new(engine.clone(), Arc::new(MemoryMetaStore::default()), settings.clone()));
        let svc = Arc::new(Service {
            manager,
            engine: engine.clone(),
            net: Arc::new(NetControl::new(engine, dir.join("ipfilter"))),
            store: Arc::new(JsonFileStore::new(dir.join("settings.json"))),
            settings,
            secrets: Secrets::open(dir.join("secrets.json")),
            plugins: drift_core::plugins::Host::at(&dir),
            data_dir: dir.clone(),
            off_limits: drift_core::off_limits::OffLimits::new(&dir, None, []),
            changing: Default::default(),
        });
        let (tx, _) = broadcast::channel(8);
        let shared = Arc::new(Shared { svc, token: TOKEN.into(), events: tx, guard: Mutex::new(GuardStatus { state: drift_core::guard::Verdict::Off, paused: 0 }), ui_dir: None, stopping: Default::default() });
        (router(shared), dir)
    }

    async fn call(app: &Router, method: &str, uri: &str, token: Option<&str>, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value) {
        let mut b = HttpRequest::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    #[test]
    fn token_comparison_is_exact() {
        assert!(same_token("abc", "abc"));
        assert!(!same_token("abc", "abd") && !same_token("abc", "ab") && !same_token("", "abc") && !same_token("abcd", "abc"));
    }

    #[tokio::test]
    async fn a_request_whose_caller_goes_away_is_still_carried_out() {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let slow = move || async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        };
        let app: Router = Router::new().route("/", get(slow)).layer(middleware::from_fn(to_the_end));
        let gone = tokio::time::timeout(std::time::Duration::from_millis(10), call(&app, "GET", "/", None, None)).await;
        assert!(gone.is_err(), "dropped before the answer");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(done.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn every_answer_has_the_page_rules() {
        let (app, dir) = app("headers");
        for uri in ["/", "/api/health", "/api/settings"] {
            let resp = app.clone().oneshot(HttpRequest::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.headers()[header::CONTENT_SECURITY_POLICY], PAGE_RULES, "{uri}");
            assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// With the token alone nobody learns the password of the proxy, or has it sent to a server of their own.
    #[tokio::test]
    async fn the_proxy_password_stays_here() {
        let (app, dir) = app("proxy-pw");
        let patch = async |v: serde_json::Value| call(&app, "PATCH", "/api/settings", Some(TOKEN), Some(v)).await;
        let (full, shown) = ("socks5://me:secret@127.0.0.1:1080", "socks5://me:***@127.0.0.1:1080");
        assert_eq!(patch(serde_json::json!({ "proxy": full })).await.1["proxy"], shown);
        let (_, mut all) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;
        assert_eq!(all["proxy"], shown);
        let on_disk = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap()["proxy"].clone();
        all["theme"] = "dark".into();
        assert_eq!(call(&app, "PUT", "/api/settings", Some(TOKEN), Some(all)).await.1["proxy"], shown);
        assert_eq!(patch(serde_json::json!({ "proxy": shown, "theme": "light" })).await.0, StatusCode::OK);
        assert_eq!(on_disk(), full);
        assert_eq!(patch(serde_json::json!({ "proxy": "socks5://me:***@evil.example:1080" })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(on_disk(), full);
        std::fs::remove_dir_all(dir).ok();
    }

    /// An id nobody knows is an error, and leaves nothing behind.
    #[tokio::test]
    async fn category_tags_goal_and_priority_of_an_unknown_torrent_are_refused() {
        let (app, dir) = app("unknown-id");
        for (what, body) in [("category", serde_json::json!({ "category": "x" })), ("tags", serde_json::json!({ "tags": ["x"] })), ("goal", serde_json::json!({ "goal": null })), ("priority", serde_json::json!({ "priority": "high" }))] {
            assert_eq!(call(&app, "PUT", &format!("/api/torrents/nope/{what}"), Some(TOKEN), Some(body)).await.0, StatusCode::NOT_FOUND, "{what}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn only_health_is_open_without_the_token() {
        let (app, dir) = app("auth");
        assert_eq!(call(&app, "GET", "/api/health", None, None).await.0, StatusCode::OK);
        for t in [None, Some("wrong"), Some("")] {
            let (st, body) = call(&app, "GET", "/api/torrents", t, None).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
            assert_eq!(body["code"], "unauthorized");
        }
        assert_eq!(call(&app, "GET", "/api/settings", Some("x"), None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "GET", "/api/torrents", Some(TOKEN), None).await.0, StatusCode::OK);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn add_list_pause_resume_remove_over_http() {
        let (app, dir) = app("flow");
        let (st, id) = call(&app, "POST", "/api/torrents", Some(TOKEN), Some(serde_json::json!({ "input": { "kind": "magnet", "value": format!("magnet:?xt=urn:btih:{HASH}") } }))).await;
        assert_eq!(st, StatusCode::OK, "{id}");
        let id = id.as_str().unwrap().to_string();

        let (_, list) = call(&app, "GET", "/api/torrents", Some(TOKEN), None).await;
        assert_eq!(list.as_array().unwrap().len(), 1);

        assert_eq!(call(&app, "POST", &format!("/api/torrents/{id}/pause"), Some(TOKEN), None).await.0, StatusCode::OK);
        // The add finishes in the background; a pause pressed meanwhile is applied when the torrent exists.
        let mut list = serde_json::Value::Null;
        for _ in 0..200 {
            list = call(&app, "GET", "/api/torrents", Some(TOKEN), None).await.1;
            if list[0]["state"] == "paused" && list[0]["total_bytes"].as_u64().unwrap_or(0) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(list[0]["state"], "paused");
        assert_eq!(call(&app, "POST", &format!("/api/torrents/{id}/resume"), Some(TOKEN), None).await.0, StatusCode::OK);

        let (st, d) = call(&app, "GET", &format!("/api/torrents/{id}/details"), Some(TOKEN), None).await;
        assert_eq!(st, StatusCode::OK, "{d}");
        assert!(!d["files"].as_array().unwrap().is_empty(), "a plain details call still lists the files");
        // A legacy client with just a boolean or a stale selection must never delete files.
        for confirmation in [serde_json::Value::Null, serde_json::json!({"expected": [], "confirmed": [0]})] {
            let body = serde_json::json!({"selected": [], "delete_unchecked": true, "confirmation": confirmation});
            let (st, err) = call(&app, "PUT", &format!("/api/torrents/{id}/files"), Some(TOKEN), Some(body)).await;
            assert_eq!(st, StatusCode::CONFLICT);
            assert_eq!(err["code"], "selection_changed");
        }
        let (_, d) = call(&app, "GET", &format!("/api/torrents/{id}/details?part=summary"), Some(TOKEN), None).await;
        assert!(d["files"].as_array().unwrap().is_empty() && d["save_path"].is_string(), "{d}");

        let ids = serde_json::json!({ "ids": [id] });
        assert_eq!(call(&app, "POST", "/api/torrents/pause", Some(TOKEN), Some(ids.clone())).await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/api/torrents", Some(TOKEN), None).await.1[0]["state"], "paused");
        assert_eq!(call(&app, "POST", "/api/torrents/resume", Some(TOKEN), Some(ids)).await.0, StatusCode::OK);
        assert_ne!(call(&app, "GET", "/api/torrents", Some(TOKEN), None).await.1[0]["state"], "paused");

        assert_eq!(call(&app, "DELETE", &format!("/api/torrents/{id}"), Some(TOKEN), None).await.0, StatusCode::OK);
        let (_, list) = call(&app, "GET", "/api/torrents", Some(TOKEN), None).await;
        assert!(list.as_array().unwrap().is_empty());

        let (st, e) = call(&app, "POST", "/api/torrents/nope/pause", Some(TOKEN), None).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
        let (st, e) = call(&app, "POST", "/api/torrents", Some(TOKEN), Some(serde_json::json!({ "input": { "kind": "magnet", "value": "garbage" } }))).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_input")));
        std::fs::remove_dir_all(dir).ok();
    }

    /// With the token anybody could otherwise have a torrent put a program where it runs at the next start.
    #[tokio::test]
    async fn torrents_are_not_sent_to_drifts_own_folders_or_the_startup_folder() {
        let (app, dir) = app("off-limits");
        let magnet = serde_json::json!({ "input": { "kind": "magnet", "value": format!("magnet:?xt=urn:btih:{HASH}") } });
        let (_, id) = call(&app, "POST", "/api/torrents", Some(TOKEN), Some(magnet)).await;
        let to = format!("/api/torrents/{}/move", id.as_str().unwrap());
        let (_, before) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;

        let mut bad = vec![dir.join("plugins").join("evil"), dir.clone(), dir.join("downloads").join("..").join("session")];
        #[cfg(windows)]
        bad.push(std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap()).join(r"Microsoft\Windows\Start Menu\Programs\Startup"));
        for folder in &bad {
            let refused = |(st, e): (StatusCode, serde_json::Value)| assert_eq!((st, e["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_input")), "{}: {e}", folder.display());
            refused(call(&app, "POST", &to, Some(TOKEN), Some(serde_json::json!({ "dest": folder }))).await);
            for key in ["download_dir", "move_on_complete", "watch_dir", "categories"] {
                let mut s = before.clone();
                s[key] = if key == "categories" { serde_json::json!([{ "name": "x", "save_path": folder }]) } else { serde_json::json!(folder) };
                refused(call(&app, "PUT", "/api/settings", Some(TOKEN), Some(s)).await);
            }
        }
        assert!(!dir.join("plugins").join("evil").exists(), "not even the folder is made");
        assert_eq!(call(&app, "GET", "/api/settings", Some(TOKEN), None).await.1, before);

        // Any other folder may still be chosen, also the default one of the server, which is in its data folder.
        let mut s = before;
        s["download_dir"] = serde_json::json!(dir.join("downloads"));
        s["move_on_complete"] = serde_json::json!(std::env::temp_dir().join("drift-elsewhere"));
        assert_eq!(call(&app, "PUT", "/api/settings", Some(TOKEN), Some(s)).await.0, StatusCode::OK);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Two browsers, or a browser and a script: neither puts back what the other one changed.
    #[tokio::test]
    async fn a_settings_patch_changes_only_the_fields_it_names() {
        let (app, dir) = app("patch");
        let patch = async |v: serde_json::Value| call(&app, "PATCH", "/api/settings", Some(TOKEN), Some(v)).await;
        let (st, saved) = patch(serde_json::json!({ "theme": "dark", "categories": [{ "name": "Linux", "save_path": null }] })).await;
        assert_eq!((st, &saved["theme"], &saved["categories"][0]["name"]), (StatusCode::OK, &"dark".into(), &"Linux".into()), "{saved}");

        // At the same moment, many times over: every change is kept, in memory and on disk.
        for n in 1..=20 {
            let (a, b, c) = tokio::join!(patch(serde_json::json!({ "down_limit_kib": n })), patch(serde_json::json!({ "up_limit_kib": n })), patch(serde_json::json!({ "min_seed_minutes": n })));
            assert!([a.0, b.0, c.0].iter().all(|s| *s == StatusCode::OK));
            let (_, now) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;
            assert_eq!([&now["down_limit_kib"], &now["up_limit_kib"], &now["min_seed_minutes"]], [&serde_json::json!(n); 3]);
            let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
            assert_eq!(disk, now);
            assert_eq!(now["theme"], "dark");
        }

        // A null is a value here: it empties the field.
        assert_eq!(patch(serde_json::json!({ "listen_port": 5000 })).await.1["listen_port"], 5000);
        assert_eq!(patch(serde_json::json!({ "listen_port": null })).await.1["listen_port"], serde_json::Value::Null);

        // What is wrong changes nothing, the right half of it neither, and the usual checks apply.
        let (_, before) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;
        for bad in [
            serde_json::json!({ "theme": "light", "no_such_setting": 1 }),
            serde_json::json!({ "theme": "light", "up_limit_kib": "9" }),
            serde_json::json!({ "theme": "light", "schema": 7 }),
            serde_json::json!({ "theme": "light", "listen_port": 0 }),
            serde_json::json!({ "theme": "light", "download_dir": dir.join("plugins") }),
        ] {
            let (st, e) = patch(bad.clone()).await;
            assert_eq!((st, e["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_input")), "{bad}: {e}");
        }
        assert_eq!(call(&app, "GET", "/api/settings", Some(TOKEN), None).await.1, before);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn settings_round_trip_and_search_without_sources_is_a_plain_error() {
        let (app, dir) = app("settings");
        let (_, mut s) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;
        s["down_limit_kib"] = 512.into();
        s["search"]["archive_org"] = false.into();
        let (st, saved) = call(&app, "PUT", "/api/settings", Some(TOKEN), Some(s)).await;
        assert_eq!(st, StatusCode::OK, "{saved}");
        let (_, again) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;
        assert_eq!(again["down_limit_kib"], 512);
        assert!(dir.join("settings.json").exists(), "saved to disk, not just memory");

        // Numbers are held to range and the answer shows what was stored; values that are not the right kind are refused.
        let mut big = again.clone();
        big["up_limit_kib"] = 4_294_967_295u64.into();
        big["max_active_downloads"] = 99999.into();
        let (st, kept) = call(&app, "PUT", "/api/settings", Some(TOKEN), Some(big)).await;
        assert_eq!(st, StatusCode::OK, "{kept}");
        assert_eq!((kept["up_limit_kib"].clone(), kept["max_active_downloads"].clone()), (1_220_703.into(), 1000.into()));
        let (_, held) = call(&app, "GET", "/api/settings", Some(TOKEN), None).await;
        assert_eq!(held["up_limit_kib"], 1_220_703);
        let bad: [(&str, serde_json::Value); 8] = [
            ("up_limit_kib", (-1).into()),
            ("up_limit_kib", 1.5.into()),
            ("up_limit_kib", "9".into()),
            ("up_limit_kib", 4_294_967_296u64.into()),
            ("listen_port", 0.into()),
            ("listen_port", 70000.into()),
            ("download_dir", "C:\\a\nb".into()),
            ("categories", serde_json::json!([{ "name": " ", "save_path": null }])),
        ];
        for (k, v) in bad {
            let mut b = held.clone();
            b[k] = v.clone();
            let (st, _) = call(&app, "PUT", "/api/settings", Some(TOKEN), Some(b)).await;
            assert!(st.is_client_error(), "{k} = {v} gave {st}");
        }

        let (st, e) = call(&app, "POST", "/api/search", Some(TOKEN), Some(serde_json::json!({ "text": "ubuntu" }))).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::BAD_REQUEST, Some("no_sources")));
        let (st, e) = call(&app, "POST", "/api/search/test/not-saved", Some(TOKEN), None).await;
        assert_eq!((st, e["code"].as_str()), (StatusCode::BAD_REQUEST, Some("search")), "an unknown or switched-off source is a plain error");
        std::fs::remove_dir_all(dir).ok();
    }
}
