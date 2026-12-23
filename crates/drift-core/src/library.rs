//! Per-torrent bookkeeping the engine knows nothing about: category, tags, queue position, goals.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::jsonfile::JsonFile;
use crate::model::{Priority, TorrentId};
use crate::rules::Goal;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentMeta {
    pub category: Option<String>,
    pub tags: Vec<String>,
    /// Download-queue position; lower runs first.
    pub position: u64,
    /// Paused by the user on purpose: the queue never resumes it.
    pub user_paused: bool,
    /// Paused by the VPN guard, which resumes it when the VPN is back, also after a restart.
    pub guard_paused: bool,
    /// Overrides the global seeding goal when set.
    pub goal: Option<Goal>,
    /// The goal already fired once; resuming the torrent afterwards is respected.
    pub goal_reached: bool,
    /// Seconds spent seeding while the app was running.
    pub seed_secs: u64,
    /// Fractional seconds survive short scheduling rounds, never count closed time.
    #[serde(skip)]
    pub(crate) seed_fraction: std::time::Duration,
    #[serde(skip)]
    pub(crate) last_seed_tick: Option<std::time::Instant>,
    /// Unix seconds.
    pub added_at: u64,
    /// Unix seconds when it was seen to complete.
    pub finished_at: Option<u64>,
    /// This torrent's own speed limits in KiB/s; 0 = none.
    pub limit_down_kib: u32,
    pub limit_up_kib: u32,
    /// Its share of the overall speed limit when torrents compete for it.
    pub priority: Priority,
    /// Bytes the torrent had on disk the last time it was running. A restart that finds much less holds it back.
    pub progress_seen: u64,
    /// The data went missing from disk while Drift was closed: the torrent is held paused until you choose.
    pub files_missing: bool,
    /// Set while the torrent is being added in the background.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingAdd>,
}

/// An add that is still waiting for the torrent's details (a magnet link or address). Saved, so a restart carries on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingAdd {
    pub source: String,
    pub only_files: Option<Vec<usize>>,
    pub paused: bool,
}

pub type Library = BTreeMap<TorrentId, TorrentMeta>;

pub trait MetaStore: Send + Sync {
    /// Never fails: a missing or unreadable file gives an empty library.
    fn load(&self) -> Library;
    fn save(&self, library: &Library) -> std::io::Result<()>;
}

pub struct JsonMetaStore {
    file: JsonFile,
}

impl JsonMetaStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { file: JsonFile::new(path) }
    }
}

impl MetaStore for JsonMetaStore {
    fn load(&self) -> Library {
        self.file.load_json().unwrap_or_default()
    }

    fn save(&self, library: &Library) -> std::io::Result<()> {
        self.file.save(library)
    }
}

/// In-memory store for tests.
#[derive(Default)]
pub struct MemoryMetaStore(Mutex<Library>);

impl MetaStore for MemoryMetaStore {
    fn load(&self) -> Library {
        self.0.lock().unwrap().clone()
    }
    fn save(&self, library: &Library) -> std::io::Result<()> {
        *self.0.lock().unwrap() = library.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("drift-library-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn round_trips_with_string_keys() {
        let dir = tmp("rt");
        let store = JsonMetaStore::new(dir.join("library.json"));
        let mut lib = Library::new();
        lib.insert(
            TorrentId("abc".into()),
            TorrentMeta { category: Some("Linux".into()), tags: vec!["iso".into()], position: 7, goal: Some(Goal { ratio: Some(2.0), minutes: None }), ..Default::default() },
        );
        store.save(&lib).unwrap();
        assert_eq!(store.load(), lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_fields_default_and_garbage_is_kept_aside() {
        let dir = tmp("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("library.json");
        std::fs::write(&path, br#"{"abc":{"category":"X"}}"#).unwrap();
        let lib = JsonMetaStore::new(&path).load();
        assert_eq!(lib[&TorrentId("abc".into())].category.as_deref(), Some("X"));
        assert!(!lib[&TorrentId("abc".into())].user_paused);

        std::fs::write(&path, b"{ nope").unwrap();
        assert!(JsonMetaStore::new(&path).load().is_empty());
        assert!(path.with_extension("json.bad").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_library_that_is_busy_is_never_replaced_by_an_empty_one() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tmp("busy");
        let path = dir.join("library.json");
        let mine = Library::from([(TorrentId("abc".into()), TorrentMeta { position: 7, ..Default::default() })]);
        JsonMetaStore::new(&path).save(&mine).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let hold = || std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();

        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(held);
        });
        assert_eq!(JsonMetaStore::new(&path).load(), mine);
        release.join().unwrap();

        let store = JsonMetaStore::new(&path);
        let held = hold();
        assert!(store.load().is_empty());
        drop(held);
        assert!(store.save(&Library::new()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(dir);
    }
}
