//! The operations both front ends (desktop IPC, HTTP) perform on top of the manager. Anything a front end needs
//! that isn't plain torrent control lives here once, so the two can't drift apart.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::{EngineError, TorrentEngine};
use crate::errors::ApiError;
use crate::manager::{Manager, SharedSettings};
use crate::model::{AddRequest, AddSource, TorrentId, TorrentPreview};
use crate::netctl::{NetControl, Refresh};
use crate::off_limits::OffLimits;
use crate::playlist;
use crate::search::{self, config::Secrets, SearchQuery, SearchReport};
use crate::settings::{Settings, SettingsStore};

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn network_changed(before: &Settings, new: &Settings) -> bool {
    before.listen_port != new.listen_port || before.upnp != new.upnp || before.dht != new.dht
        || before.proxy != new.proxy || before.ip_filter != new.ip_filter
}

pub struct Service {
    pub manager: Arc<Manager>,
    pub engine: Arc<dyn TorrentEngine>,
    pub net: Arc<NetControl>,
    pub store: Arc<dyn SettingsStore>,
    pub settings: SharedSettings,
    pub secrets: Secrets,
    pub plugins: Arc<crate::plugins::Host>,
    pub data_dir: PathBuf,
    /// Where nobody may have torrents saved or moved to.
    pub off_limits: OffLimits,
    /// Held while settings are changed: one change at a time, each on top of the one before.
    pub changing: tokio::sync::Mutex<()>,
}

/// What the user wants to add. `only_files` limits the download to those file indices.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AddInput {
    Magnet {
        value: String,
        #[serde(default)]
        only_files: Option<Vec<usize>>,
    },
    /// A link to a .torrent file (search results from sources without magnets).
    Url {
        value: String,
        #[serde(default)]
        only_files: Option<Vec<usize>>,
    },
    File {
        bytes: Vec<u8>,
        #[serde(default)]
        only_files: Option<Vec<usize>>,
    },
}

impl AddInput {
    fn into_parts(self) -> (AddSource, Option<Vec<usize>>) {
        match self {
            AddInput::Magnet { value, only_files } => (AddSource::Magnet(value.trim().to_string()), only_files),
            AddInput::Url { value, only_files } => (AddSource::Url(value.trim().to_string()), only_files),
            AddInput::File { bytes, only_files } => (AddSource::FileBytes(bytes), only_files),
        }
    }
}

impl Service {
    /// Reads a torrent's files without starting it.
    pub async fn inspect(&self, input: AddInput) -> Result<TorrentPreview, ApiError> {
        Ok(self.engine.inspect(input.into_parts().0).await?)
    }

    /// The manager picks the save folder (category, else the default) and the queue slot. Returns at once: the
    /// torrent's details are fetched in the background (see `Manager::add_later`).
    pub async fn add(&self, input: AddInput, category: Option<String>) -> Result<TorrentId, ApiError> {
        let (source, only_files) = input.into_parts();
        let mut req = AddRequest::new(source);
        req.only_files = only_files;
        Ok(self.manager.add_later(req, category, Vec::new()).await?)
    }

    /// Moves a torrent's files to `dest`. The engine looks at every single file too; this refuses before a folder is made.
    pub async fn relocate(&self, id: &TorrentId, dest: &str) -> Result<(), ApiError> {
        let dest = Path::new(dest.trim());
        if self.off_limits.holds(dest) {
            return Err(ApiError::off_limits());
        }
        Ok(self.manager.relocate(id, dest).await?)
    }

    /// Whether `new` names a folder that is off limits. One that is in force already may stay, or nothing else could be
    /// saved any more; torrents are refused there all the same.
    fn wants_off_limits(&self, new: &Settings) -> bool {
        fn folders(s: &Settings) -> impl Iterator<Item = &PathBuf> {
            s.save_folders().chain(&s.watch_dir)
        }
        let now = self.settings.lock().unwrap().clone();
        folders(new).any(|f| !folders(&now).any(|n| n == f) && self.off_limits.holds(f))
    }

