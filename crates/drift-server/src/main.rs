//! drift-server: Drift without a window. Same engine, queue and rules; controlled over HTTP (see docs/HEADLESS.md).

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use drift_core::background::{self, WatchEvent};
use drift_core::engine::rqbit::{RqbitConfig, RqbitEngine};
use drift_core::engine::TorrentEngine;
use drift_core::events::completions;
use drift_core::jsonfile::JsonFile;
use drift_core::library::JsonMetaStore;
use drift_core::manager::{GuardStatus, Manager, SharedSettings};
use drift_core::netctl::{self, IpFilterService, NetControl};
use drift_core::off_limits::OffLimits;
use drift_core::search::config::Secrets;
use drift_core::service::{playlist_on_complete, Service};
use drift_core::settings::{JsonFileStore, SettingsStore};
use drift_server::{router, Event, Shared};
use tokio::sync::broadcast;

const HELP: &str = "drift-server: Drift without a window

  --data-dir <folder>   where settings, session and token live (default: per-user data folder)
  --bind <addr:port>    where to listen (default 127.0.0.1:8793)
  --ui-dir <folder>     the built web UI to serve at / (default: a 'ui' folder next to this program)
  --show-token          print the access token and exit

The access token is created on first start and kept in <data-dir>/server.json.";

struct Args {
    data_dir: PathBuf,
    bind: SocketAddr,
    ui_dir: Option<PathBuf>,
    show_token: bool,
}

fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("drift-server")
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args { data_dir: default_data_dir(), bind: SocketAddr::from(([127, 0, 0, 1], 8793)), ui_dir: None, show_token: false };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match flag.as_str() {
            "--data-dir" => a.data_dir = value("--data-dir")?.into(),
            "--bind" => a.bind = value("--bind")?.parse().map_err(|_| "--bind must look like 127.0.0.1:8793".to_string())?,
            "--ui-dir" => a.ui_dir = Some(value("--ui-dir")?.into()),
            "--show-token" => a.show_token = true,
            "-h" | "--help" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown option {other}\n\n{HELP}")),
        }
    }
    if a.ui_dir.is_none() {
        a.ui_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("ui"))).filter(|p| p.join("index.html").exists());
    }
    Ok(a)
}

/// The token lives next to the settings; created once, 256 random bits.
fn load_or_create_token(dir: &std::path::Path) -> Result<(String, bool), String> {
    let path = dir.join("server.json");
    // Never a new one in place of one that can't be read: whoever uses the old one would be locked out.
    let saved = JsonFile::new(&path)
        .load_or_refuse(|b| serde_json::from_slice::<serde_json::Value>(b).ok()?["token"].as_str().filter(|t| t.len() >= 32).map(String::from))
        .map_err(|e| format!("couldn't read the access token in {}: {e}. Try again, or delete that file to get a new token", path.display()))?;
    if let Some(t) = saved {
        return Ok((t, false));
    }
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| format!("couldn't get random bytes for the token: {e}"))?;
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    drift_core::jsonfile::write_atomic(&path, serde_json::json!({ "token": token }).to_string().as_bytes()).map_err(|e| format!("couldn't save the token: {e}"))?;
    Ok((token, true))
}

/// How long the parts of the server get to end.
#[derive(Clone, Copy)]
struct Ends {
    requests: Duration,
    simulators: Duration,
    engine: Duration,
}

impl Ends {
    const fn total(self) -> u64 {
        self.requests.as_secs() + self.simulators.as_secs() + self.engine.as_secs()
    }
}

/// Together under the 10 s after which `docker stop` kills.
const USUAL: Ends = Ends { requests: Duration::from_secs(3), simulators: Duration::from_secs(2), engine: Duration::from_secs(4) };
/// Windows kills a program about 5 s after its console was closed or the shutdown began.
const HURRIED: Ends = Ends { requests: Duration::from_secs(1), simulators: Duration::from_secs(1), engine: Duration::from_secs(2) };
const _: () = assert!(USUAL.total() < 10 && HURRIED.total() < 5);

/// Ends when somebody asks the server to stop: Ctrl+C, `systemctl stop` or `docker stop` (SIGTERM), or on Windows a closed
/// console, Ctrl+Break or the computer shutting down. Says how much time there is.
async fn asked_to_stop() -> std::io::Result<Ends> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.map(|()| USUAL),
            _ = term.recv() => Ok(USUAL),
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let (mut brk, mut close, mut shutdown) = (windows::ctrl_break()?, windows::ctrl_close()?, windows::ctrl_shutdown()?);
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.map(|()| USUAL),
            _ = brk.recv() => Ok(USUAL),
            _ = close.recv() => Ok(HURRIED),
            _ = shutdown.recv() => Ok(HURRIED),
        }
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("drift-server: {e}");
        std::process::exit(1);
    }
    // Not by returning: that waits for file work in the background, a long move say. The next start picks a move up again.
    std::process::exit(0);
}

