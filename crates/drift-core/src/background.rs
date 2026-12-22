//! The long-running housekeeping loops shared by the desktop app and the headless server. Each runs forever:
//! spawn it on the host's runtime and let the host decide what to do with the events.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::guard::adapters;
use crate::manager::{GuardStatus, Manager, SharedSettings};
use crate::model::{AddRequest, AddSource, TorrentId};
use crate::plugins::{Action, Host};
use crate::netctl::{NetControl, Refresh};
use crate::watch;

/// What the watch folder did with a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    Added(String),
    Invalid(String),
    /// Other files are where the torrent would save its own.
    Taken(String),
}

/// Every 5 s: `.torrent` files dropped in the watch folder are added once, then renamed.
pub async fn watch_folder(manager: Arc<Manager>, settings: SharedSettings, on_event: impl Fn(WatchEvent) + Send) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let dir = settings.lock().unwrap().watch_dir.clone();
        let Some(dir) = dir else { continue };
        for f in watch::scan(&dir, SystemTime::now()) {
            let name = f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match manager.add(AddRequest::new(AddSource::FileBytes(f.bytes)), None, Vec::new()).await {
                Ok(_) => {
                    let _ = watch::mark(&f.path, watch::Outcome::Added);
                    on_event(WatchEvent::Added(name));
                }
                // Not a torrent: wait until the file has stopped changing, then set it aside.
                Err(crate::engine::EngineError::InvalidInput(_)) if f.settled => {
                    let _ = watch::mark(&f.path, watch::Outcome::Invalid);
                    on_event(WatchEvent::Invalid(name));
                }
                // Trying again every few seconds would read those files each time.
                Err(crate::engine::EngineError::Backend(e)) if e.contains(crate::engine::TAKEN) => {
                    eprintln!("watch folder: {name}: {e}");
                    if watch::mark(&f.path, watch::Outcome::Refused).is_ok() {
                        on_event(WatchEvent::Taken(name));
                    }
                }
                Err(e) => eprintln!("watch folder: {name}: {e}"),
            }
        }
    }
}

/// What the post-processing plugins did, for the host to show: a plain sentence and whether it went wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginNotice {
    pub text: String,
    pub error: bool,
}

/// Every 3 s: tells the enabled `postprocess` plugins about torrents that just finished and carries out what they
/// ask for. Seeding never waits for this and a failing plugin only produces a notice. A torrent still being moved by
/// the built-in "move when finished" waits until that is done, so the plugin sees its final folder.
pub async fn postprocess(manager: Arc<Manager>, plugins: Arc<Host>, settings: SharedSettings, on_notice: impl Fn(PluginNotice) + Send) {
    // Torrents to tell plugins about, with how many times looking them up has failed.
    let mut waiting: Vec<(TorrentId, u8)> = Vec::new();
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        waiting.extend(manager.take_finished().into_iter().map(|id| (id, 0)));
        let enabled = settings.lock().unwrap().plugins.clone();
        if !plugins.has_postprocessors(&enabled) {
            waiting.clear();
            continue;
        }
        for (id, tries) in std::mem::take(&mut waiting) {
            if manager.is_moving(&id) {
                waiting.push((id, tries));
                continue;
            }
            let Ok(info) = manager.finished_info(&id).await else {
                // The engine may be busy (for example restarting after a network change): try again a few times.
                if tries < 5 {
                    waiting.push((id, tries + 1));
                }
                continue;
            };
            for (plugin, result) in plugins.completed(&enabled, &info).await {
                match result {
                    Err(()) => on_notice(PluginNotice { text: format!("{plugin} couldn't process {}. The torrent keeps seeding.", info.name), error: true }),
                    Ok(actions) => {
                        for a in actions {
                            match a {
                                Action::Notify(m) => on_notice(PluginNotice { text: format!("{plugin}: {m}"), error: false }),
                                Action::Move(dest) => {
                                    if manager.relocate(&id, &dest).await.is_err() {
                                        on_notice(PluginNotice { text: format!("{plugin} asked to move {}, but it couldn't be moved.", info.name), error: true });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// At once, then every 2 s while enabled, so a dropped VPN adapter is noticed quickly. `on_change` fires when the status changes.
pub async fn vpn_guard(manager: Arc<Manager>, settings: SharedSettings, on_change: impl Fn(&GuardStatus) + Send) {
    let mut last: Option<GuardStatus> = None;
    loop {
        let enabled = settings.lock().unwrap().vpn_guard.enabled;
        // Adapter enumeration blocks briefly, so keep it off the async threads.
        let list = if enabled { tokio::task::spawn_blocking(adapters).await.unwrap_or_default() } else { Vec::new() };
        if let Ok(status) = manager.guard_check(&list).await {
            if last.as_ref() != Some(&status) {
                on_change(&status);
                last = Some(status);
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A little after start and then every 6 hours: refresh IP lists older than a week.
pub async fn ip_filter_refresh(net: Arc<NetControl>, settings: SharedSettings) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        let s = settings.lock().unwrap().clone();
        if s.ip_filter.enabled {
            if let Err(e) = net.apply(&s, Refresh::IfDue, unix_now()).await {
                eprintln!("ip list refresh failed: {e}");
            }
        }
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fake::FakeEngine;
    use crate::guard::{Verdict, VpnGuard};
    use crate::library::MemoryMetaStore;
    use crate::settings::Settings;

    #[tokio::test]
    async fn a_watched_torrent_whose_place_is_taken_is_set_aside() {
        let dir = std::env::temp_dir().join(format!("drift-watch-taken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.torrent"), b"d4:infoe").unwrap();
        let settings: SharedSettings = Arc::new(std::sync::Mutex::new(Settings { watch_dir: Some(dir.clone()), ..Default::default() }));
        let engine = Arc::new(FakeEngine::new());
        engine.fail_adds(Some(&format!("{}: x", crate::engine::TAKEN)));
        let manager = Arc::new(Manager::new(engine, Arc::new(MemoryMetaStore::default()), settings.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watching = tokio::spawn(watch_folder(manager, settings, move |e| {
            let _ = tx.send(e);
        }));
        let first = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await.expect("nothing was said");
        assert_eq!(first, Some(WatchEvent::Taken("a.torrent".into())));
        assert!(dir.join("a.torrent.refused").exists() && !dir.join("a.torrent").exists());
        watching.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_guard_checks_at_once_when_the_app_starts() {
        // No adapter is chosen, which counts as unprotected on every computer.
        let settings: SharedSettings = Arc::new(std::sync::Mutex::new(Settings { vpn_guard: VpnGuard { enabled: true, ..Default::default() }, ..Default::default() }));
        let manager = Arc::new(Manager::new(Arc::new(FakeEngine::new()), Arc::new(MemoryMetaStore::default()), settings.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let guard = tokio::spawn(vpn_guard(manager, settings, move |s| {
            let _ = tx.send(s.state);
        }));
        let first = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await.expect("it slept first");
        assert_eq!(first, Some(Verdict::Unprotected));
        guard.abort();
    }
}