    /// Changes only the settings named in `patch` (top-level fields, each replaced as a whole; null is a value), so a client
    /// can't put back old values of the others. Everything else is as for `apply_settings`.
    pub async fn patch_settings(&self, patch: serde_json::Map<String, serde_json::Value>) -> Result<Settings, ApiError> {
        let network = patch.keys().any(|key| matches!(key.as_str(), "listen_port" | "upnp" | "dht" | "proxy" | "ip_filter"));
        self.apply(network, |settings| {
            let mut all = serde_json::to_value(settings).unwrap_or_default();
            for (field, value) in &patch {
                match all.get_mut(field) {
                    Some(old) if field != "schema" => *old = value.clone(),
                    _ => return Err(ApiError::new("invalid_input", "Drift has no setting of that name.").with_detail(field.clone())),
                }
            }
            serde_json::from_value(all).map_err(|e| ApiError::new("invalid_input", "That isn't a usable value for this setting.").with_detail(e.to_string()))
        }).await
    }

    /// A whole-settings replacement also owns the network fields.
    pub async fn apply_settings(&self, new: Settings) -> Result<Settings, ApiError> {
        self.apply(true, |_| Ok(new.clone())).await
    }

    async fn apply(&self, network: bool, compose: impl Fn(&Settings) -> Result<Settings, ApiError>) -> Result<Settings, ApiError> {
        let checked = |stored: &Settings| {
            let new = compose(stored)?.checked().and_then(|n| n.with_password_of(stored)).map_err(|m| ApiError::new("invalid_input", &m))?;
            if self.wants_off_limits(&new) {
                return Err(ApiError::off_limits());
            }
            Ok(new)
        };
        // Network writers serialize with manual and periodic refreshes. Ordinary
        // patches can commit while a source is slow, so compose again after the wait.
        let _network = if network { Some(self.net.updates.lock().await) } else { None };
        let candidate = if network {
            let old = self.settings.lock().unwrap().clone();
            let proposed = checked(&old)?;
            if network_changed(&old, &proposed) {
                self.net.prepare(&proposed, Refresh::IfDue, unix_now()).await.map_err(|e| {
                    eprintln!("filter preparation failed: {e}");
                    ApiError::new("network", "Couldn't apply the IP filter. Your previous network settings are still in use.")
                })?
            } else {
                None
            }
        } else {
            None
        };
        let _one = self.changing.lock().await;
        let stored = self.settings.lock().unwrap().clone();
        let new = checked(&stored)?;
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            eprintln!("{what}: {e}");
            ApiError::new("settings", "Couldn't save your settings. Check that the app data folder is writable.")
        };
        self.store.save(&new).map_err(|e| fail("settings save failed", &e))?;
        let before = std::mem::replace(&mut *self.settings.lock().unwrap(), new.clone());

        self.manager.sync_limits().await?;