async fn run() -> Result<(), String> {
    let args = parse_args()?;
    let (token, fresh) = load_or_create_token(&args.data_dir)?;
    if args.show_token {
        println!("{token}");
        return Ok(());
    }
    let _lock = drift_core::lock::DataDirLock::acquire(&args.data_dir)
        .map_err(|e| format!("can't use the data folder {}: {e}", args.data_dir.display()))?
        .ok_or("another Drift (the app or another server) is already using this data folder")?;

    let data_dir = args.data_dir.clone();
    let store: Arc<dyn SettingsStore> = Arc::new(JsonFileStore::new(data_dir.join("settings.json")));
    let mut settings = store.load().map_err(|e| e.to_string())?;
    if settings.download_dir.is_none() {
        settings.download_dir = Some(data_dir.join("downloads"));
        // Only a first run writes the file.
        if !data_dir.join("settings.json").exists() {
            let _ = store.save(&settings);
        }
    }
    let download_dir = settings.download_dir.clone().unwrap_or_else(|| data_dir.join("downloads"));
    // Next to the program: the first-party search sources, installed into the data folder at start.
    let bundled = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("bundled-plugins")));
    let off_limits = OffLimits::new(&data_dir, bundled.as_deref(), settings.save_folders());
    let net_cfg = netctl::network_config(&settings, IpFilterService::new(data_dir.join("ipfilter")).active_file(&settings.ip_filter));
    let rqbit = Arc::new(
        RqbitEngine::new(RqbitConfig {
            output_dir: download_dir,
            listen: net_cfg.listen_port.map(|p| SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, p))),
            dht: net_cfg.dht,
            upnp: net_cfg.upnp,
            persistence_dir: Some(data_dir.join("session")),
            proxy: net_cfg.proxy,
            blocklist_file: net_cfg.blocklist_file,
            // Before anything can connect: the guard's own loop starts only later.
            held: drift_core::guard::holds_at_start(&settings.vpn_guard),
            off_limits: off_limits.clone(),
        })
        .await
        .map_err(|e| format!("couldn't start the torrent engine: {e}"))?,
    );
    let engine: Arc<dyn TorrentEngine> = rqbit.clone();

    let settings: SharedSettings = Arc::new(Mutex::new(settings));
    let manager = Arc::new(Manager::new(engine.clone(), Arc::new(JsonMetaStore::new(data_dir.join("library.json"))), settings.clone()));
    manager.sync_limits().await.map_err(|e| e.to_string())?;
    let net = Arc::new(NetControl::new(engine.clone(), data_dir.join("ipfilter")));
    let svc = Arc::new(Service {
        manager: manager.clone(),
        engine: engine.clone(),
        net: net.clone(),
        store,
        settings: settings.clone(),
        secrets: Secrets::open(data_dir.join("secrets.json")),
        plugins: drift_core::plugins::Host::at_with_bundled(&data_dir, bundled.as_deref()),
        data_dir,
        off_limits,
        changing: Default::default(),
    });
    svc.switch_off_unapproved_plugins();
    svc.migrate_search_to_plugins().await;
    let (tx, _) = broadcast::channel::<Event>(16);
    let shared = Arc::new(Shared { svc, token: token.clone(), events: tx.clone(), guard: Mutex::new(GuardStatus { state: drift_core::guard::Verdict::Off, paused: 0 }), ui_dir: args.ui_dir.clone(), stopping: Default::default() });

    // Adds that were still waiting for their details when the server last stopped.
    {
        let manager = manager.clone();
        tokio::spawn(async move { manager.resume_pending().await });
    }

    // Snapshots every 2 s (1 s while somebody is listening), completion detection and playlists.
    {
        let (tx, settings, engine, playlist_manager) = (tx.clone(), settings.clone(), engine.clone(), manager.clone());
        let mut prev: Vec<drift_core::model::TorrentView> = Vec::new();
        tokio::spawn(drift_core::ticker::run(
            manager.clone(),
            {
                let tx = tx.clone();
                move || Duration::from_secs(if tx.receiver_count() > 0 { 1 } else { 5 })
            },
            move |list| {
                for t in completions(prev.iter().map(|v| &v.stats), list.iter().map(|v| &v.stats)) {
                    let _ = tx.send(Event::new("completed", &serde_json::json!({ "id": t.id, "name": t.name })));
                    let playlists = {
                        let s = settings.lock().unwrap();
                        s.media_player && s.playlist_on_complete
                    };
                    if playlists {
                        let (manager, engine, id) = (playlist_manager.clone(), engine.clone(), t.id.clone());
                        tokio::spawn(async move {
                            let _ = playlist_on_complete(&manager, engine.as_ref(), &id).await;
                        });
                    }
                }
                if tx.receiver_count() > 0 {
                    let _ = tx.send(Event::new("snapshot", &list));
                }
                prev = list;
            },
        ));
    }
    {
        let (tx, shared) = (tx.clone(), shared.clone());
        tokio::spawn(background::vpn_guard(manager.clone(), settings.clone(), move |status| {
            *shared.guard.lock().unwrap() = status.clone();
            let _ = tx.send(Event::new("guard", status));
        }));
    }
    {
        let tx = tx.clone();
        tokio::spawn(background::watch_folder(manager.clone(), settings.clone(), move |e| {
            let payload = match e {
                WatchEvent::Added(name) => serde_json::json!({ "added": name }),
                WatchEvent::Invalid(name) => serde_json::json!({ "invalid": name }),
                WatchEvent::Taken(name) => serde_json::json!({ "taken": name }),
            };
            let _ = tx.send(Event::new("watch", &payload));
        }));
    }
    {
        let tx = tx.clone();
        let plugins = shared.svc.plugins.clone();
        tokio::spawn(background::postprocess(manager.clone(), plugins, settings.clone(), move |n| {
            let _ = tx.send(Event::new("plugin_notice", &serde_json::json!({ "text": n.text, "error": n.error })));
        }));
    }
    let simulators = tokio::spawn(drift_core::simulator::run(manager.clone(), shared.svc.plugins.clone(), settings.clone()));
    tokio::spawn(background::ip_filter_refresh(net, settings));

    let listener = tokio::net::TcpListener::bind(args.bind).await.map_err(|e| format!("can't listen on {}: {e}", args.bind))?;
    println!("drift-server {} listening on http://{}", drift_core::VERSION, listener.local_addr().unwrap_or(args.bind));
    if fresh {
        println!("Access token (shown once here; `--show-token` prints it again): {token}");
    }
    match &args.ui_dir {
        Some(d) => println!("Web UI: {}", d.display()),
        None => println!("No web UI folder found; only the API is served (use --ui-dir)."),
    }
    if !args.bind.ip().is_loopback() {
        eprintln!("WARNING: listening beyond this computer over plain http. The token and your torrent list can be read on the network; put it behind a VPN or an HTTPS reverse proxy.");
    }
    let stopping = shared.stopping.clone();
    let ends = Arc::new(Mutex::new(USUAL));
    let serve = axum::serve(listener, router(shared.clone())).with_graceful_shutdown({
        let (stopping, ends) = (stopping.clone(), ends.clone());
        async move {
            match asked_to_stop().await {
                Ok(e) => *ends.lock().unwrap() = e,
                Err(e) => {
                    eprintln!("can't listen for the signal to stop: {e}");
                    std::future::pending::<()>().await;
                }
            }
            stopping.send_replace(true);
        }
    });
    let mut stop = stopping.subscribe();
    let too_long = async {
        let _ = stop.wait_for(|s| *s).await;
        let wait = ends.lock().unwrap().requests;
        tokio::time::sleep(wait).await;
    };
    let served = tokio::select! {
        r = serve.into_future() => r.map_err(|e| e.to_string()),
        () = too_long => Ok(()),
    };
    let ends = *ends.lock().unwrap();
    // First, or it would start them again.
    simulators.abort();
    let _ = tokio::time::timeout(ends.simulators, shared.svc.plugins.stop_unwanted_simulators(&[])).await;
    if tokio::time::timeout(ends.engine, rqbit.shutdown()).await.is_err() {
        eprintln!("the torrent engine didn't stop in time");
    }
    served
}

#[cfg(test)]
mod tests {
    use super::load_or_create_token;

    #[test]
    fn a_token_is_made_only_when_there_is_none() {
        let dir = std::env::temp_dir().join(format!("drift-srv-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (token, fresh) = load_or_create_token(&dir).unwrap();
        assert!(fresh && token.len() == 64);
        assert_eq!(load_or_create_token(&dir).unwrap(), (token, false));
        let file = dir.join("server.json");
        for damaged in ["", "{}", r#"{"token":"short"}"#] {
            std::fs::write(&file, damaged).unwrap();
            assert!(load_or_create_token(&dir).unwrap_err().contains("server.json"), "{damaged}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), damaged, "it was replaced");
        }
        // There, but it can't be read.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(load_or_create_token(&dir).unwrap_err().contains("server.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