        if network_changed(&before, &new) {
            if let Err(e) = self.net.activate(&new, candidate).await {
                eprintln!("network settings failed: {e}");
                // Put everything back so the saved settings always match what is actually running.
                let _ = self.store.save(&before);
                *self.settings.lock().unwrap() = before.clone();
                let _ = self.manager.sync_limits().await;
                let _ = self.net.apply(&before, Refresh::No, unix_now()).await;
                let why = match e {
                    EngineError::InvalidInput(_) => "That proxy address isn't valid. Use the form socks5://host:port.",
                    _ => "Couldn't apply the network settings. Is the port already in use? Your previous settings are still running.",
                };
                return Err(ApiError::new("network", why));
            }
        }
        Ok(before)
    }

    pub async fn search(&self, text: &str) -> Result<SearchReport, ApiError> {
        let enabled = self.settings.lock().unwrap().plugins.clone();
        let providers = self.plugins.search_providers(&enabled);
        if providers.is_empty() {
            return Err(ApiError::new("no_sources", "No search sources are turned on. Turn one on in Settings, under Plugins."));
        }
        let q = SearchQuery { text: text.trim().chars().take(200).collect(), limit: 50 };
        Ok(search::search_all(&providers, &q, search::DEFAULT_TIMEOUT).await)
    }

    /// Asks one search plugin a sample question so Settings can say whether it answers.
    pub async fn test_search_source(&self, id: &str) -> Result<search::SourceStatus, ApiError> {
        let enabled = self.settings.lock().unwrap().plugins.clone();
        let p = self.plugins.search_providers(&enabled).into_iter().find(|p| p.id() == id).ok_or_else(|| ApiError::new("search", "Turn the plugin on first, then test it."))?;
        let q = SearchQuery { text: "test".into(), limit: 1 };
        let mut report = search::search_all(&[p], &q, search::DEFAULT_TIMEOUT).await;
        Ok(report.sources.remove(0))
    }

    /// Moves the old built-in search settings (Internet Archive switch, Torznab indexers and their keys) into the
    /// plugins that replaced them. Safe to call on every start: once moved, there is nothing left to move.
    pub async fn migrate_search_to_plugins(&self) {
        search::migrate::run(&self.settings, self.store.as_ref(), &self.plugins, &self.secrets).await;
    }

    fn plugins_dir(&self) -> std::path::PathBuf {
        self.data_dir.join("plugins")
    }

    /// Switches off plugins that a registry update just brought in or gave more access, so they run only after
    /// the user turns them on again and sees the permission prompt. Call once, right after building the service.
    pub fn switch_off_unapproved_plugins(&self) {
        let ids = self.plugins.needs_approval();
        if ids.is_empty() {
            return;
        }
        let mut s = self.settings.lock().unwrap();
        let before = s.plugins.len();
        s.plugins.retain(|p| !ids.contains(p));
        if s.plugins.len() != before {
            let _ = self.store.save(&s);
        }
    }

    /// The registry's signed index, fetched only when the user has opted in.
    async fn registry_index(&self) -> Result<crate::plugins::registry::Index, ApiError> {
        use crate::plugins::registry;
        if !self.settings.lock().unwrap().plugin_registry {
            return Err(ApiError::new("registry_off", "Online plugin lookup is switched off. Turn it on first."));
        }
        registry::fetch_index(registry::INDEX_URL, registry::PUBKEY).await.map_err(registry_error)
    }

    /// Plugins the registry offers, each marked with the version installed now.
    pub async fn plugin_offers(&self) -> Result<Vec<crate::plugins::registry::Offer>, ApiError> {
        let index = self.registry_index().await?;
        let installed = self.list_plugins().into_iter().map(|p| (p.id, p.version)).collect();
        Ok(crate::plugins::registry::offers(&index, &installed))
    }

    /// Downloads, verifies and parks a plugin (or its update). It takes over at the next start.
    /// `version` is the one the user was shown; if the list has moved on, nothing is installed.
    pub async fn install_plugin(&self, id: &str, version: &str) -> Result<(), ApiError> {
        use crate::plugins::registry;
        let index = self.registry_index().await?;
        let (_, v) = registry::pick(&index, id).ok_or_else(|| registry_error(registry::RegistryError::NotFound))?;
        if v.version != version {
            return Err(ApiError::new("plugin", "The plugin list changed since you looked. Check again."));
        }
        // Never move a plugin backwards from here (an old signed list stays valid forever); rollback is its own action.
        if self.list_plugins().iter().any(|p| p.id == id && !registry::is_newer(&v.version, &p.version)) {
            return Err(ApiError::new("plugin", "That version is already installed, or an older one."));
        }
        let bytes = registry::download(v).await.map_err(registry_error)?;
        registry::stage(&self.plugins_dir(), id, v, &bytes).map_err(registry_error)
    }

    /// Parks the version that was replaced last time; it comes back at the next start.
    pub fn rollback_plugin(&self, id: &str) -> Result<(), ApiError> {
        crate::plugins::registry::stage_previous(&self.plugins_dir(), id).map_err(registry_error)
    }

    pub async fn set_plugin_settings(&self, id: &str, values: serde_json::Map<String, serde_json::Value>) -> Result<(), ApiError> {
        self.plugins.set_values(id, values).await.map_err(|m| ApiError::new("plugin", &m))
    }

    pub async fn set_plugin_secret(&self, id: &str, key: &str, value: &str) -> Result<(), ApiError> {
        self.plugins.set_secret(id, key, value).await.map_err(|m| ApiError::new("plugin", &m))
    }

    pub fn plugin_log(&self, id: &str) -> Result<String, ApiError> {
        self.plugins.log(id).map_err(|m| ApiError::new("plugin", &m))
    }

    pub fn list_plugins(&self) -> Vec<crate::plugins::PluginInfo> {
        self.plugins.list(&self.settings.lock().unwrap().plugins)
    }

    /// What each enabled simulator plugin says it simulates right now (asks the plugins, with short timeouts).
    pub async fn simulator_states(&self) -> Vec<crate::plugins::SimulatorState> {
        let enabled = self.settings.lock().unwrap().plugins.clone();
        self.plugins.simulator_states(&enabled).await
    }

    /// Switches simulation of one torrent on or off in one plugin and returns that plugin's refreshed state.
    pub async fn set_simulation(&self, plugin: &str, info_hash: &str, enabled: bool, options: Option<serde_json::Value>) -> Result<crate::plugins::SimulatorState, ApiError> {
        let on = self.settings.lock().unwrap().plugins.clone();
        let t = crate::simulator::torrent(&self.manager, info_hash).await.ok_or_else(|| ApiError::new("plugin", "That torrent isn't in the list."))?;
        self.plugins.set_simulation(&on, plugin, &t.info_hash, enabled, &t, options.as_ref()).await.map_err(|m| ApiError::new("plugin", &m))
    }

    /// What the per-torrent form of a simulator plugin starts from for one torrent.
    pub async fn simulator_options(&self, plugin: &str, info_hash: &str) -> Result<serde_json::Map<String, serde_json::Value>, ApiError> {
        let on = self.settings.lock().unwrap().plugins.clone();
        let hash = crate::search::normalize_hash(info_hash).ok_or_else(|| ApiError::new("plugin", "That isn't a torrent id."))?;
        self.plugins.simulator_options(&on, plugin, &hash).await.map_err(|m| ApiError::new("plugin", &m))
    }

    /// A simulator plugin's live statistics for one torrent.
    pub async fn simulator_status(&self, plugin: &str, info_hash: &str) -> Result<crate::plugins::SimStatus, ApiError> {
        let on = self.settings.lock().unwrap().plugins.clone();
        let hash = crate::search::normalize_hash(info_hash).ok_or_else(|| ApiError::new("plugin", "That isn't a torrent id."))?;
        self.plugins.simulator_status(&on, plugin, &hash).await.map_err(|m| ApiError::new("plugin", &m))
    }

    pub async fn update_ip_lists(&self) -> Result<crate::netctl::FilterStatus, ApiError> {
        self.refresh_ip_lists(Refresh::Force).await
    }

    /// A list refresh also applies the proxy and port. Read them under the same lock as settings saves.
    pub(crate) async fn refresh_ip_lists(&self, refresh: Refresh) -> Result<crate::netctl::FilterStatus, ApiError> {
        let _network = self.net.updates.lock().await;
        let s = self.settings.lock().unwrap().clone();
        if !s.ip_filter.enabled {
            return Ok(self.net.filter_status(&s));
        }
        self.net.apply(&s, refresh, unix_now()).await.map_err(|e| {
            eprintln!("ip list update failed: {e}");
            ApiError::new("network", "Couldn't apply the IP filter. Your previous network settings are still in use.")
        })
    }
}

fn registry_error(e: crate::plugins::registry::RegistryError) -> ApiError {
    ApiError::new("plugin", &e.to_string())
}

/// `write_playlist` for a torrent that has just finished: once "move when finished" is done with it, so the playlist is
/// next to the files and nothing appears in a folder that is being emptied.
pub async fn playlist_on_complete(manager: &Manager, engine: &dyn TorrentEngine, id: &TorrentId) -> Result<Option<PathBuf>, EngineError> {
    while manager.is_moving(id) {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    write_playlist(engine, id).await
}

/// Writes `<save folder>/<name>.m3u8` for a multi-file torrent, or `<name> (Drift).m3u8` when that name belongs
/// to something else: nothing is ever written over. Returns the path, or `None` when the torrent has fewer than
/// two video/audio files.
pub async fn write_playlist(engine: &dyn TorrentEngine, id: &TorrentId) -> Result<Option<PathBuf>, EngineError> {
    let d = engine.details(id).await?;
    let paths: Vec<String> = d.files.iter().filter(|f| f.selected).map(|f| f.path.clone()).collect();
    let Some(text) = playlist::m3u8(&paths) else { return Ok(None) };
    let safe: String = d.stats.name.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
    let name = if safe.trim().is_empty() { "playlist".to_string() } else { safe };
    // The torrent's own files are off limits even before they are on disk.
    let fold = |p: &str| p.replace('\\', "/").to_lowercase();
    let theirs: HashSet<String> = d.files.iter().map(|f| fold(&f.path)).collect();
    let failed = |why: String| EngineError::Backend(format!("playlist write failed: {why}"));
    for file in [format!("{name}.m3u8"), format!("{name} (Drift).m3u8")] {
        if theirs.contains(&fold(&file)) {
            continue;
        }
        let path = Path::new(&d.save_path).join(file);
        // The text depends only on the file list, so an identical file is the one from an earlier run.
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(Some(path));
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => return f.write_all(text.as_bytes()).map(|()| Some(path)).map_err(|e| failed(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(e.to_string())),
        }
    }
    Err(failed("both playlist names are already taken".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fake::FakeEngine;
    use crate::model::{AddRequest, AddSource};

    #[tokio::test]
    async fn a_slow_refresh_cannot_undo_a_new_proxy() {
        use crate::library::MemoryMetaStore;
        use crate::settings::{IpFilterSettings, IpList, JsonFileStore};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("drift-refresh-proxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}/list", listener.local_addr().unwrap());
        let list = IpList { id: "a".into(), name: "a".into(), source, enabled: true };
        let settings = Arc::new(std::sync::Mutex::new(Settings {
            ip_filter: IpFilterSettings { enabled: true, lists: vec![list] }, ..Default::default()
        }));
        let engine = Arc::new(FakeEngine::new());
        let svc = Service {
            manager: Arc::new(Manager::new(engine.clone(), Arc::new(MemoryMetaStore::default()), settings.clone())),
            engine: engine.clone(),
            net: Arc::new(NetControl::new(engine.clone(), dir.join("ipfilter"))),
            store: Arc::new(JsonFileStore::new(dir.join("settings.json"))),
            settings,
            secrets: Secrets::open(dir.join("secrets.json")),
            plugins: crate::plugins::Host::at(&dir),
            data_dir: dir.clone(),
            off_limits: OffLimits::new(&dir, None, []),
            changing: Default::default(),
        };
        let proxy = "socks5://127.0.0.1:9999";
        let change = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            // The source is still waiting. A theme or speed change must not queue behind it.
            let patch = serde_json::json!({"limits_enabled": true, "down_limit_kib": 128});
            tokio::time::timeout(std::time::Duration::from_secs(2), svc.patch_settings(patch.as_object().unwrap().clone()))
                .await.expect("non-network settings were blocked by a download").unwrap();
            let mut new = svc.settings.lock().unwrap().clone();
            assert_eq!(new.down_limit_kib, 128);
            new.proxy = Some(proxy.into());
            new.ip_filter.enabled = false;
            let save = svc.apply_settings(new);
            tokio::pin!(save);
            // Let the save start while the earlier list download still waits for its response.
            let early = tokio::select! {
                biased;
                result = &mut save => Some(result),
                _ = tokio::task::yield_now() => None,
            };
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n9.9.9.0/24\n").await.unwrap();
            match early {
                Some(result) => result,
                None => save.await,
            }.unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (status, ()) = tokio::join!(svc.update_ip_lists(), change);
            assert_eq!(status.unwrap().active_ranges, 1);
        }).await.unwrap();
        assert_eq!(engine.network().proxy.as_deref(), Some(proxy));
        assert!(engine.network().blocklist_file.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_playlist_of_a_finished_torrent_goes_to_the_folder_it_is_moved_to() {
        let root = std::env::temp_dir().join(format!("drift-playlist-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::create_dir_all(&old).unwrap();
        let engine = Arc::new(FakeEngine::new());
        let settings = Arc::new(std::sync::Mutex::new(Settings { move_on_complete: Some(new.clone()), ..Default::default() }));
        let manager = Arc::new(Manager::new(engine.clone(), Arc::new(crate::library::MemoryMetaStore::default()), settings));
        let id = manager.add(AddRequest::new(AddSource::Magnet("2".repeat(40))), None, vec![]).await.unwrap();
        engine.set_content(&id, "Album", &["01.mp3", "02.mp3"], &old);
        manager.tick().await.unwrap();
        engine.advance(&id, u64::MAX / 2);
        manager.tick().await.unwrap();
        assert!(manager.is_moving(&id));

        engine.hold_moves(true);
        let writing = tokio::spawn({
            let (manager, engine, id) = (manager.clone(), engine.clone(), id.clone());
            async move { playlist_on_complete(&manager, engine.as_ref(), &id).await }
        });
        let moving = tokio::spawn({
            let manager = manager.clone();
            async move { manager.run_pending_moves().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        engine.hold_moves(false);
        moving.await.unwrap();
        let path = tokio::time::timeout(std::time::Duration::from_secs(10), writing).await.unwrap().unwrap().unwrap();
        assert_eq!(path, Some(new.join("Album.m3u8")));
        assert_eq!(std::fs::read_dir(&old).unwrap().count(), 0, "nothing is left behind in the old folder");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_playlist_omits_skipped_tracks_but_reserves_their_paths() {
        let dir = std::env::temp_dir().join(format!("drift-playlist-picks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = FakeEngine::new();
        let id = engine.add(AddRequest::new(AddSource::Magnet("3".repeat(40)))).await.unwrap();
        engine.set_content(&id, "Mix", &["1.mp3", "2.mp3", "3.mp3", "Mix.m3u8"], &dir);
        engine.set_files(&id, vec![0], None).await.unwrap();
        assert!(write_playlist(&engine, &id).await.unwrap().is_none());
        engine.set_files(&id, vec![0, 2], None).await.unwrap();
        let path = write_playlist(&engine, &id).await.unwrap().unwrap();
        assert_eq!(path, dir.join("Mix (Drift).m3u8"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "#EXTM3U\n1.mp3\n3.mp3\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_playlist_never_overwrites_a_file_that_is_already_there() {
        let dir = std::env::temp_dir().join(format!("drift-playlist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = FakeEngine::new();
        let id = engine.add(AddRequest::new(AddSource::Magnet("1".repeat(40)))).await.unwrap();
        let write = || write_playlist(&engine, &id);

        // The torrent's own playlist, on disk, its name differing only in case.
        engine.set_content(&id, "Artist - Album", &["01.mp3", "02.mp3", "artist - album.M3U8"], &dir);
        std::fs::write(dir.join("artist - album.M3U8"), "theirs").unwrap();
        let ours = write().await.unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("artist - album.M3U8")).unwrap(), "theirs");
        assert_eq!(ours, dir.join("Artist - Album (Drift).m3u8"));
        assert_eq!(write().await.unwrap().unwrap(), ours, "a repeat run reuses its own file");

        // A torrent file of that name that isn't downloaded yet is not taken either.
        engine.set_content(&id, "Later", &["01.mp3", "02.mp3", "Later.m3u8"], &dir);
        assert_eq!(write().await.unwrap().unwrap(), dir.join("Later (Drift).m3u8"));
        assert!(!dir.join("Later.m3u8").exists());

        // A file of the user's own survives; with both names taken nothing is written over.
        engine.set_content(&id, "Mine", &["01.mp3", "02.mp3"], &dir);
        std::fs::write(dir.join("Mine.m3u8"), "my list").unwrap();
        assert_eq!(write().await.unwrap().unwrap(), dir.join("Mine (Drift).m3u8"));
        std::fs::write(dir.join("Mine (Drift).m3u8"), "my other list").unwrap();
        assert!(write().await.is_err());
        assert_eq!(std::fs::read_to_string(dir.join("Mine.m3u8")).unwrap(), "my list");
        assert_eq!(std::fs::read_to_string(dir.join("Mine (Drift).m3u8")).unwrap(), "my other list");
        let _ = std::fs::remove_dir_all(dir);
    }
}
