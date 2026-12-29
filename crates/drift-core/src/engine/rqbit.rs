//! Adapter over `librqbit` 9.0.1. This is the ONLY file allowed to use librqbit (CLAUDE.md rule 2).

use std::borrow::Cow;
use std::collections::HashSet;
use std::net::{Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use librqbit::api::TorrentIdOrHash;
use librqbit::http_api_types::PeerStatsFilter;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, ListenerOptions, ManagedTorrent, Session,
    SessionOptions, SessionPersistenceConfig, TorrentStatsState,
};
use serde::{Deserialize, Serialize};

use super::{EngineError, OpenFile, Result, TorrentEngine, ASTRAY, TAKEN};
use crate::errors::plain_error;
use crate::existing::{self, Refused, Wanted};
use crate::fsmove::{self, Settled, Side};
use crate::model::*;
use crate::off_limits::{saves_inside, OffLimits};

#[derive(Clone)]
pub struct RqbitConfig {
    /// Default download folder.
    pub output_dir: PathBuf,
    /// Listen address; `None` lets librqbit pick (dual-stack, random port).
    pub listen: Option<SocketAddr>,
    pub dht: bool,
    pub upnp: bool,
    /// Where the torrent list is saved so it survives restarts; `None` disables persistence.
    pub persistence_dir: Option<PathBuf>,
    /// `socks5://[user:pass@]host:port`.
    pub proxy: Option<String>,
    /// Normalised IP filter list (`name:start-end` lines).
    pub blocklist_file: Option<PathBuf>,
    /// Starts held (see `TorrentEngine::set_held`): the saved torrents come back paused.
    pub held: bool,
    /// Where no torrent may be added or moved to, besides `persistence_dir`.
    pub off_limits: OffLimits,
}

impl Default for RqbitConfig {
    fn default() -> Self {
        Self { output_dir: PathBuf::new(), listen: None, dht: true, upnp: false, persistence_dir: None, proxy: None, blocklist_file: None, held: false, off_limits: OffLimits::default() }
    }
}

impl RqbitConfig {
    /// Only the settings that need a new session when they change.
    fn network_key(&self) -> (Option<SocketAddr>, bool, bool, &Option<String>, &Option<PathBuf>) {
        (self.listen, self.dht, self.upnp, &self.proxy, &self.blocklist_file)
    }
}

/// What the storage of a session shares with the engine (Windows only; see `sparse_storage`).
#[cfg(windows)]
type Link = sparse_storage::SessionLink;
#[cfg(not(windows))]
type Link = ();

pub struct RqbitEngine {
    session: RwLock<Arc<Session>>,
    link: Mutex<Link>,
    cfg: Mutex<RqbitConfig>,
    limits: Mutex<Limits>,
    /// Written by what replaces the session, read by what changes its torrents: a change to a session on its way out would be
    /// lost. Never held while a magnet is looked up or files are moved. Taken after `moves` when both are needed.
    rebuild: tokio::sync::RwLock<()>,
    /// One at a time: a move, or finishing the ones that were cut short. Its holder is the only one to act on the notes in
    /// `<persistence_dir>/moves`.
    moves: Arc<tokio::sync::Mutex<()>>,
    /// Something of a move is still to be done, and `list` tries again from this moment on.
    unfinished: Mutex<Option<Instant>>,
    /// The files of the unfinished moves being put right in the background, for `list` to do the rest.
    settling: tokio::sync::Mutex<Option<tokio::task::JoinHandle<Settling>>>,
    geo: crate::geoip::GeoIp,
    /// What was in the IP list the session loaded. The list keeps its file name when it changes, and is only read at start.
    filter: Mutex<Option<[u8; 32]>>,
    held: tokio::sync::watch::Sender<bool>,
    held_back: Vec<TorrentId>,
}

/// Torrents a session brought back paused only because of the hold.
type HeldBack = Arc<Mutex<Vec<TorrentId>>>;

/// `None` without a list, or when it can't be read right now.
fn filter_print(cfg: &RqbitConfig) -> Option<[u8; 32]> {
    use sha2::Digest;
    cfg.blocklist_file.as_ref().and_then(|f| std::fs::read(f).ok()).map(|b| sha2::Sha256::digest(b).into())
}

/// Everything needed to add a torrent again exactly as it was.
#[derive(Serialize, Deserialize)]
struct Saved {
    hash: String,
    /// The .torrent file, base64.
    torrent: String,
    paused: bool,
    only_files: Option<Vec<usize>>,
    limits: LimitsConfig,
    output: PathBuf,
    files: Vec<PathBuf>,
}

/// A move under way. It is on disk (`<persistence_dir>/moves/<hash>.json`) from before the torrent leaves the session until
/// it is back in it, so that a crash, or a torrent list that can't be saved just then, never loses the torrent.
#[derive(Serialize, Deserialize)]
struct Move {
    torrent: Saved,
    to: PathBuf,
    files: Vec<fsmove::Item>,
    /// Paths that must stay free at the destination. Skipped paths can still be occupied at the source.
    #[serde(default)]
    absent: Vec<PathBuf>,
    /// Every file is whole in `to`, so that is where the torrent is now.
    moved: bool,
    /// The torrent is back in the session and runs in `to` (or was removed since, without its files). Only an original that
    /// couldn't be deleted is left.
    #[serde(default)]
    only_spares: bool,
    /// Originals that earlier moves of this torrent left, and the folders they are in.
    #[serde(default)]
    older: Vec<(PathBuf, Vec<fsmove::Item>)>,
}

/// A move from its note: where the note is, and how far its files are.
type Found = (PathBuf, Move, std::io::Result<Settled>);

/// What the background part of finishing moves gives back: `moves`, still held, what `Move::unfinished` found, and how long
/// that took.
type Settling = (tokio::sync::OwnedMutexGuard<()>, (Vec<Found>, bool), Duration);

/// How long until an original that is in use is looked at again. A torrent that is out of the list is tried at every tick.
const SPARE_PAUSE: Duration = Duration::from_secs(60);

fn move_file(persistence_dir: &Path, hash: &str) -> PathBuf {
    persistence_dir.join("moves").join(format!("{hash}.json"))
}

/// Only folder and file names: no `..`, no root, no drive. (`folder.join("D:x")` leaves the folder on Windows, and `a:b` is a
/// hidden stream there.)
fn plain_relative(p: &Path) -> bool {
    p.components().all(|c| matches!(c, std::path::Component::Normal(s) if !cfg!(windows) || !s.to_string_lossy().contains(':')))
}

/// What the folder of a torrent called `name` could be called before 0.1.58: what `folder_name` made of it then, and the name as
/// it is, which librqbit used when it chose the folder.
fn old_folder_names(name: &str) -> [PathBuf; 2] {
    let then: String = name.chars().map(|c| if r#"/:*?"<>|"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    [then.trim().trim_end_matches('.').trim().into(), name.into()]
}

/// Whether a torrent's saved folder is one its name led to, outside the folder the user chose. Before 0.1.58 a name could do
/// that: with `..`, by starting at the root of the drive (`\ProgramData\x`), or by being a share (`\\host\share`), which
/// Windows signs in to as soon as it is looked at. A share the user chose is no such thing. New folders never have a `..` (see
/// `without_dots`).
fn led_astray(folder: &Path, name: impl FnOnce() -> Option<String>) -> bool {
    use std::path::Component;
    if folder.components().any(|c| c == Component::ParentDir) {
        return true;
    }
    // Joining a name that starts at a root keeps only the drive or share of the save folder, or not even that.
    let drive = match folder.components().next() {
        Some(Component::Prefix(p)) => PathBuf::from(p.as_os_str()),
        _ => PathBuf::new(),
    };
    name().is_some_and(|name| old_folder_names(&name).iter().any(|n| n.has_root() && folder == drive.join(n)))
}

/// Whether `folder` is on a share that the torrent's name led to: not even looked at, because Windows signs in to it. (A folder
/// with `..` can be on a share the user chose; that one may be looked at.)
fn on_share_of_name(folder: &Path, name: Option<&str>) -> bool {
    use std::path::{Component, Prefix};
    fn share(p: &Path) -> Option<Prefix<'_>> {
        match p.components().next() {
            Some(Component::Prefix(p)) if !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => Some(p.kind()),
            _ => None,
        }
    }
    share(folder).is_some_and(|s| name.is_none_or(|n| old_folder_names(n).iter().any(|n| share(n) == Some(s))))
}

/// A folder the user typed with `..` in it, written without.
// ponytail: goes by the text alone, so off Windows a `..` after a link means the folder the link is in.
fn without_dots(folder: &Path) -> PathBuf {
    use std::path::Component;
    if !folder.components().any(|c| c == Component::ParentDir) {
        return folder.to_path_buf();
    }
    let mut clean = PathBuf::new();
    for c in std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf()).components() {
        match c {
            Component::ParentDir => drop(clean.pop()),
            c => clean.push(c),
        }
    }
    clean
}

fn is_astray(h: &ManagedTorrent) -> bool {
    led_astray(h.output_folder(), || h.name())
}

/// Whether the torrent is held on a share its name led to (see `on_share_of_name`).
fn held_on_share(h: &ManagedTorrent) -> bool {
    is_astray(h) && on_share_of_name(h.output_folder(), h.name().as_deref())
}

/// `folder` in a form to compare, whatever way it is written and whether it exists or not.
fn real(folder: &Path) -> PathBuf {
    let p = std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf());
    let p = p.ancestors().find_map(|a| Some(std::fs::canonicalize(a).ok()?.join(p.strip_prefix(a).ok()?))).unwrap_or(p);
    if cfg!(windows) { p.to_string_lossy().to_lowercase().into() } else { p }
}

/// Tries a small file operation a few times: Windows refuses it while a virus scanner looks at the file.
fn insist(mut f: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    for _ in 0..3 {
        if f().is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    f()
}

impl Move {
    fn folder(&self) -> &Path {
        if self.moved { &self.to } else { &self.torrent.output }
    }

    fn save(&self, file: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        insist(|| crate::jsonfile::write_atomic(file, &json))?;
        // Originals are deleted on the strength of it.
        fsmove::flush_name(file)
    }

    /// `save`, unless there is no place for notes.
    fn save_to(&self, file: Option<&Path>) -> std::io::Result<()> {
        file.map_or(Ok(()), |f| self.save(f))
    }

    /// The note is a plain file that anything can write, and it gets files renamed and deleted: it has to be about the
    /// torrent it is named after, and about nothing but that torrent's files.
    fn check(&self, file: &Path, persistence_dir: &Path) -> std::result::Result<(), String> {
        let bytes = base64::prelude::BASE64_STANDARD.decode(&self.torrent.torrent).map_err(|e| e.to_string())?;
        let meta = librqbit::torrent_from_bytes(&bytes).map_err(|e| e.to_string())?;
        let hash = meta.info_hash.as_string();
        if self.torrent.hash != hash || file.file_stem().is_none_or(|n| *n != *hash) {
            return Err("it is for another torrent".into());
        }
        let info = meta.info.data.validate().map_err(|e| e.to_string())?;
        #[allow(unused_mut)]
        let mut own: HashSet<PathBuf> = info.iter_file_details().map(|f| f.filename.to_pathbuf()).collect();
        #[cfg(windows)]
        own.insert(sparse_storage::skipped_store(Path::new(""), &meta.info_hash));
        if let Some(f) = self.files.iter().chain(self.older.iter().flat_map(|(_, f)| f)).map(|(f, _)| f).chain(&self.absent).find(|f| !plain_relative(f) || !own.contains(*f)) {
            return Err(format!("{} is not a file of the torrent", f.display()));
        }
        let files: Vec<&Path> = self.files.iter().map(|(f, _)| f.as_path()).collect();
        // Not asked of the old folder: a torrent that an older Drift saved in there may be moved out.
        if saves_inside(&self.to, &files, persistence_dir) {
            return Err(super::OWN_FOLDER.into());
        }
        Ok(())
    }

    fn drop_file(file: &Path) {
        let gone = insist(|| match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        });
        if let Err(e) = gone {
            eprintln!("couldn't delete {}: {e}", file.display());
        }
    }

    /// The folders with originals that may be left, once the torrent is back.
    fn spares(self) -> Vec<(PathBuf, Vec<fsmove::Item>)> {
        std::iter::once((self.torrent.output, self.files)).chain(self.older).filter(|(_, files)| !files.is_empty()).collect()
    }

    /// Deletes the originals that are left, as far as that is possible now (see `Side::InUse`).
    fn tidy(&self, quick: bool) -> Settled {
        let left = |from: &Path, files: &[fsmove::Item]| !matches!(fsmove::settle(from, &self.to, files, Side::InUse, quick), Ok(Settled::Done));
        let mut any = left(&self.torrent.output, &self.files);
        for (from, files) in &self.older {
            any |= left(from, files);
        }
        if any { Settled::SpareLeft } else { Settled::Done }
    }

    /// Deletes the folders the torrent was moved out of, if they are empty now and were made for it. The save folder of a
    /// single file is not.
    fn drop_old_folders(&self) {
        let Some(name) = base64::prelude::BASE64_STANDARD.decode(&self.torrent.torrent).ok().and_then(|b| torrent_name(&b)) else { return };
        for folder in std::iter::once(&self.torrent.output).chain(self.older.iter().map(|(f, _)| f)) {
            let its_own = folder.file_name().is_some_and(|f| *f == *folder_name(&name)) && !led_astray(folder, || Some(name.clone()));
            // A link would go even if its target is full.
            let no_link = || std::fs::symlink_metadata(folder).is_ok_and(|m| m.is_dir());
            if its_own && no_link() && real(folder) != real(&self.to) {
                // Refused if anything is in it.
                let _ = std::fs::remove_dir(folder);
            }
        }
    }

    /// For a torrent that is in the session where it belongs: nothing is left but perhaps originals to delete. Says how
    /// long to wait before trying that.
    fn torrent_is_back(mut self, file: &Path, settled: Settled) -> Option<Duration> {
        if settled == Settled::Done && (self.only_spares || self.older.is_empty()) {
            if self.moved {
                self.drop_old_folders();
            }
            Self::drop_file(file);
            return None;
        }
        if !self.only_spares {
            if !self.moved {
                // Undone: only those of earlier moves are left, and their copies are where the torrent is.
                self.to = self.torrent.output.clone();
                self.files.clear();
            }
            (self.moved, self.only_spares) = (true, true);
            if let Err(e) = self.save(file) {
                eprintln!("couldn't write {}: {e}", file.display());
            }
        }
        Some(SPARE_PAUSE)
    }

    /// The moves that were not finished, with the files of each put on the side that counts (see `fsmove::settle`, also for
    /// `quick`). One that makes no sense is left alone; the flag says that one is locked right now.
    fn unfinished(persistence_dir: &Path, quick: bool) -> (Vec<Found>, bool) {
        let mut locked = false;
        let dir = match std::fs::read_dir(persistence_dir.join("moves")) {
            Ok(d) => d,
            Err(e) => return (Vec::new(), e.kind() != std::io::ErrorKind::NotFound),
        };
        let files = dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json"));
        let moves = files
            .filter_map(|file| {
                let mut bytes = Vec::new();
                if let Err(e) = insist(|| std::fs::read(&file).map(|b| bytes = b)) {
                    locked = true;
                    eprintln!("can't read {} now: {e}", file.display());
                    return None;
                }
                let mv: Move = serde_json::from_slice(&bytes).inspect_err(|e| eprintln!("{} makes no sense: {e}", file.display())).ok()?;
                if let Err(why) = mv.check(&file, persistence_dir) {
                    eprintln!("{} is not a move of Drift's, leaving it alone: {why}", file.display());
                    return None;
                }
                let settled = if mv.moved && mv.only_spares {
                    Ok(mv.tidy(quick))
                } else {
                    let side = if mv.moved { Side::New } else { Side::Old };
                    fsmove::settle(&mv.torrent.output, &mv.to, &mv.files, side, quick)
                };
                if let Err(e) = &settled {
                    eprintln!("a move of {} is still unfinished: {e}", mv.torrent.hash);
                }
                Some((file, mv, settled))
            })
            .collect();
        (moves, locked)
    }
}

/// `file:///C:/dir/a%20b.txt`, which is how the engine takes a list from disk.
fn file_url(p: &Path) -> String {
    let path = p.display().to_string().replace('\\', "/").replace('%', "%25").replace(' ', "%20");
    format!("file:///{}", path.trim_start_matches('/'))
}

/// librqbit keeps every file of a torrent open for writing for as long as the torrent exists, even when it is paused or
/// finished, and Windows will not start a program (or show its icon) while anything holds it open for writing. A
/// downloaded game's `.exe` then fails with "being used by another process". This is librqbit's file storage with that
/// fixed: files are read through read-only handles, and a file is opened for writing only while data is arriving for it
/// (the handle goes away a couple of seconds after the last write, and when the torrent is paused).
///
/// It also keeps a file you did not pick out of your folder. Such a file is only written where it shares a download
/// piece with a file you picked (a few hundred KB at its start and end). librqbit would create the whole file for that,
/// at full length, and its own attempt to make it sparse never takes effect on Windows. Here those bytes go into one small
/// hidden file in the torrent's folder (`.drift-skipped-…`), and the real file is only created when you pick it
/// (the bytes are then moved into it). A file that already exists is used as it is.
#[cfg(windows)]
mod sparse_storage {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::fs::{File, OpenOptions};
    use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
    use std::time::{Duration, Instant};

    use anyhow::Context;
    use librqbit::api::TorrentIdOrHash;
    use librqbit::dht::Id20;
    use librqbit::storage::filesystem::FilesystemStorageFactory;
    use librqbit::storage::{BoxStorageFactory, StorageFactory, TorrentStorage};
    use librqbit::{ManagedTorrentShared, Session, TorrentMetadata};

    /// How long a file stays open for writing after its last write.
    const WRITER_IDLE: Duration = Duration::from_secs(2);

    /// Where to find the session (and so each torrent's folder), plus what the storages of one session share: which
    /// torrents were checked for a clash, the hidden file of each torrent, and the storage of each torrent (so a change
    /// of picks reaches it). The session is built after the factory, so the link is filled in a moment later; torrents
    /// restored while the session is starting wait for it.
    #[derive(Clone, Default)]
    pub struct SessionLink(Arc<LinkInner>);

    #[derive(Default)]
    struct LinkInner {
        session: RwLock<Weak<Session>>,
        set: AtomicBool,
        /// The session is still starting and adding back the torrents it saved.
        restoring: AtomicBool,
        /// Torrents whose files were already checked for a clash when first added.
        checked: Mutex<HashSet<Id20>>,
        /// One hidden file per torrent, shared by every storage the torrent goes through (a recheck makes a new one
        /// while the old one may still be finishing), so two of them never write to the same log.
        stores: Mutex<HashMap<Id20, Arc<Mutex<Option<Store>>>>>,
        files: Mutex<HashMap<Id20, Weak<Files>>>,
        /// Every storage that may have files open for writing (a recheck leaves the old one finishing next to the new
        /// one), for the one task that closes the idle ones.
        sweep: Mutex<Vec<Weak<Files>>>,
        sweeping: AtomicBool,
    }

    impl SessionLink {
        pub fn set(&self, session: &Arc<Session>) {
            *self.0.session.write().unwrap() = Arc::downgrade(session);
            self.0.restoring.store(false, Ordering::Release);
            self.0.set.store(true, Ordering::Release);
        }

        pub fn begin_restore(&self) {
            self.0.restoring.store(true, Ordering::Release);
        }

        fn restoring(&self) -> bool {
            self.0.restoring.load(Ordering::Acquire)
        }

        /// The session could not be built: whoever is waiting for it gives up.
        pub fn fail(&self) {
            self.0.restoring.store(false, Ordering::Release);
            self.0.set.store(true, Ordering::Release);
        }

        fn get(&self) -> anyhow::Result<Arc<Session>> {
            // A start with many torrents and a slow disk can take a while; reading before the session is known would
            // look like damaged files and throw away what the engine knows about finished pieces.
            for _ in 0..6000 {
                if self.0.set.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            self.0.session.read().unwrap().upgrade().context("the session has shut down")
        }

        /// One task for the whole session closes the files nobody has written to for a while. (It used to be a task per
        /// torrent, each waking every second for as long as the torrent existed.) It ends with the session's storages.
        fn sweep(&self, files: &Arc<Files>) {
            self.0.sweep.lock().unwrap().push(Arc::downgrade(files));
            let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
            if self.0.sweeping.swap(true, Ordering::AcqRel) {
                return;
            }
            let link = Arc::downgrade(&self.0);
            rt.spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                loop {
                    tick.tick().await;
                    let Some(link) = link.upgrade() else { break };
                    // Taken out first: a slow close must not hold the lock a torrent being added also needs.
                    let live: Vec<Arc<Files>> = {
                        let mut all = link.sweep.lock().unwrap();
                        all.retain(|f| f.strong_count() > 0);
                        all.iter().filter_map(Weak::upgrade).collect()
                    };
                    for files in live {
                        files.close_idle_writers();
                    }
                }
            });
        }

        fn store_for(&self, hash: Id20) -> Arc<Mutex<Option<Store>>> {
            self.0.stores.lock().unwrap().entry(hash).or_default().clone()
        }

        /// A torrent is going away or moving: everything remembered about it (including where its hidden file is).
        pub fn forget(&self, hash: &Id20) {
            self.0.checked.lock().unwrap().remove(hash);
            self.0.stores.lock().unwrap().remove(hash);
            self.0.files.lock().unwrap().remove(hash);
        }

        /// A torrent that was here before comes back: its files are its own, so there is no clash to look for (and
        /// nothing is opened or created, so it can come back while its drive is away).
        pub fn known(&self, hash: &Id20) {
            self.0.checked.lock().unwrap().insert(*hash);
        }

        /// It didn't come after all.
        pub fn not_known(&self, hash: &Id20) {
            self.0.checked.lock().unwrap().remove(hash);
        }

        /// The user changed which files of a torrent are picked. Called before the torrent itself is told, so the files
        /// that are now picked get their stored bytes written into the real file first.
        pub fn set_picks(&self, hash: &Id20, picked: &HashSet<usize>) {
            let files = self.0.files.lock().unwrap().get(hash).and_then(Weak::upgrade);
            if let Some(files) = files {
                files.set_picks(picked);
            }
        }
    }

    #[derive(Clone)]
    pub struct SparseFactory(pub SessionLink);

    impl StorageFactory for SparseFactory {
        type Storage = Box<dyn TorrentStorage>;

        fn create(&self, shared: &ManagedTorrentShared, metadata: &TorrentMetadata) -> anyhow::Result<Box<dyn TorrentStorage>> {
            // The one gate every torrent passes (added, magnet, restored) before anything touches the disk: librqbit
            // accepts a `:`.
            for f in &metadata.file_infos {
                anyhow::ensure!(super::plain_relative(&f.relative_filename), "unsafe file path in torrent: {:?}", f.relative_filename);
            }
            let files = Arc::new(Files {
                hash: shared.info_hash,
                link: self.0.clone(),
                folder: OnceLock::new(),
                epoch: Instant::now(),
                store: self.0.store_for(shared.info_hash),
                tidied: AtomicBool::new(false),
                made_all: AtomicBool::new(false),
                picked: Mutex::new(None),
                piece_len: u64::from(metadata.lengths().default_piece_length()),
                total: metadata.lengths().total_length(),
                slots: metadata
                    .file_infos
                    .iter()
                    .map(|f| Slot {
                        rel: f.relative_filename.clone(),
                        padding: f.attrs.padding,
                        start: f.offset_in_torrent,
                        len: f.len,
                        reader: RwLock::new(None),
                        writer: RwLock::new(None),
                        last_write: AtomicU64::new(0),
                    })
                    .collect(),
            });
            self.0.0.files.lock().unwrap().insert(shared.info_hash, Arc::downgrade(&files));
            self.0.sweep(&files);
            Ok(Box::new(SparseStorage {
                files,
                // Only used to delete files and empty folders, which it knows the torrent's folder for.
                fs: Arc::new(FilesystemStorageFactory::default().create(shared, metadata)?),
                alive: Arc::new(AtomicBool::new(true)),
                // The check that runs when a torrent starts reads parts of files that were never downloaded.
                lenient: true,
            }))
        }

        /// The session saver only accepts the filesystem storage; this is that storage (same files, same layout).
        fn is_type_id(&self, type_id: std::any::TypeId) -> bool {
            type_id == std::any::TypeId::of::<FilesystemStorageFactory>()
        }

        fn clone_box(&self) -> BoxStorageFactory {
            Box::new(self.clone())
        }
    }

    /// Where the bytes of the files you did not pick are kept: the torrent's folder, hidden.
    pub fn skipped_store(folder: &Path, hash: &Id20) -> PathBuf {
        folder.join(format!(".drift-skipped-{}", &hash.as_string()[..12]))
    }

    /// A name alone is insufficient if a different file has taken the store's place.
    pub fn remove_store(path: &Path) -> std::io::Result<()> {
        use std::io::Read;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(std::io::Error::other("not a Drift skipped-file store"));
        }
        if meta.len() > 0 {
            let mut signature = [0; 4];
            File::open(path)?.read_exact(&mut signature)?;
            if meta.len() < HEADER || u32::from_le_bytes(signature) != MAGIC {
                return Err(std::io::Error::other("not a Drift skipped-file store"));
            }
        }
        std::fs::remove_file(path)
    }

    /// Whether a file on disk is the nearly empty stub an older Drift left for a skipped file: sparse, and holding no more
    /// than the two download pieces that are shared with its neighbours. A complete file that merely carries the sparse
    /// flag (from that older Drift, or from another client) is not one.
    fn looks_like_stub(len: u64, allocated: u64, piece_len: u64) -> bool {
        len > 0 && allocated <= 2 * (piece_len + (64 << 10)) && allocated < len / 2
    }

    fn read_exact_at(f: &File, mut buf: &mut [u8], mut at: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            let n = f.seek_read(buf, at)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            at += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn write_all_at(f: &File, mut buf: &[u8], mut at: u64) -> std::io::Result<()> {
        while !buf.is_empty() {
            let n = f.seek_write(buf, at)?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            at += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// A log of (file, offset, bytes) records plus an in-memory map of which ranges of which file it holds. Every record
    /// starts with a signature, a record with the length `CLEAR` forgets a file, and a tail that doesn't parse (a torn
    /// write, garbage) is cut off when the log is opened. A log that can't be opened is an error, never "empty".
    struct Store {
        path: PathBuf,
        file: Option<File>,
        end: u64,
        /// (file, start) -> (end, position in the log of the byte at `start`); ranges of one file never overlap.
        map: BTreeMap<(usize, u64), (u64, u64)>,
    }

    const MAGIC: u32 = 0x4b53_5244; // "DRSK"
    const HEADER: u64 = 20;
    const CLEAR: u32 = u32::MAX;

    impl Store {
        /// `lens` are the lengths of the torrent's files: a record for a file or a range that doesn't exist is rejected.
        fn open(path: PathBuf, lens: &[u64]) -> anyhow::Result<Store> {
            let mut s = Store { path, file: None, end: 0, map: BTreeMap::new() };
            let f = match OpenOptions::new().read(true).write(true).open(&s.path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(s),
                Err(e) => return Err(anyhow::Error::from(e).context(format!("error opening {:?}", s.path))),
            };
            let len = f.metadata()?.len();
            let (mut pos, mut hdr) = (0u64, [0u8; HEADER as usize]);
            while pos + HEADER <= len {
                read_exact_at(&f, &mut hdr, pos)?;
                if u32::from_le_bytes(hdr[0..4].try_into().unwrap()) != MAGIC {
                    break;
                }
                let id = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                let off = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
                let n = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
                if id >= lens.len() {
                    break;
                }
                if n == CLEAR {
                    s.map.retain(|(i, _), _| *i != id);
                    pos += HEADER;
                    continue;
                }
                let data = pos + HEADER;
                if n == 0 || off.saturating_add(u64::from(n)) > lens[id] || data + u64::from(n) > len {
                    break;
                }
                s.insert(id, off, off + u64::from(n), data);
                pos = data + u64::from(n);
            }
            if pos < len {
                f.set_len(pos)?;
            }
            s.end = pos;
            s.file = Some(f);
            Ok(s)
        }

        fn file(&mut self) -> anyhow::Result<&File> {
            if self.file.is_none() {
                if let Some(dir) = self.path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                const HIDDEN: u32 = 0x2;
                let f = OpenOptions::new().create(true).read(true).write(true).attributes(HIDDEN).open(&self.path).with_context(|| format!("error opening {:?}", self.path))?;
                self.end = f.metadata()?.len();
                self.file = Some(f);
            }
            Ok(self.file.as_ref().expect("just opened"))
        }

        /// Records [start, end) of `id` as living at log position `pos`, replacing whatever overlapped.
        fn insert(&mut self, id: usize, start: u64, end: u64, pos: u64) {
            let hit: Vec<(u64, u64, u64)> = self.map.range((id, 0)..=(id, u64::MAX)).filter(|(&(_, s), &(e, _))| s < end && e > start).map(|(&(_, s), &(e, p))| (s, e, p)).collect();
            for (s, e, p) in hit {
                self.map.remove(&(id, s));
                if s < start {
                    self.map.insert((id, s), (start, p));
                }
                if e > end {
                    self.map.insert((id, end), (e, p + (end - s)));
                }
            }
            self.map.insert((id, start), (end, pos));
        }

        fn has(&self, id: usize) -> bool {
            self.map.range((id, 0)..=(id, u64::MAX)).next().is_some()
        }

        fn write(&mut self, id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
            self.file()?;
            let at = self.end;
            let mut rec = Vec::with_capacity(HEADER as usize + buf.len());
            rec.extend_from_slice(&MAGIC.to_le_bytes());
            rec.extend_from_slice(&(id as u32).to_le_bytes());
            rec.extend_from_slice(&offset.to_le_bytes());
            rec.extend_from_slice(&(buf.len() as u32).to_le_bytes());
            rec.extend_from_slice(buf);
            write_all_at(self.file()?, &rec, at)?;
            self.end += rec.len() as u64;
            self.insert(id, offset, offset + buf.len() as u64, at + HEADER);
            Ok(())
        }

        /// Reads what is held. What is not held is an error, or with `lenient` zeros: librqbit gives up on a whole file
        /// after one failed read, and a part that was never stored should only fail the piece that needs it (its checksum
        /// won't match), as it would with a sparse file. Only the check that runs when a torrent starts is lenient.
        fn read(&self, id: usize, mut offset: u64, mut buf: &mut [u8], lenient: bool) -> anyhow::Result<()> {
            while !buf.is_empty() {
                let hit = self.map.range((id, 0)..=(id, offset)).next_back().filter(|(_, &(e, _))| e > offset);
                let n = match (hit, &self.file) {
                    (Some((&(_, s), &(e, p))), Some(f)) => {
                        let n = ((e - offset) as usize).min(buf.len());
                        read_exact_at(f, &mut buf[..n], p + (offset - s))?;
                        n
                    }
                    _ if lenient => {
                        let next = self.map.range((id, offset + 1)..=(id, u64::MAX)).next().map_or(u64::MAX, |(&(_, s), _)| s);
                        let n = ((next - offset).min(buf.len() as u64)) as usize;
                        buf[..n].fill(0);
                        n
                    }
                    _ => anyhow::bail!("that part of the file was not stored"),
                };
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Ok(())
        }

        /// Everything held for `id`, as (offset, bytes).
        fn parts(&self, id: usize) -> anyhow::Result<Vec<(u64, Vec<u8>)>> {
            let f = self.file.as_ref().context("nothing is stored")?;
            self.map
                .range((id, 0)..=(id, u64::MAX))
                .map(|(&(_, s), &(e, p))| {
                    let mut data = vec![0u8; (e - s) as usize];
                    read_exact_at(f, &mut data, p)?;
                    Ok((s, data))
                })
                .collect()
        }

        /// Forgets a file (and says so in the log, so it stays forgotten). When nothing is left the log is emptied.
        fn clear(&mut self, id: usize) -> anyhow::Result<()> {
            self.map.retain(|(i, _), _| *i != id);
            if self.map.is_empty() {
                if let Some(f) = &self.file {
                    f.set_len(0)?;
                }
                self.end = 0;
                return Ok(());
            }
            let mut rec = Vec::with_capacity(HEADER as usize);
            rec.extend_from_slice(&MAGIC.to_le_bytes());
            rec.extend_from_slice(&(id as u32).to_le_bytes());
            rec.extend_from_slice(&0u64.to_le_bytes());
            rec.extend_from_slice(&CLEAR.to_le_bytes());
            let at = self.end;
            write_all_at(self.file()?, &rec, at)?;
            self.end += HEADER;
            Ok(())
        }
    }

    struct Slot {
        rel: PathBuf,
        padding: bool,
        /// Where the file starts in the torrent, and how long it is.
        start: u64,
        len: u64,
        /// Opened on first read and kept: a read-only handle does not stop the file from being run.
        reader: RwLock<Option<File>>,
        /// Only while data is being written.
        writer: RwLock<Option<File>>,
        /// Milliseconds after `Files::epoch` of the last write.
        last_write: AtomicU64,
    }

    struct Files {
        hash: Id20,
        link: SessionLink,
        folder: OnceLock<PathBuf>,
        epoch: Instant,
        slots: Vec<Slot>,
        piece_len: u64,
        total: u64,
        /// Opened when first needed; shared with the other storages of this torrent.
        store: Arc<Mutex<Option<Store>>>,
        /// The empty files librqbit's own check created for files that were not picked have been removed.
        tidied: AtomicBool,
        /// `init` had librqbit's storage create every file, so none was there before and an empty one is nobody's.
        made_all: AtomicBool,
        /// Which files are picked: `None` until asked of the torrent; inside, `None` means all of them. After the first
        /// time it is kept up to date by `set_picks`, so reading and writing never go back to the torrent for it (its
        /// own lock may be held by whoever is reading).
        picked: Mutex<Option<Option<HashSet<usize>>>>,
    }

    impl Files {
        fn slot(&self, id: usize) -> anyhow::Result<&Slot> {
            self.slots.get(id).context("no such file")
        }

        fn folder(&self) -> anyhow::Result<&Path> {
            if self.folder.get().is_none() {
                let session = self.link.get()?;
                let handle = session.get(TorrentIdOrHash::Hash(self.hash)).context("the torrent is not in the session")?;
                // Not even looked at: everything here gets its paths from this.
                anyhow::ensure!(!super::is_astray(&handle), super::ASTRAY);
                let _ = self.folder.set(handle.output_folder().to_path_buf());
            }
            Ok(self.folder.get().context("no folder")?)
        }

        fn path(&self, id: usize) -> anyhow::Result<PathBuf> {
            Ok(self.folder()?.join(&self.slot(id)?.rel))
        }

        /// Whether the file is not picked (so it is kept out of the folder). `false` while that is not known yet.
        fn unpicked(&self, id: usize) -> bool {
            let mut g = self.picked.lock().unwrap();
            if g.is_none() {
                let Ok(session) = self.link.get() else { return false };
                let Some(h) = session.get(TorrentIdOrHash::Hash(self.hash)) else { return false };
                *g = Some(h.only_files().map(|v| v.into_iter().collect()));
            }
            g.as_ref().and_then(|p| p.as_ref()).is_some_and(|p| !p.contains(&id))
        }

        /// The user changed the picks. Under the store's lock, so a store write in flight is finished first and the
        /// stored bytes of files that are picked now go into their real files before anything else touches them.
        fn set_picks(&self, picked: &HashSet<usize>) {
            let paths: Vec<(usize, PathBuf)> = (0..self.slots.len()).filter(|id| picked.contains(id)).filter_map(|id| self.path(id).ok().map(|p| (id, p))).collect();
            let r = self.with_store(|s| {
                *self.picked.lock().unwrap() = Some(Some(picked.clone()));
                for (id, path) in &paths {
                    if s.has(*id) {
                        self.materialize_into(s, *id, path)?;
                    }
                }
                Ok(())
            });
            if let Err(e) = r {
                eprintln!("couldn't move the stored bytes into the picked files: {e:#}");
                *self.picked.lock().unwrap() = Some(Some(picked.clone()));
            }
        }

        /// Whether a write of `len` bytes at `offset` of the file lies in a download piece that the file shares with
        /// another file: only those bytes are worth keeping for a file that was not picked.
        fn in_shared_piece(&self, id: usize, offset: u64, len: usize) -> bool {
            let Ok(slot) = self.slot(id) else { return false };
            if self.piece_len == 0 {
                return false;
            }
            let (first, last) = (slot.start + offset, slot.start + offset + len as u64 - 1);
            let piece_start = first / self.piece_len * self.piece_len;
            let piece_end = ((last / self.piece_len + 1) * self.piece_len).min(self.total);
            piece_start < slot.start || piece_end > slot.start + slot.len
        }

        /// librqbit's own check of the folder (run when a torrent is added) creates an empty file for every file of the
        /// torrent. Those for files that were not picked are removed, once, with the folders made for them: such a file
        /// only comes to exist when it is picked. A sparse stub that an older Drift left is converted.
        fn tidy(&self) {
            if self.tidied.load(Ordering::Acquire) {
                return;
            }
            let Ok(folder) = self.folder() else { return };
            self.unpicked(0);
            let picked = match self.picked.lock().unwrap().clone() {
                None => return,
                Some(p) => p,
            };
            self.tidied.store(true, Ordering::Release);
            let Some(picked) = picked else { return };
            for (id, slot) in self.slots.iter().enumerate().filter(|(id, s)| !s.padding && !picked.contains(id)) {
                let path = folder.join(&slot.rel);
                let Ok(meta) = std::fs::metadata(&path) else { continue };
                if meta.file_attributes() & 0x200 != 0 && looks_like_stub(meta.len(), crate::fsmove::sparse::allocated_bytes(&path), self.piece_len) {
                    let _ = self.migrate_stub(id, &path);
                } else if meta.len() == 0 && self.made_all.load(Ordering::Acquire) && std::fs::remove_file(&path).is_ok() {
                    let mut dir = path.parent();
                    while let Some(d) = dir.filter(|d| *d != folder && d.starts_with(folder)) {
                        if std::fs::remove_dir(d).is_err() {
                            break;
                        }
                        dir = d.parent();
                    }
                }
            }
        }

        /// Moves what a sparse stub really holds into the store and deletes the stub. On any failure the store forgets
        /// it again and the stub stays, so the one place that has the file is the one that is used.
        fn migrate_stub(&self, id: usize, path: &Path) -> anyhow::Result<()> {
            let f = File::open(path)?;
            let len = f.metadata()?.len();
            let mut buf = vec![0u8; 64 << 10];
            let r = self.with_store(|s| {
                let copied: anyhow::Result<()> = (|| {
                    let mut pos = 0u64;
                    while pos < len {
                        let n = ((len - pos) as usize).min(buf.len());
                        read_exact_at(&f, &mut buf[..n], pos)?;
                        // Only from the first to the last byte that isn't zero: the rest reads back as zeros anyway.
                        if let Some(first) = buf[..n].iter().position(|&b| b != 0) {
                            let last = buf[..n].iter().rposition(|&b| b != 0).expect("there is a first");
                            s.write(id, pos + first as u64, &buf[first..=last])?;
                        }
                        pos += n as u64;
                    }
                    Ok(())
                })();
                if copied.is_err() {
                    let _ = s.clear(id);
                }
                copied
            });
            drop(f);
            r?;
            if std::fs::remove_file(path).is_err() {
                self.with_store(|s| s.clear(id))?;
            }
            Ok(())
        }

        /// The store, opened if it isn't yet. Never called with a slot lock held.
        fn with_store<R>(&self, f: impl FnOnce(&mut Store) -> anyhow::Result<R>) -> anyhow::Result<R> {
            let folder = self.folder()?.to_path_buf();
            let mut g = self.store.lock().unwrap();
            if g.is_none() {
                let lens: Vec<u64> = self.slots.iter().map(|s| s.len).collect();
                *g = Some(Store::open(skipped_store(&folder, &self.hash), &lens)?);
            }
            f(g.as_mut().expect("opened above"))
        }

        fn store_has(&self, id: usize) -> bool {
            self.with_store(|s| Ok(s.has(id))).unwrap_or(false)
        }

        /// A file that was not picked: its bytes go to the store. `false` if it is picked after all.
        fn store_write(&self, id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<bool> {
            self.with_store(|s| {
                // Looked at with the store held, so a pick that happens right now can't lose these bytes: picking moves
                // the stored bytes under the same lock.
                if !self.unpicked(id) {
                    return Ok(false);
                }
                s.write(id, offset, buf)?;
                Ok(true)
            })
        }

        /// A file that has been picked: what the store holds for it goes into the real file, which is made its full
        /// length (as a picked file always is), and the store forgets it.
        fn materialize_into(&self, s: &mut Store, id: usize, path: &Path) -> anyhow::Result<()> {
            let parts = s.parts(id)?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let f = OpenOptions::new().create(true).write(true).truncate(false).open(path).with_context(|| format!("error opening {path:?} for writing"))?;
            for (offset, data) in &parts {
                write_all_at(&f, data, *offset)?;
            }
            let len = self.slot(id)?.len;
            if f.metadata()?.len() < len {
                f.set_len(len)?;
            }
            drop(f);
            s.clear(id)
        }

        fn materialize(&self, id: usize) -> anyhow::Result<()> {
            let path = self.path(id)?;
            self.with_store(|s| if s.has(id) { self.materialize_into(s, id, &path) } else { Ok(()) })
        }

        fn read(&self, id: usize, mut offset: u64, mut buf: &mut [u8], lenient: bool) -> anyhow::Result<()> {
            let slot = self.slot(id)?;
            if slot.padding {
                buf.fill(0);
                return Ok(());
            }
            if buf.is_empty() {
                return Ok(());
            }
            self.tidy();
            // Held for a file that was not picked: answered from the store, all under its lock, so a pick can't slip in
            // between the look and the read.
            let served = self.with_store(|s| {
                if s.has(id) && self.unpicked(id) {
                    s.read(id, offset, &mut *buf, lenient)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            })?;
            if served {
                return Ok(());
            }
            if self.store_has(id) {
                self.materialize(id)?;
            }
            loop {
                if let Some(f) = slot.reader.read().unwrap().as_ref() {
                    while !buf.is_empty() {
                        let n = f.seek_read(buf, offset)?;
                        if n == 0 {
                            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof").into());
                        }
                        offset += n as u64;
                        buf = &mut buf[n..];
                    }
                    return Ok(());
                }
                let path = self.path(id)?;
                let mut g = slot.reader.write().unwrap();
                if g.is_none() {
                    match OpenOptions::new().read(true).open(&path) {
                        Ok(f) => *g = Some(f),
                        // Not picked, so never created: nothing of it is held, which reads as zeros while the torrent
                        // is being checked (see Store::read).
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound && lenient && {
                            drop(g);
                            self.unpicked(id)
                        } =>
                        {
                            buf.fill(0);
                            return Ok(());
                        }
                        Err(e) => return Err(anyhow::Error::from(e).context(format!("error opening {path:?}"))),
                    }
                }
            }
        }

        fn write(&self, id: usize, mut offset: u64, mut buf: &[u8]) -> anyhow::Result<()> {
            let slot = self.slot(id)?;
            if slot.padding || buf.is_empty() {
                return Ok(());
            }
            self.tidy();
            loop {
                // The read lock is held for the whole write, so the idle closer (which needs the write lock) can't close it under us.
                if let Some(f) = slot.writer.read().unwrap().as_ref() {
                    slot.last_write.store(self.now(), Ordering::Relaxed);
                    while !buf.is_empty() {
                        let n = f.seek_write(buf, offset)?;
                        anyhow::ensure!(n > 0, "the disk accepted no data");
                        offset += n as u64;
                        buf = &buf[n..];
                    }
                    return Ok(());
                }
                // Looked up before the lock is taken: the torrent's own lock must never be waited for while holding ours.
                let path = self.path(id)?;
                // A file that was not picked is not created for the part it shares with its neighbours; and while the
                // store holds something for it, the store is the one place that has the file.
                if (!path.exists() || self.store_has(id)) && self.in_shared_piece(id, offset, buf.len()) && self.store_write(id, offset, buf)? {
                    return Ok(());
                }
                if self.store_has(id) {
                    self.materialize(id)?;
                }
                let mut g = slot.writer.write().unwrap();
                if g.is_none() {
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    let f = OpenOptions::new().create(true).write(true).truncate(false).open(&path).with_context(|| format!("error opening {path:?} for writing"))?;
                    slot.last_write.store(self.now(), Ordering::Relaxed);
                    *g = Some(f);
                }
            }
        }

        /// Milliseconds since the storage was made, plus one so that 0 can mean "nothing open".
        fn now(&self) -> u64 {
            self.epoch.elapsed().as_millis() as u64 + 1
        }

        fn close_idle_writers(&self) {
            let idle = WRITER_IDLE.as_millis() as u64;
            for s in &self.slots {
                let last = s.last_write.load(Ordering::Relaxed);
                if last == 0 || self.now().saturating_sub(last) < idle {
                    continue;
                }
                if let Ok(mut g) = s.writer.try_write() {
                    // Looked at again now that nobody can be writing.
                    if self.now().saturating_sub(s.last_write.load(Ordering::Relaxed)) >= idle {
                        *g = None;
                        s.last_write.store(0, Ordering::Relaxed);
                    }
                }
            }
        }

        fn close_all(&self) {
            for s in &self.slots {
                s.last_write.store(0, Ordering::Relaxed);
                *s.writer.write().unwrap() = None;
                *s.reader.write().unwrap() = None;
            }
        }
    }

    pub struct SparseStorage {
        files: Arc<Files>,
        fs: Arc<dyn TorrentStorage>,
        /// Cleared by `take()`: the old storage of a paused torrent must not write again (it could bring back a file that
        /// was deleted or moved in the meantime).
        alive: Arc<AtomicBool>,
        /// Reads of parts that were never stored give zeros instead of an error. Only for the storage that checks the
        /// torrent when it starts; a running torrent (uploading, streaming) must never answer with made-up bytes.
        lenient: bool,
    }

    impl SparseStorage {
        fn live(&self) -> anyhow::Result<&Files> {
            anyhow::ensure!(self.alive.load(Ordering::Acquire), "the torrent was stopped");
            Ok(&self.files)
        }
    }

    impl TorrentStorage for SparseStorage {
        fn init(&mut self, shared: &ManagedTorrentShared, metadata: &TorrentMetadata) -> anyhow::Result<()> {
            // The first time a torrent is added, librqbit's own storage decides whether files already in the folder are in
            // the way (they are refused unless the add allows overwriting); its handles are closed again at once. Not
            // repeated when the same torrent is started again after an error, which would be refused for its own files.
            let first = self.files.link.0.checked.lock().unwrap().insert(shared.info_hash);
            // Not while the session is restoring the torrents it saved: those are added with overwriting allowed, so
            // nothing could be refused, and the check would open (and create) every file of every torrent before the
            // window can show.
            if first && !self.files.link.restoring() {
                let mut probe = FilesystemStorageFactory::default().create(shared, metadata)?;
                if let Err(e) = probe.init(shared, metadata) {
                    self.files.link.0.checked.lock().unwrap().remove(&shared.info_hash);
                    return Err(e);
                }
                self.files.made_all.store(true, Ordering::Release);
            }
            Ok(())
        }

        fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
            self.live()?.read(file_id, offset, buf, self.lenient)
        }

        fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
            self.live()?.write(file_id, offset, buf)
        }

        fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
            if let Ok(s) = self.files.slot(file_id) {
                *s.writer.write().unwrap() = None;
                *s.reader.write().unwrap() = None;
            }
            self.fs.remove_file(file_id, filename)
        }

        fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
            self.fs.remove_directory_if_empty(path)
        }

        fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
            let files = self.live()?;
            let path = files.path(file_id)?;
            if files.slot(file_id)?.padding {
                return Ok(());
            }
            files.materialize(file_id)?;
            // A file that is not there stays not there. This runs after the check that starts every torrent, and a torrent
            // whose files were deleted while Drift was closed must show as "Files missing" without its folders coming back
            // and its full size being reserved on the disk. Writing creates the file when data really arrives; a torrent
            // that was just added has its files already (the clash check in `init` made them).
            if !path.exists() {
                return Ok(());
            }
            // Only ever made longer: what is beyond the torrent's length was put there by somebody else.
            if std::fs::metadata(&path)?.len() >= length {
                return Ok(());
            }
            // A handle for this alone, gone again at once.
            let f = OpenOptions::new().write(true).truncate(false).open(&path).with_context(|| format!("error opening {path:?} for writing"))?;
            Ok(f.set_len(length)?)
        }

        /// Pausing: nothing stays open. The files open again by themselves if the torrent is started again.
        fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
            self.alive.store(false, Ordering::Release);
            self.files.close_all();
            Ok(Box::new(SparseStorage { files: self.files.clone(), fs: self.fs.clone(), alive: Arc::new(AtomicBool::new(true)), lenient: false }))
        }
    }

    #[cfg(test)]
    mod store_tests {
        use super::*;

        fn bytes(from: u64, to: u64) -> Vec<u8> {
            (from..to).map(|k| (k * 7 + 3) as u8).collect()
        }

        fn tmp(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("drift-store-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d.join(".store")
        }

        const LENS: [u64; 8] = [1000; 8];

        #[test]
        fn what_is_written_reads_back_also_after_reopening_and_overwrites_win() {
            let path = tmp("rt");
            let mut st = Store::open(path.clone(), &LENS).unwrap();
            // File 3: two neighbouring chunks, then a rewrite over part of both. File 5: one piece.
            st.write(3, 100, &bytes(100, 160)).unwrap();
            st.write(3, 160, &bytes(160, 200)).unwrap();
            st.write(3, 140, &[9u8; 40]).unwrap();
            st.write(5, 0, &bytes(0, 30)).unwrap();
            let mut expect3 = bytes(100, 200);
            expect3[40..80].fill(9);
            let check = |st: &Store| {
                let mut b = vec![0u8; 100];
                st.read(3, 100, &mut b, false).unwrap();
                assert_eq!(b, expect3);
                let mut b = vec![0u8; 10];
                st.read(3, 150, &mut b, false).unwrap();
                assert_eq!(b, expect3[50..60]);
                let mut b = vec![0u8; 30];
                st.read(5, 0, &mut b, false).unwrap();
                assert_eq!(b, bytes(0, 30));
                assert!(st.read(3, 99, &mut [0u8; 2], false).is_err(), "a byte that was never stored is an error");
                assert!(st.read(4, 0, &mut [0u8; 1], false).is_err());
                let mut z = vec![1u8; 4];
                st.read(3, 98, &mut z, true).unwrap();
                assert_eq!(z, [0, 0, expect3[0], expect3[1]], "lenient: zeros before, data after");
                let mut z = vec![1u8; 3];
                st.read(4, 0, &mut z, true).unwrap();
                assert_eq!(z, [0, 0, 0]);
            };
            check(&st);
            drop(st);
            check(&Store::open(path.clone(), &LENS).unwrap());

            // Forgetting a file stays forgotten after a reopen; the other file is untouched.
            let mut st = Store::open(path.clone(), &LENS).unwrap();
            assert_eq!(st.parts(3).unwrap().iter().map(|(_, d)| d.len()).sum::<usize>(), 100);
            st.clear(3).unwrap();
            drop(st);
            let st = Store::open(path.clone(), &LENS).unwrap();
            assert!(!st.has(3) && st.has(5));

            // Forgetting the last file empties the log, and it can be written to again.
            let mut st = Store::open(path.clone(), &LENS).unwrap();
            st.clear(5).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
            st.write(7, 0, &bytes(0, 10)).unwrap();
            drop(st);
            let st = Store::open(path, &LENS).unwrap();
            let mut b = vec![0u8; 10];
            st.read(7, 0, &mut b, false).unwrap();
            assert_eq!(b, bytes(0, 10));
        }

        #[test]
        fn overlapping_writes_split_the_old_ranges_correctly() {
            let path = tmp("split");
            let mut st = Store::open(path, &LENS).unwrap();
            st.write(1, 0, &bytes(0, 100)).unwrap();
            st.write(1, 40, &[1u8; 20]).unwrap(); // inside: leaves a left and a right part
            st.write(1, 90, &[2u8; 20]).unwrap(); // across the end
            st.write(1, 0, &[3u8; 10]).unwrap(); // across the start
            let mut expect = bytes(0, 110);
            expect[..10].fill(3);
            expect[40..60].fill(1);
            expect[90..110].fill(2);
            let mut b = vec![0u8; 110];
            st.read(1, 0, &mut b, false).unwrap();
            assert_eq!(b, expect);
        }

        #[test]
        fn a_log_with_garbage_zeros_or_foreign_records_never_leaks_data_into_the_map() {
            let path = tmp("garbage");
            let mut st = Store::open(path.clone(), &LENS).unwrap();
            st.write(2, 10, &bytes(10, 50)).unwrap();
            st.write(6, 0, &bytes(0, 20)).unwrap();
            let good = st.end;
            drop(st);
            // A zero-filled tail (a power cut), then random bytes: both are cut off, the good records stay.
            for junk in [vec![0u8; 100], (0..300u32).map(|k| (k * 31 + 7) as u8).collect::<Vec<u8>>()] {
                use std::io::Write;
                std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&junk).unwrap();
                let st = Store::open(path.clone(), &LENS).unwrap();
                assert!(st.has(2) && st.has(6) && !st.has(0) && !st.has(1));
                assert_eq!(st.end, good);
                assert_eq!(std::fs::metadata(&path).unwrap().len(), good, "the junk is cut off");
            }
            // The same log opened for a torrent with fewer files: records for files that don't exist are refused.
            let st = Store::open(path.clone(), &[1000, 1000, 1000]).unwrap();
            assert!(st.has(2) && !st.has(6));
        }

        #[test]
        fn a_log_that_cannot_be_opened_is_an_error_not_an_empty_log() {
            let path = tmp("locked");
            let mut st = Store::open(path.clone(), &LENS).unwrap();
            st.write(1, 0, &bytes(0, 10)).unwrap();
            drop(st);
            // Held with no sharing at all, like a scanner that insists on exclusive access.
            let held = OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
            assert!(Store::open(path.clone(), &LENS).is_err());
            drop(held);
            assert!(Store::open(path, &LENS).unwrap().has(1));
        }

        #[test]
        fn only_a_nearly_empty_sparse_file_counts_as_an_old_stub() {
            let piece = 256 << 10;
            assert!(looks_like_stub(641 << 20, 512 << 10, piece), "a 641 MB file holding one piece");
            assert!(!looks_like_stub(10 << 20, 10 << 20, piece), "a complete file that is merely flagged sparse");
            assert!(!looks_like_stub(50 << 20, 40 << 20, piece), "a mostly complete one");
            assert!(!looks_like_stub(0, 0, piece));
        }
    }
}

/// The fingerprint Drift announces with, `-DR0130-` for 0.1.30, and the name that goes in User-Agent headers.
fn identity() -> (librqbit::dht::Id20, String) {
    let v: Vec<u8> = env!("CARGO_PKG_VERSION").split('.').map(|p| p.parse().unwrap_or(0)).collect();
    let (major, minor, patch) = (v.first().copied().unwrap_or(0), v.get(1).copied().unwrap_or(0), v.get(2).copied().unwrap_or(0));
    (librqbit::generate_azereus_style(*b"DR", (major % 10, minor % 10, patch / 10 % 10, patch % 10)), format!("Drift {}", env!("CARGO_PKG_VERSION")))
}

/// `socks5h`: the proxy looks up names too, so this PC's DNS never sees them. (Parsing writes the scheme in lower case.)
fn proxy_with_names(url: &str) -> String {
    reqwest::Url::parse(url).map_or_else(|_| url.to_string(), |u| u.to_string()).replacen("socks5://", "socks5h://", 1)
}

/// The largest .torrent file that is downloaded. One for several TB is around 10 MB.
const LARGEST_TORRENT_FILE: usize = 32 << 20;

/// Downloads a .torrent file, through the proxy if there is one. (librqbit's own download has no size limit.) No error has the
/// address in it: it can hold the key of a search source.
async fn fetch_torrent(url: &str, proxy: Option<&str>) -> Result<Vec<u8>> {
    let failed = |e: reqwest::Error| backend(format!("couldn't download the torrent file: {:#}", anyhow::Error::from(e.without_url())));
    // The address isn't passed on to where it redirects either.
    let mut client = reqwest::Client::builder().user_agent(identity().1).referer(false);
    if let Some(p) = proxy {
        client = client.proxy(reqwest::Proxy::all(proxy_with_names(p)).map_err(failed)?);
    }
    let mut resp = client.build().map_err(failed)?.get(url).send().await.map_err(failed)?;
    if !resp.status().is_success() {
        return Err(backend(format!("couldn't download the torrent file: the site answered {}", resp.status())));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(failed)? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > LARGEST_TORRENT_FILE {
            return Err(backend("the file at that address is too large for a torrent file"));
        }
    }
    Ok(bytes)
}

fn session_options(cfg: &RqbitConfig, held: tokio::sync::watch::Receiver<bool>, held_back: HeldBack) -> SessionOptions {
    let mut opts = SessionOptions::default();
    (opts.peer_id, opts.client_name_and_version) = (Some(identity().0), Some(identity().1));
    let proxied = cfg.proxy.is_some();
    // Only outgoing TCP can go through the proxy: DHT, UDP trackers, local discovery and listening would expose the
    // real address around it.
    if !cfg.dht || proxied {
        opts.dht = None;
    }
    if let Some(dht) = &mut opts.dht {
        // Any free port. By default librqbit insists on the one of the last run, and doesn't start if that is gone.
        dht.port = Some(0);
    }
    opts.disable_udp_trackers = proxied;
    opts.disable_local_service_discovery = proxied;
    if !proxied {
        let mut listen = ListenerOptions::default();
        if let Some(addr) = cfg.listen {
            listen.listen_addr = addr;
        }
        listen.enable_upnp_port_forwarding = cfg.upnp;
        opts.listen = Some(listen);
    }
    if let Some(url) = &cfg.proxy {
        opts.connect = Some(ConnectionOptions { proxy_url: Some(proxy_with_names(url)), ..Default::default() });
    }
    if let Some(file) = &cfg.blocklist_file {
        opts.blocklist_url = Some(file_url(file));
    }
    if let Some(dir) = &cfg.persistence_dir {
        opts.persistence = Some(SessionPersistenceConfig::Json { folder: Some(dir.clone()) });
        opts.fastresume = true;
    }
    opts.on_restore = Some(Arc::new(move |hash, torrent, opts| {
        // Looked at for each torrent: the hold can end while the session is being built.
        let held = *held.borrow();
        if held && !opts.paused {
            held_back.lock().unwrap().push(TorrentId(hash.as_string()));
        }
        let name = || match torrent {
            AddTorrent::TorrentFileBytes(b) => torrent_name(b),
            AddTorrent::Url(_) => None,
        };
        // An astray one is shown as failed (see `stats_from`); its storage refuses to touch the files.
        opts.paused |= held || opts.output_folder.as_deref().is_some_and(|f| led_astray(Path::new(f), name));
        if held && matches!(torrent, AddTorrent::Url(_)) {
            // Its .torrent file is gone, so librqbit would ask the network for it, paused or not.
            eprintln!("a saved torrent without its .torrent file is left out until the next start without the VPN guard's hold");
            return false;
        }
        true
    }));
    opts
}

/// Adds a torrent. Saving the torrent list is a file swap that Windows sometimes refuses for a moment (a virus scanner
/// looking at the new file, say). Trying again almost always works, and the user never sees the hiccup.
async fn add_insisting(session: &Arc<Session>, tries: u32, make: impl Fn() -> (AddTorrent<'static>, AddTorrentOptions)) -> Result<Arc<ManagedTorrent>> {
    let mut last = String::new();
    for attempt in 0..tries {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let (source, opts) = make();
        match session.add_torrent(source, Some(opts)).await {
            Ok(AddTorrentResponse::Added(_, h) | AddTorrentResponse::AlreadyManaged(_, h)) => return Ok(h),
            Ok(AddTorrentResponse::ListOnly(_)) => return Err(EngineError::Backend("unexpected list-only response".into())),
            Err(e) => {
                last = format!("{e:#}");
                if !last.to_lowercase().contains("persistence") {
                    break;
                }
            }
        }
    }
    Err(EngineError::Backend(last))
}

fn parse_hash(hash: &str) -> Result<librqbit::dht::Id20> {
    librqbit::dht::Id20::from_str(hash).map_err(|_| EngineError::NotFound)
}

/// Whether the files of a torrent are in `folder` already (see `existing::belongs`). An error if something else is.
fn finds_its_files(torrent: &[u8], folder: &Path) -> Result<bool> {
    let info = librqbit::torrent_from_bytes(torrent).map_err(backend)?.info.data.validate().map_err(backend)?;
    let files: Vec<Wanted> = info.iter_file_details().map(|f| Wanted { path: f.filename.to_pathbuf(), len: f.len, padding: f.attrs().padding }).collect();
    // Refused later on; here nothing outside the folder is even read.
    if !files.iter().all(|f| plain_relative(&f.path)) {
        return Ok(false);
    }
    let right = |piece: u32, data: &[u8]| info.info().compare_hash(piece, librqbit::sha1(data)) == Some(true);
    existing::belongs(folder, &files, info.lengths().default_piece_length().into(), right).map_err(|e| {
        EngineError::Backend(match e {
            Refused::Taken(f) => format!("{TAKEN}: {}", folder.join(f).display()),
            Refused::Io(f, e) => format!("couldn't read {}: {e}", folder.join(f).display()),
        })
    })
}

/// For the time a torrent with files of its own is being added: no clash with them is looked for. Taken back if the add fails
/// or is given up, so the next one is looked at again.
#[cfg(windows)]
struct Known<'a>(&'a RqbitEngine, Link, librqbit::dht::Id20);

#[cfg(windows)]
impl Drop for Known<'_> {
    fn drop(&mut self) {
        if self.0.session().get(TorrentIdOrHash::Hash(self.2)).is_none() {
            self.1.not_known(&self.2);
        }
    }
}

/// The name in a .torrent file.
fn torrent_name(torrent: &[u8]) -> Option<String> {
    Some(librqbit::torrent_from_bytes(torrent).ok()?.info.data.validate().ok()?.name()?.into_owned())
}

/// Checks a torrent again once its files can be read: while one was locked, its pieces counted as missing.
// ponytail: only in memory, so after a restart or a network change before that it takes a recheck by hand. Put it in the note
// of the move if that matters.
fn recheck_when_readable(session: &Arc<Session>, h: &Arc<ManagedTorrent>, mv: &Move, held: tokio::sync::watch::Receiver<bool>) {
    let (session, h, folder, files) = (Arc::downgrade(session), Arc::downgrade(h), mv.folder().to_path_buf(), Arc::new(mv.files.clone()));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let (folder, files) = (folder.clone(), files.clone());
            let readable = tokio::task::spawn_blocking(move || fsmove::check_readable(&folder, &files).is_ok()).await;
            let (Some(session), Some(h)) = (session.upgrade(), h.upgrade()) else { return };
            // Removed, moved again, or in a session that is being replaced.
            if session.cancellation_token().is_cancelled() || session.get(TorrentIdOrHash::Hash(h.info_hash())).is_none_or(|now| !Arc::ptr_eq(&now, &h)) {
                return;
            }
            // Kept until the check has started: a hold that comes now stops the torrent after it. Refused while the first check
            // is still running.
            let hold = held.borrow();
            if matches!(readable, Ok(true)) && !*hold && (h.stats().finished || session.recheck(&h).is_ok()) {
                return;
            }
        }
    });
}

/// Adds the torrent of a move back where its files are; what is there is checked.
#[cfg_attr(not(windows), allow(unused_variables))]
async fn add_back(session: &Arc<Session>, link: &Link, mv: &Move, tries: u32, held: &tokio::sync::watch::Sender<bool>) -> Result<()> {
    let (s, folder) = (&mv.torrent, mv.folder());
    let bytes = base64::prelude::BASE64_STANDARD.decode(&s.torrent).map_err(backend)?;
    // One that is held where it was isn't looked at, nor are its files used.
    let mut locked = false;
    if !led_astray(folder, || torrent_name(&bytes)) {
        // An empty one is nobody's data: an add that failed after making its files leaves such a file, and would never be
        // tried again because of it.
        let empty = |f: &PathBuf| std::fs::metadata(folder.join(f)).is_ok_and(|m| m.is_file() && m.len() == 0);
        // A rollback can return to a folder with a skipped file that we deliberately left in place.
        let mut skipped = HashSet::new();
        if let (false, Some(ids)) = (mv.moved, &s.only_files) {
            let picked: HashSet<_> = ids.iter().copied().collect();
            let meta = librqbit::torrent_from_bytes(&bytes).map_err(backend)?;
            let info = meta.info.data.validate().map_err(backend)?;
            skipped.extend(info.iter_file_details().enumerate().filter(|(i, _)| !picked.contains(i)).map(|(_, f)| f.filename.to_pathbuf()));
        }
        let absent: Vec<PathBuf> = mv.absent.iter().filter(|f| !skipped.contains(*f) && !empty(f)).cloned().collect();
        fsmove::check_free(folder, &absent).map_err(backend)?;
        locked = fsmove::check_readable(folder, &mv.files).is_err();
    }
    #[cfg(windows)]
    link.known(&parse_hash(&s.hash)?);
    let make = || {
        let opts = AddTorrentOptions {
            paused: s.paused || *held.borrow(),
            overwrite: true,
            only_files: s.only_files.clone(),
            output_folder: Some(folder.to_string_lossy().into_owned()),
            ratelimits: s.limits,
            ..Default::default()
        };
        (AddTorrent::from_bytes(bytes.clone()), opts)
    };
    let h = add_insisting(session, tries, make).await?;
    if h.output_folder() != folder {
        return Err(EngineError::Backend("the torrent was added again elsewhere meanwhile".into()));
    }
    if locked {
        recheck_when_readable(session, &h, mv, held.subscribe());
    }
    Ok(())
}

/// Second half of finishing moves (the first is `Move::unfinished`): each torrent is in the session, at the folder its
/// files are in. If something is still left to do, says how long to wait before that.
#[cfg_attr(not(windows), allow(unused_variables))]
async fn finish_moves(session: &Arc<Session>, link: &Link, (moves, locked): (Vec<Found>, bool), tries: u32, held: &tokio::sync::watch::Sender<bool>) -> Option<Duration> {
    let now = Some(Duration::ZERO);
    let mut left = if locked { now } else { None };
    for (file, mv, settled) in moves {
        // The torrent was removed since the note was read, or is back already.
        if !file.exists() {
            continue;
        }
        if mv.only_spares {
            left = sooner(left, mv.torrent_is_back(&file, settled.unwrap_or(Settled::SpareLeft)));
            continue;
        }
        let Ok(hash) = parse_hash(&mv.torrent.hash) else { continue };
        let key = TorrentIdOrHash::Hash(hash);
        if let Some(h) = session.get(key) {
            if let (Ok(s), true) = (&settled, h.output_folder() == mv.folder()) {
                left = sooner(left, mv.torrent_is_back(&file, *s));
                continue;
            }
            // Its saved entry is from before the move. Not left running either while its files are in two places: it
            // would download again what is only on the other side.
            if let Err(e) = session.delete(key, false).await {
                eprintln!("couldn't take {} out to finish its move: {e:#}", mv.torrent.hash);
            }
        }
        #[cfg(windows)]
        link.forget(&hash);
        let Ok(settled) = settled else {
            left = now;
            continue;
        };
        match add_back(session, link, &mv, tries, held).await {
            Ok(()) => left = sooner(left, mv.torrent_is_back(&file, settled)),
            Err(e) => {
                eprintln!("couldn't add {} back after its move: {e}", mv.torrent.hash);
                left = now;
            }
        }
    }
    left
}

fn sooner(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    a.into_iter().chain(b).min()
}

const ADD_TRIES: u32 = 4;

/// With how long to wait before finishing the moves that are left, if any (see `RqbitEngine::unfinished`).
/// Without `may_finish` a move is under way right now: its torrent is in no session, and it adds that to the new one itself.
async fn build_session(cfg: &RqbitConfig, may_finish: bool, held: &tokio::sync::watch::Sender<bool>, held_back: HeldBack) -> Result<(Arc<Session>, Link, Option<Duration>)> {
    // Before the session looks at any file.
    let moves = match &cfg.persistence_dir {
        Some(dir) if may_finish => {
            let dir = dir.clone();
            // Quick: the app has no window until this is done. If it panicked nothing was finished, so something is left.
            tokio::task::spawn_blocking(move || Move::unfinished(&dir, true)).await.unwrap_or_else(|_| (Vec::new(), true))
        }
        Some(_) => (Vec::new(), true),
        None => Default::default(),
    };
    #[allow(unused_mut)]
    let mut opts = session_options(cfg, held.subscribe(), held_back);
    #[cfg(windows)]
    let link = sparse_storage::SessionLink::default();
    #[cfg(not(windows))]
    let link: Link = ();
    #[cfg(windows)]
    {
        opts.default_storage_factory = Some(Box::new(sparse_storage::SparseFactory(link.clone())));
        link.begin_restore();
    }
    let session = match Session::new_with_opts(cfg.output_dir.clone(), opts).await {
        Ok(s) => s,
        Err(e) => {
            #[cfg(windows)]
            link.fail();
            return Err(backend(e));
        }
    };
    #[cfg(windows)]
    {
        link.set(&session);
    }
    let unfinished = finish_moves(&session, &link, moves, ADD_TRIES, held).await;
    Ok((session, link, unfinished))
}

impl RqbitEngine {
    pub async fn new(cfg: RqbitConfig) -> Result<Self> {
        // Taken before the session reads the file: a change in between is then loaded next time, not missed.
        let filter = filter_print(&cfg);
        let (held, held_back) = (tokio::sync::watch::Sender::new(cfg.held), HeldBack::default());
        let (session, link, unfinished) = build_session(&cfg, true, &held, held_back.clone()).await?;
        let held_back = std::mem::take(&mut *held_back.lock().unwrap());
        Ok(Self {
            held,
            held_back,
            filter: Mutex::new(filter),
            session: RwLock::new(session),
            link: Mutex::new(link),
            cfg: Mutex::new(cfg),
            limits: Mutex::new(Limits::default()),
            rebuild: Default::default(),
            moves: Default::default(),
            unfinished: Mutex::new(unfinished.map(|wait| Instant::now() + wait)),
            settling: Default::default(),
            geo: crate::geoip::GeoIp::embedded(),
        })
    }

    /// A list-only add: what the torrent holds, plus the torrent itself and the peers that answered.
    async fn look(&self, source: AddSource, limit: Duration) -> Result<(TorrentPreview, Vec<u8>, Vec<SocketAddr>)> {
        validate(&source)?;
        let mut held = self.held.subscribe();
        // A file is only read, which the guard has nothing against.
        let network = !matches!(source, AddSource::FileBytes(_));
        if network && *held.borrow() {
            return Err(EngineError::Blocked);
        }
        let opts = AddTorrentOptions { list_only: true, ..Default::default() };
        let mut session = self.session();
        if session.cancellation_token().is_cancelled() {
            // A network change is putting a new session in its place: ask that one.
            drop(self.rebuild.read().await);
            session = self.session();
        }
        // Read after the session: a new proxy is in the settings before its session is in place.
        let proxy = self.cfg.lock().unwrap().proxy.clone();
        let fut = async {
            let source = match source {
                AddSource::Url(u) => AddSource::FileBytes(fetch_torrent(&u, proxy.as_deref()).await?),
                s => s,
            };
            session.add_torrent(to_add(source), Some(opts)).await.map_err(backend)
        };
        // A lookup runs outside the torrents that `stop` stops: without this it would go on for as long as its limit, over
        // the old connection settings. The lookup is polled first: a .torrent file needs no network and is ready at once.
        let resp = tokio::select! {
            biased;
            r = tokio::time::timeout(limit, fut) => r.map_err(|_| EngineError::Timeout)??,
            _ = held.wait_for(|h| *h), if network => return Err(EngineError::Blocked),
            _ = session.cancellation_token().cancelled() => return Err(EngineError::Timeout),
        };
        let AddTorrentResponse::ListOnly(l) = resp else {
            return Err(EngineError::Backend("unexpected response to a list-only add".into()));
        };
        let files: Vec<PreviewFile> = l
            .info
            .iter_file_details()
            .enumerate()
            // Padding (what hybrid v1+v2 torrents put between files) is never on disk: not something to choose.
            .filter(|(_, f)| !f.attrs().padding)
            .map(|(index, f)| PreviewFile { index, path: f.filename.to_pathbuf().to_string_lossy().into_owned(), size: f.len })
            .collect();
        let id = TorrentId(l.info_hash.as_string());
        let preview = TorrentPreview {
            name: l.info.name().map(|n| n.into_owned()).unwrap_or_else(|| id.0.clone()),
            total_bytes: files.iter().map(|f| f.size).sum(),
            id,
            files,
        };
        Ok((preview, l.torrent_bytes.to_vec(), l.seen_peers))
    }

    fn session(&self) -> Arc<Session> {
        self.session.read().unwrap().clone()
    }

    /// Stop all networking and flush state; call before dropping if the list must be restored next run.
    pub async fn shutdown(&self) {
        self.session().stop().await;
    }

    /// Address the engine actually listens on (useful for tests and the port-check UI).
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.session().listen_addr()
    }

    fn saved(&self, id: &TorrentId) -> Result<Saved> {
        let h = self.handle(id)?;
        let (bytes, files) = h
            .with_metadata(|m| (m.torrent_bytes.to_vec(), m.file_infos.iter().filter(|f| !f.attrs.padding).map(|f| f.relative_filename.clone()).collect::<Vec<_>>())).map_err(backend)?;
        if bytes.is_empty() {
            return Err(EngineError::Backend("The torrent's details haven't arrived yet. Try again in a moment.".into()));
        }
        Ok(Saved {
            hash: h.info_hash().as_string(),
            torrent: base64::prelude::BASE64_STANDARD.encode(bytes),
            paused: stats_of(&h).state == TorrentState::Paused || is_astray(&h),
            only_files: h.only_files(),
            limits: h.ratelimits(),
            output: h.output_folder().to_path_buf(),
            files,
        })
    }

    fn persistence_dir(&self) -> Option<PathBuf> {
        self.cfg.lock().unwrap().persistence_dir.clone()
    }

    /// An error if any of `files` in `folder` would land in Drift's own folders or a startup folder (see `off_limits`).
    fn not_our_own<'a>(&self, folder: &Path, files: impl Iterator<Item = &'a Path>) -> Result<()> {
        let (session, off) = {
            let cfg = self.cfg.lock().unwrap();
            (cfg.persistence_dir.clone(), cfg.off_limits.clone())
        };
        let files: Vec<&Path> = files.collect();
        if off.hold_any(folder, &files) || session.is_some_and(|own| saves_inside(folder, &files, &own)) {
            return Err(EngineError::Backend(super::OWN_FOLDER.into()));
        }
        Ok(())
    }

    /// Something is left to do for a move after `wait`, besides what is already planned.
    fn finish_later(&self, wait: Duration) {
        let at = Instant::now() + wait;
        let mut next = self.unfinished.lock().unwrap();
        *next = Some(next.map_or(at, |n| n.min(at)));
    }

    /// One step of finishing the moves that are left: files that have to be read or copied are dealt with in the background, so
    /// this never takes long.
    async fn finish_step(&self) {
        let Ok(mut settling) = self.settling.try_lock() else { return };
        let Some(task) = settling.as_mut() else {
            let due = self.unfinished.lock().unwrap().is_some_and(|at| at <= Instant::now());
            if let (true, Some(dir), Ok(no_other)) = (due, self.persistence_dir(), self.moves.clone().try_lock_owned()) {
                *settling = Some(tokio::task::spawn_blocking(move || {
                    let began = Instant::now();
                    let found = Move::unfinished(&dir, false);
                    (no_other, found, began.elapsed())
                }));
            }
            return;
        };
        if !task.is_finished() {
            return;
        }
        // Written, although no session is replaced: a torrent removed right now must not be added back.
        let Ok(_alone) = self.rebuild.try_write() else { return };
        let done = task.await;
        *settling = None;
        let Ok((_no_other, found, took)) = done else { return };
        // Files that aren't done yet can mean reading the same big ones again: not all the time.
        let pause = if found.0.iter().all(|(_, _, s)| matches!(s, Ok(Settled::Done))) { Duration::ZERO } else { took * 10 };
        let left = finish_moves(&self.session(), &self.link(), found, 1, &self.held).await;
        *self.unfinished.lock().unwrap() = left.map(|wait| Instant::now() + wait.max(pause));
    }

    fn being_moved(&self, id: &TorrentId) -> bool {
        // A note that makes no sense stays on disk for good, so the file alone doesn't mean it.
        let busy = self.unfinished.lock().unwrap().is_some() || self.moves.try_lock().is_err();
        busy && self.persistence_dir().is_some_and(|d| move_file(&d, &id.0).exists()) && self.spares_note(id).is_none()
    }

    /// The note of a move that is over but for originals that are still to be deleted.
    fn spares_note(&self, id: &TorrentId) -> Option<(PathBuf, Move)> {
        self.note(id).filter(|(_, mv)| mv.only_spares)
    }

    fn note(&self, id: &TorrentId) -> Option<(PathBuf, Move)> {
        let dir = self.persistence_dir()?;
        let file = move_file(&dir, &id.0);
        if !file.exists() {
            return None;
        }
        let mut bytes = Vec::new();
        insist(|| std::fs::read(&file).map(|b| bytes = b)).ok()?;
        let mv: Move = serde_json::from_slice(&bytes).ok()?;
        mv.check(&file, &dir).is_ok().then_some((file, mv))
    }

    /// The torrent is about to be removed with its files, and originals can only be told from other files as long as their
    /// copies are there: they go first, or it is an error.
    async fn delete_spares(&self, id: &TorrentId) -> Result<()> {
        if self.spares_note(id).is_none() {
            return Ok(());
        }
        let cannot = || EngineError::Backend(super::OLD_COPY.into());
        // Another torrent's move can take hours.
        let _alone = tokio::time::timeout(Duration::from_secs(5), self.moves.lock()).await.map_err(|_| cannot())?;
        let Some((file, mv)) = self.spares_note(id) else { return Ok(()) };
        match tokio::task::spawn_blocking(move || mv.tidy(false)).await.map_err(backend)? {
            Settled::Done => Move::drop_file(&file),
            Settled::SpareLeft => return Err(cannot()),
        }
        Ok(())
    }

    /// The notes on the moves of all torrents.
    fn all_notes(&self) -> Vec<(PathBuf, Move)> {
        let dir = self.persistence_dir().and_then(|d| std::fs::read_dir(d.join("moves")).ok());
        let ids = dir.into_iter().flatten().flatten().filter_map(|e| Some(TorrentId(e.path().file_stem()?.to_str()?.to_string())));
        ids.filter_map(|id| self.note(&id)).collect()
    }

    /// The torrent is about to be added with `files` in `folder`: what is there under their names is no longer an original to
    /// delete, whichever torrent it is an original of. Written down before the add, so a crash leaves an original behind
    /// rather than deleting a file in use; what is given back takes it back if the add fails. Refused while a move that isn't
    /// over has one of them on either side: it deletes or renames its files without asking who else uses them.
    async fn keep_spares_in(&self, id: &TorrentId, folder: &Path, files: impl Iterator<Item = &Path>) -> Result<Option<Kept<'_>>> {
        if self.all_notes().is_empty() {
            return Ok(None);
        }
        let moving = || EngineError::Backend("this torrent is being moved".into());
        let mut own: HashSet<PathBuf> = files.map(|f| real(&folder.join(f))).collect();
        #[cfg(windows)]
        own.insert(real(&sparse_storage::skipped_store(folder, &parse_hash(&id.0)?)));
        let is_own = |dir: &Path, (f, _): &fsmove::Item| own.contains(&real(&dir.join(f)));
        // Whether any note has one of them, or an error if that move isn't over.
        let shared = || -> Result<bool> {
            let mut any = false;
            for (_, mv) in self.all_notes() {
                let (over, new) = (mv.only_spares, mv.files.iter().any(|i| is_own(&mv.to, i)));
                let old = mv.spares().iter().any(|(dir, items)| items.iter().any(|i| is_own(dir, i)));
                if !over && (old || new) {
                    return Err(moving());
                }
                any |= old;
            }
            Ok(any)
        };
        if !shared()? {
            return Ok(None);
        }
        // Another torrent's move can take hours.
        let alone = tokio::time::timeout(Duration::from_secs(5), self.moves.clone().lock_owned()).await;
        let alone = alone.map_err(|_| moving())?;
        shared()?;
        let mut kept = Kept { engine: self, id: id.clone(), notes: Vec::new(), _alone: alone };
        for (file, mut mv) in self.all_notes() {
            let count = |mv: &Move| mv.files.len() + mv.older.iter().map(|(_, f)| f.len()).sum::<usize>();
            let before = count(&mv);
            mv.files.retain(|i| !is_own(&mv.torrent.output, i));
            mv.older.iter_mut().for_each(|(dir, items)| items.retain(|i| !is_own(dir, i)));
            mv.older.retain(|(_, items)| !items.is_empty());
            if count(&mv) == before {
                continue;
            }
            kept.notes.push((file.clone(), std::fs::read(&file).map_err(backend)?));
            if count(&mv) == 0 {
                insist(|| std::fs::remove_file(&file)).map_err(backend)?;
            } else {
                mv.save(&file).map_err(backend)?;
            }
        }
        Ok(Some(kept))
    }

    fn link(&self) -> Link {
        #[allow(clippy::clone_on_copy)] // `()` off Windows
        self.link.lock().unwrap().clone()
    }

    fn handle(&self, id: &TorrentId) -> Result<Arc<ManagedTorrent>> {
        self.session().get(TorrentIdOrHash::Hash(parse_hash(&id.0)?)).ok_or(EngineError::NotFound)
    }

    /// Caller holds the session write lock through deletion. Do not let an add or a move claim
    /// one of these paths between checking other torrents and unlinking the file.
    fn deletion(&self, h: &ManagedTorrent, confirmed: Option<&HashSet<usize>>) -> Result<Deletion> {
        if is_astray(h) {
            return Err(EngineError::Backend(ASTRAY.into()));
        }
        let folder = h.output_folder().to_path_buf();
        let picked = h.only_files().map(|p| p.into_iter().collect::<HashSet<_>>());
        let progress = h.stats().file_progress;
        let files = h.with_metadata(|m| m.file_infos.iter().enumerate()
            .filter(|(i, f)| !f.attrs.padding && picked.as_ref().is_none_or(|s| s.contains(i)) && confirmed.is_none_or(|s| s.contains(i)))
            .map(|(i, f)| (f.relative_filename.clone(), f.len, progress.get(i).copied().unwrap_or(0)))
            .collect::<Vec<_>>()).map_err(backend)?;
        self.not_our_own(&folder, files.iter().map(|(path, _, _)| path.as_path()))?;
        let protected = self.protected_paths(h)?;
        let own_folder = confirmed.is_none() && folder.file_name().is_some_and(|f| *f == *folder_name(&h.name().unwrap_or_default()));
        Ok(Deletion {
            #[cfg(windows)]
            store: confirmed.is_none().then(|| sparse_storage::skipped_store(&folder, &h.info_hash())),
            folder, files, protected, own_folder,
        })
    }

    fn protected_paths(&self, h: &ManagedTorrent) -> Result<Vec<PathBuf>> {
        let others = self.session().with_torrents(|it| it.filter(|(_, t)| t.info_hash() != h.info_hash())
            .map(|(_, t)| t.clone()).collect::<Vec<_>>());
        let mut protected = Vec::new();
        for other in others {
            if held_on_share(&other) {
                continue;
            }
            other.with_metadata(|m| {
                protected.extend(m.file_infos.iter().filter(|f| !f.attrs.padding)
                    .map(|f| other.output_folder().join(&f.relative_filename)));
            }).map_err(backend)?;
        }
        // An unfinished move may temporarily be absent from the session.
        for (_, mv) in self.all_notes().into_iter().filter(|(_, mv)| !mv.only_spares) {
            for path in &mv.torrent.files {
                protected.push(mv.torrent.output.join(path));
                protected.push(mv.to.join(path));
            }
        }
        Ok(protected)
    }

    fn apply_limits(session: &Session, l: Limits) {
        session.ratelimits.set_download_bps(l.down_bps.and_then(NonZeroU32::new));
        session.ratelimits.set_upload_bps(l.up_bps.and_then(NonZeroU32::new));
    }
}

struct Deletion {
    folder: PathBuf,
    files: Vec<(PathBuf, u64, u64)>,
    protected: Vec<PathBuf>,
    own_folder: bool,
    #[cfg(windows)]
    store: Option<PathBuf>,
}

impl Deletion {
    /// Returns whether any pieces need repairing and the paths that could not safely be deleted.
    fn run(self) -> (bool, Vec<String>) {
        let protected: HashSet<_> = self.protected.iter().map(|p| real(p)).collect();
        let root = real(&self.folder);
        let mut left = Vec::new();
        let mut deleted = false;
        for (rel, size, progress) in self.files {
            let path = self.folder.join(&rel);
            let remove = || -> std::io::Result<()> {
                let meta = std::fs::symlink_metadata(&path)?;
                let actual = real(&path);
                if protected.contains(&actual) {
                    return Err(std::io::Error::other("used by another torrent"));
                }
                let unverified = progress == 0 && meta.len() > 0;
                // Untouched sparse reservations have a logical size but occupy no data blocks.
                #[cfg(windows)]
                let unverified = unverified && (meta.len() != size || fsmove::sparse::allocated_bytes(&path) != 0);
                #[cfg(unix)]
                let unverified = unverified && (meta.len() != size || std::os::unix::fs::MetadataExt::blocks(&meta) != 0);
                if !plain_relative(&rel) || !actual.starts_with(&root) || !meta.is_file() || meta.len() > size || meta.len() < progress {
                    return Err(std::io::Error::other("could not confirm this file belongs to the torrent"));
                }
                // A short reservation may occupy real clusters even before the first piece arrives.
                if unverified && (meta.len() != size || size > 1024 * 1024 || std::fs::read(&path)?.iter().any(|&b| b != 0)) {
                    return Err(std::io::Error::other("no verified data for this file"));
                }
                std::fs::remove_file(&path)
            };
            match remove() {
                Ok(()) => {
                    deleted = true;
                    let mut parent = path;
                    while parent.pop() && parent != self.folder && parent.starts_with(&self.folder) {
                        if !std::fs::symlink_metadata(&parent).is_ok_and(|m| m.is_dir()) || std::fs::remove_dir(&parent).is_err() {
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => left.push(format!("{} ({e})", path.display())),
            }
        }
        #[cfg(windows)]
        if let Some(path) = self.store {
            if !protected.contains(&real(&path)) {
                if let Err(e) = sparse_storage::remove_store(&path) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        left.push(format!("{} ({e})", path.display()));
                    }
                }
            }
        }
        if self.own_folder && std::fs::symlink_metadata(&self.folder).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir(self.folder);
        }
        (deleted, left)
    }
}

/// Originals that are a new torrent's files from now on (see `keep_spares_in`). Nobody acts on the notes meanwhile.
struct Kept<'a> {
    engine: &'a RqbitEngine,
    id: TorrentId,
    /// Each note as it was.
    notes: Vec<(PathBuf, Vec<u8>)>,
    _alone: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for Kept<'_> {
    fn drop(&mut self) {
        if self.engine.handle(&self.id).is_ok() {
            return;
        }
        for (file, was) in &self.notes {
            if let Err(e) = insist(|| crate::jsonfile::write_atomic(file, was)) {
                eprintln!("couldn't write {} again: {e}", file.display());
            }
        }
    }
}

fn backend(e: impl std::fmt::Display) -> EngineError {
    EngineError::Backend(format!("{e:#}"))
}

/// Reject garbage before it reaches librqbit so the UI gets `InvalidInput`, not a generic engine error.
fn validate(source: &AddSource) -> Result<()> {
    let bad = |what: &str| Err(EngineError::InvalidInput(what.into()));
    match source {
        AddSource::Magnet(m) => match librqbit::Magnet::parse(m).ok().and_then(|m| m.as_id20()) {
            Some(_) => Ok(()),
            None => bad("not a valid magnet link or info-hash"),
        },
        AddSource::FileBytes(b) => match librqbit::torrent_from_bytes(b) {
            Ok(_) => Ok(()),
            Err(_) => bad("not a valid .torrent file"),
        },
        AddSource::Url(u) if u.starts_with("http://") || u.starts_with("https://") => Ok(()),
        AddSource::Url(_) => bad("only http(s) torrent URLs are supported"),
    }
}

fn to_add(source: AddSource) -> AddTorrent<'static> {
    match source {
        AddSource::Magnet(s) | AddSource::Url(s) => AddTorrent::Url(Cow::Owned(s)),
        AddSource::FileBytes(b) => AddTorrent::from_bytes(b),
    }
}

/// The folder name a torrent gets: its name with the characters Windows forbids replaced.
fn folder_name(name: &str) -> String {
    let clean: String = name.chars().map(|c| if r#"/\:*?"<>|"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    // Dots and spaces go together: trimmed one kind at a time, `.. .` would be left as `..`.
    let clean = clean.trim_start().trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if clean.is_empty() { "torrent".into() } else { clean.into() }
}

/// The folder a torrent's files go in: a multi-file torrent gets its own folder named after it inside `base`, a
/// single file goes straight into `base` unless `nest_single` asks for a folder too. (librqbit does this itself only
/// when it chooses the folder; when we give it one it uses it as is, which used to spill a torrent's `game/`,
/// `lib/`... straight into the save folder.)
fn torrent_folder(base: &Path, name: &str, files: usize, nest_single: bool) -> PathBuf {
    if files <= 1 && !nest_single {
        return base.to_path_buf();
    }
    base.join(folder_name(name))
}

fn id_of(h: &ManagedTorrent) -> TorrentId {
    TorrentId(h.info_hash().as_string())
}

/// The picked files that something was downloaded of, so they have to be on the disk. Not known (none) while the torrent is
/// being checked or has failed.
fn downloaded(h: &ManagedTorrent) -> Vec<PathBuf> {
    let (had, picked) = (h.stats().file_progress, h.only_files());
    let is_there = |i: usize| had.get(i).is_some_and(|n| *n > 0) && picked.as_ref().is_none_or(|p| p.contains(&i));
    h.with_metadata(|m| m.file_infos.iter().enumerate().filter(|(i, f)| !f.attrs.padding && is_there(*i)).map(|(_, f)| f.relative_filename.clone()).collect()).unwrap_or_default()
}

fn stats_of(h: &ManagedTorrent) -> TorrentStats {
    stats_from(h, &h.stats())
}

/// `s` is what `h.stats()` gave: asking is not free (it copies the progress of every file), so it is asked once.
fn stats_from(h: &ManagedTorrent, s: &librqbit::TorrentStats) -> TorrentStats {
    let astray = is_astray(h).then_some(ASTRAY);
    let state = match s.state {
        _ if astray.is_some() => TorrentState::Error,
        TorrentStatsState::Initializing { paused: true } => TorrentState::Paused,
        TorrentStatsState::Initializing { paused: false } => TorrentState::Checking,
        TorrentStatsState::Live if s.finished => TorrentState::Seeding,
        TorrentStatsState::Live => TorrentState::Downloading,
        TorrentStatsState::Paused => TorrentState::Paused,
        TorrentStatsState::Error => TorrentState::Error,
    };
    let (down_bps, up_bps, peers_live) = match &s.live {
        Some(l) => (
            l.download_speed.as_bytes(),
            l.upload_speed.as_bytes(),
            l.snapshot.peer_stats.live,
        ),
        None => (0, 0, 0),
    };
    // librqbit's own ETA field is private, so derive it from the current speed.
    // A check paused part way shows as plain Paused, so its count of checked bytes must not read as downloaded ones.
    let progress_bytes = match s.state {
        TorrentStatsState::Initializing { paused: true } => 0,
        _ => s.progress_bytes,
    };
    let remaining = s.total_bytes.saturating_sub(progress_bytes);
    let eta_secs = (state == TorrentState::Downloading && down_bps > 0).then(|| remaining / down_bps);
    let id = id_of(h);
    TorrentStats {
        name: h.name().unwrap_or_else(|| id.0.clone()),
        id,
        state,
        error: plain_error(astray.or(s.error.as_deref())),
        error_detail: astray.map(str::to_string).or_else(|| s.error.clone()),
        total_bytes: s.total_bytes,
        progress_bytes,
        received_data: s.live.as_ref().is_some_and(|l| l.snapshot.downloaded_and_checked_bytes > 0),
        uploaded_bytes: s.uploaded_bytes,
        down_bps,
        up_bps,
        peers_live,
        eta_secs,
        tracker: h.shared().trackers.iter().min().and_then(|u| u.host_str().map(str::to_owned)),
    }
}

#[async_trait]
impl TorrentEngine for RqbitEngine {
    async fn add(&self, req: AddRequest) -> Result<TorrentId> {
        validate(&req.source)?;
        // librqbit resolves magnet metadata before noticing a torrent is already managed; short-circuit.
        if let AddSource::Magnet(m) = &req.source {
            let hash = librqbit::Magnet::parse(m).ok().and_then(|m| m.as_id20());
            if let Some(h) = hash.and_then(|h| self.session().get(TorrentIdOrHash::Hash(h))) {
                return Ok(id_of(&h));
            }
        }
        // Where the files go: needs the torrent's name and file count, which a list-only look gives.
        // For a magnet or an address that look has fetched the whole torrent, so add from it rather than fetching it twice.
        let mut source = req.source.clone();
        let mut peers = req.peers.clone();
        // A magnet's own file choice (`so=`) is only read from the magnet, which the code below replaces.
        let only_files = req.only_files.clone().or_else(|| match &req.source {
            AddSource::Magnet(m) => librqbit::Magnet::parse(m).ok().and_then(|m| m.get_select_only()),
            _ => None,
        });
        // Never left to librqbit: the folder it picks for a nameless torrent comes from a file name and can be `..`.
        let base = without_dots(&req.output_dir.clone().unwrap_or_else(|| self.cfg.lock().unwrap().output_dir.clone()));
        // A magnet nobody answers yet ends in `Timeout`, and the manager asks again: librqbit's own wait has no end
        // and never goes back to a peer that failed once.
        let asked = self.session();
        let looked = match self.look(req.source.clone(), req.patience).await {
            // The manager asks for an address only once, so one cut off by a network change is fetched again here (`look`
            // waits for the new session).
            Err(EngineError::Timeout) if matches!(source, AddSource::Url(_)) && asked.cancellation_token().is_cancelled() => {
                self.look(req.source.clone(), req.patience).await
            }
            r => r,
        };
        let (p, bytes, seen) = looked?;
        if !matches!(source, AddSource::FileBytes(_)) {
            source = AddSource::FileBytes(bytes);
            peers.extend(seen);
        }
        let output_folder = torrent_folder(&base, &p.name, p.files.len(), req.folder_for_single);
        self.not_our_own(&output_folder, p.files.iter().map(|f| Path::new(&f.path)))?;
        let _kept = match self.handle(&p.id) {
            Err(_) => self.keep_spares_in(&p.id, &output_folder, p.files.iter().map(|f| Path::new(&f.path))).await?,
            Ok(_) => None,
        };
        // Reading them can take minutes, so nothing is locked meanwhile.
        let its_own = match &source {
            AddSource::FileBytes(torrent) if self.handle(&p.id).is_err() && !self.being_moved(&p.id) => {
                let (torrent, folder) = (torrent.clone(), output_folder.clone());
                tokio::task::spawn_blocking(move || finds_its_files(&torrent, &folder)).await.map_err(backend)??
            }
            _ => false,
        };
        let _same_session = self.rebuild.read().await;
        // A move may have started while the existing data was being checked.
        for (_, mv) in self.all_notes().into_iter().filter(|(_, mv)| !mv.only_spares) {
            let reserved: HashSet<_> = mv.torrent.files.iter()
                .flat_map(|f| [real(&mv.torrent.output.join(f)), real(&mv.to.join(f))]).collect();
            if p.files.iter().any(|f| reserved.contains(&real(&output_folder.join(&f.path)))) {
                return Err(EngineError::Backend("this torrent is being moved".into()));
            }
        }
        // Out of the session only because it is being moved: a second one would write into the folders of the move.
        if self.handle(&p.id).is_err() && self.being_moved(&p.id) {
            return Err(EngineError::Backend("this torrent is being moved".into()));
        }
        #[cfg(windows)]
        let _known = its_own.then(|| {
            let known = Known(self, self.link(), parse_hash(&p.id.0).expect("an id of the engine's"));
            known.1.known(&known.2);
            known
        });
        let make = || {
            let opts = AddTorrentOptions {
                overwrite: its_own,
                paused: req.paused || self.held(),
                only_files: only_files.clone(),
                output_folder: Some(output_folder.to_string_lossy().into_owned()),
                initial_peers: (!peers.is_empty()).then(|| peers.clone()),
                ..Default::default()
            };
            (to_add(source.clone()), opts)
        };
        add_insisting(&self.session(), ADD_TRIES, make).await.map(|h| id_of(&h))
    }

    async fn inspect(&self, source: AddSource) -> Result<TorrentPreview> {
        self.look(source, Duration::from_secs(30)).await.map(|(preview, _, _)| preview)
    }

    async fn open_file(&self, id: &TorrentId, file: usize) -> Result<OpenFile> {
        let h = self.handle(id)?;
        // It waits for a check to end, however long that takes (for good, if the torrent is paused during it).
        let stream = tokio::time::timeout(Duration::from_millis(500), h.stream(file))
            .await
            .map_err(|_| EngineError::Backend("the torrent is still being checked".into()))?
            .map_err(backend)?;
        let len = stream.len();
        Ok(OpenFile { len, reader: Box::new(Box::pin(stream)) })
    }

    async fn list(&self) -> Result<Vec<TorrentStats>> {
        self.finish_step().await;
        Ok(self.session().with_torrents(|it| it.map(|(_, h)| stats_of(h)).collect()))
    }

    async fn details(&self, id: &TorrentId) -> Result<TorrentDetails> {
        let h = self.handle(id)?;
        let from_engine = h.stats();
        let stats = stats_from(&h, &from_engine);
        let selected = h.only_files();
        let progress = from_engine.file_progress;
        // Magnets have no metadata yet: report an empty file list instead of failing.
        let files = h
            .with_metadata(|m| {
                m.file_infos
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| !f.attrs.padding)
                    .map(|(i, f)| FileDetails {
                        index: i,
                        path: f.relative_filename.to_string_lossy().into_owned(),
                        size: f.len,
                        progress_bytes: progress.get(i).copied().unwrap_or(0),
                        selected: selected.as_ref().is_none_or(|s| s.contains(&i)),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut peers: Vec<PeerInfo> = h
            .live()
            .map(|live| {
                live.per_peer_stats_snapshot(PeerStatsFilter::default())
                    .peers
                    .into_iter()
                    .map(|(addr, p)| PeerInfo {
                        country: self.geo.country_of_addr(&addr),
                        addr,
                        client: p.client_name,
                        transport: p.conn_kind.map(|k| format!("{k:?}").to_lowercase()).unwrap_or_default(),
                        downloaded_bytes: p.counters.fetched_bytes,
                        uploaded_bytes: p.counters.uploaded_bytes,
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Stable order: sorting by traffic reshuffled the rows every refresh (and ties came out in hash order).
        peers.sort_by(|a, b| a.addr.cmp(&b.addr));
        let mut trackers: Vec<String> = h.shared().trackers.iter().map(|u| u.to_string()).collect();
        trackers.sort();
        Ok(TorrentDetails { stats, files, peers, trackers, save_path: h.output_folder().to_string_lossy().into_owned() })
    }

    async fn pause(&self, id: &TorrentId) -> Result<()> {
        let h = self.handle(id)?;
        self.session().pause(&h).await.map_err(backend)
    }

    async fn resume(&self, id: &TorrentId) -> Result<()> {
        let h = self.handle(id)?;
        if is_astray(&h) {
            return Err(EngineError::Backend(ASTRAY.into()));
        }
        if self.held() {
            return Err(EngineError::Blocked);
        }
        let session = self.session();
        if session.cancellation_token().is_cancelled() {
            // It would be lost with the session. The caller asks again.
            return Err(EngineError::Backend("the engine is restarting for a network change".into()));
        }
        session.unpause(&h).await.map_err(backend)
    }

    async fn remove(&self, id: &TorrentId, delete_files: bool) -> Result<()> {
        if delete_files && !held_on_share(&*self.handle(id)?) {
            self.delete_spares(id).await?;
        }
        let _same_session = self.rebuild.write().await;
        let h = self.handle(id)?;
        let hash = h.info_hash();
        let deletion = (delete_files && !held_on_share(&h)).then(|| self.deletion(&h, None)).transpose()?;
        // The library's delete-files option unlinks every metadata path and only logs failures.
        self.session().delete(TorrentIdOrHash::Hash(hash), false).await.map_err(backend)?;
        #[cfg(windows)]
        self.link.lock().unwrap().forget(&hash);
        // A move that ended but whose note could not be deleted must not bring it back at the next start. One about originals
        // that are still to be deleted never does.
        if let (Some(dir), None) = (self.persistence_dir(), self.spares_note(id)) {
            Move::drop_file(&move_file(&dir, &hash.as_string()));
        }
        if delete_files && deletion.is_none() {
            return Err(EngineError::FilesLeft(h.output_folder().display().to_string()));
        }
        if let Some(plan) = deletion {
            let (_, left) = tokio::task::spawn_blocking(move || plan.run()).await.map_err(|e| EngineError::FilesLeft(e.to_string()))?;
            if !left.is_empty() {
                return Err(EngineError::FilesLeft(left.join("\n")));
            }
        }
        Ok(())
    }

    async fn recheck(&self, id: &TorrentId) -> Result<()> {
        let _same_session = self.rebuild.read().await;
        let h = self.handle(id)?;
        if is_astray(&h) {
            return Err(EngineError::Backend(ASTRAY.into()));
        }
        self.session().recheck(&h).map_err(backend)
    }

    async fn relocate(&self, id: &TorrentId, dest: &Path) -> Result<()> {
        let _no_other = self.moves.lock().await;
        // Freeze adds and file selection until the move has a durable reservation.
        let same_session = self.rebuild.write().await;
        let mut saved = self.saved(id)?;
        let h = self.handle(id)?;
        let (hash, name) = (h.info_hash(), h.name().unwrap_or_default());
        // A single file that already sits in a folder of its own stays in one at the new place.
        let nested = saved.files.len() == 1 && saved.output.file_name().is_some_and(|f| *f == *folder_name(&name));
        let to = torrent_folder(&without_dots(dest), &name, saved.files.len(), nested);
        // Its files stay where they are, unseen: at the new place it starts over.
        let on_share = held_on_share(&h);
        // Also the same folder written another way.
        let same = saved.output == to || !on_share && std::fs::canonicalize(&saved.output).is_ok_and(|a| std::fs::canonicalize(&to).is_ok_and(|b| a == b));
        // A held torrent whose folder turns out to be the one the user chooses: the files stay, it is added again there.
        if same && !is_astray(&h) {
            return Ok(());
        }
        self.not_our_own(&to, saved.files.iter().map(PathBuf::as_path))?;
        let failed = |e: std::io::Error| EngineError::Backend(e.to_string());
        // Everything that can refuse the move comes before it is written down: from then on what is in `to` is ours.
        if !same {
            fsmove::check_free(&to, &saved.files).map_err(failed)?;
        }
        // Keep all names reserved at the destination, but never move a local
        // document merely because its name matches a skipped metadata entry.
        let picked = saved.only_files.as_ref().map(|ids| ids.iter().copied().collect::<HashSet<_>>());
        #[allow(unused_mut)]
        let mut candidates = h.with_metadata(|m| m.file_infos.iter().enumerate()
            .filter(|(i, f)| !f.attrs.padding && picked.as_ref().is_none_or(|s| s.contains(i)))
            .map(|(_, f)| f.relative_filename.clone()).collect::<Vec<_>>()).map_err(backend)?;
        #[cfg(windows)]
        if !same {
            candidates.push(sparse_storage::skipped_store(Path::new(""), &hash));
        }
        if !same {
            let protected: HashSet<_> = self.protected_paths(&h)?.iter().map(|p| real(p)).collect();
            for rel in &candidates {
                if (!on_share && protected.contains(&real(&saved.output.join(rel)))) || protected.contains(&real(&to.join(rel))) {
                    return Err(EngineError::Backend(format!("{} is used by another torrent", rel.display())));
                }
            }
        }
        // Nothing may be written any more once the files are listed. (Refused if it isn't running, which is as good.)
        let session = self.session();
        let _ = session.pause(&h).await;
        let was_paused = saved.paused;
        let carry_on = async |e: EngineError| {
            // The guard resumes it with the others when its hold ends.
            if !was_paused && !self.held() {
                let _ = session.unpause(&h).await;
            }
            Err(e)
        };
        // The hidden file with the bytes of the files you didn't pick goes along. One already there is from an old copy of
        // this torrent.
        #[cfg(windows)]
        if !same {
            match std::fs::remove_file(sparse_storage::skipped_store(&to, &hash)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return carry_on(failed(e)).await,
                _ => saved.files.push(sparse_storage::skipped_store(Path::new(""), &hash)),
            }
        }
        let from = saved.output.clone();
        let files = match if on_share { Ok(Vec::new()) } else { fsmove::present(&from, &candidates) } {
            Ok(_) if same => Vec::new(),
            Ok(f) => f,
            Err(e) => return carry_on(failed(e)).await,
        };
        if let Some(f) = downloaded(&h).into_iter().find(|d| !on_share && files.iter().all(|(f, _)| f != d)) {
            return carry_on(EngineError::Backend(format!("{} is missing from {}", f.display(), from.display()))).await;
        }
        // Before the torrent leaves the session: it would be checked when it comes back, with the file still locked.
        if let Err(e) = fsmove::check_readable(&from, &files) {
            return carry_on(failed(e)).await;
        }
        let moving: HashSet<&PathBuf> = files.iter().map(|(f, _)| f).collect();
        let absent = if same { Vec::new() } else { saved.files.iter().filter(|r| !moving.contains(r)).cloned().collect() };
        let older = self.spares_note(id).map_or_else(Vec::new, |(_, mv)| mv.spares());
        let mv = Move { torrent: saved, to, files, absent, moved: false, only_spares: false, older };
        let file = self.persistence_dir().map(|d| move_file(&d, &mv.torrent.hash));
        if let Err(e) = mv.save_to(file.as_deref()) {
            // It can be there all the same, only not flushed. Nothing has moved, so the next look at it ends it.
            self.finish_later(Duration::ZERO);
            return carry_on(failed(e)).await;
        }
        // Deleting from the session (not from disk) closes the files so they can be moved.
        if let Err(e) = session.delete(TorrentIdOrHash::Hash(hash), false).await {
            if let Some(wait) = file.as_deref().and_then(|f| mv.torrent_is_back(f, Settled::Done)) {
                self.finish_later(wait);
            }
            return carry_on(backend(e)).await;
        }
        // The torrent's hidden file is about to move, so the storage must not keep the old place in mind.
        #[cfg(windows)]
        self.link().forget(&hash);
        // The torrent is in no session and its note keeps others off it, so the session may be replaced during a long copy.
        drop(same_session);
        let note = file.clone();
        let moving = tokio::task::spawn_blocking(move || {
            let mut mv = mv;
            let (to, files) = (mv.to.clone(), mv.files.clone());
            let result = fsmove::move_files(&from, &to, &files, || {
                // Again: the copies can have taken hours. Now everything can still go back.
                fsmove::check_free(&to, &mv.absent)?;
                mv.moved = true;
                mv.save_to(note.as_deref())
            });
            mv.moved = result.is_ok();
            (result, mv)
        });
        let (result, mv) = match moving.await {
            Ok(r) => r,
            Err(e) => {
                // It panicked. What the note says is still true.
                self.finish_later(Duration::ZERO);
                return Err(backend(e));
            }
        };
        let _same_session = self.rebuild.read().await;
        let (session, link) = (self.session(), self.link());
        if result.as_ref().is_err_and(|e| !e.restored) && file.is_some() {
            // Some files are still on the other side. `list` keeps trying to bring them back, and then the torrent.
            self.finish_later(Duration::ZERO);
        } else {
            match (add_back(&session, &link, &mv, ADD_TRIES, &self.held).await, &file) {
                (Ok(()), Some(f)) => {
                    if let Some(wait) = mv.torrent_is_back(f, *result.as_ref().unwrap_or(&Settled::Done)) {
                        self.finish_later(wait);
                    }
                }
                (Ok(()), None) => {}
                // The files are where they should be and the torrent is written down: `list` adds it as soon as it can.
                (Err(e), Some(_)) => {
                    eprintln!("couldn't add {} back after its move, trying again: {e}", id.0);
                    self.finish_later(Duration::ZERO);
                }
                (Err(e), None) => return Err(e),
            }
        }
        result.map(drop).map_err(|e| failed(e.error))
    }

    async fn set_files(&self, id: &TorrentId, selected: Vec<usize>, confirmation: Option<super::FileDeletion>) -> Result<()> {
        let _same_session = self.rebuild.write().await;
        let h = self.handle(id)?;
        let set: HashSet<usize> = selected.into_iter().collect();
        let deletion = if let Some(c) = confirmation {
            let picked = h.only_files().map(|v| v.into_iter().collect::<HashSet<_>>());
            let confirmed = h.with_metadata(|m| c.validate(m.file_infos.iter().enumerate()
                .filter(|(i, f)| !f.attrs.padding && picked.as_ref().is_none_or(|s| s.contains(i)))
                .map(|(i, _)| i), &set)).map_err(backend)??;
            Some(self.deletion(&h, Some(&confirmed))?)
        } else {
            None
        };
        // The storage hears first: files that are picked now get the bytes it kept for them written into the real file
        // before the torrent starts to want them.
        #[cfg(windows)]
        self.link.lock().unwrap().set_picks(&h.info_hash(), &set);
        let r = self.session().update_only_files(&h, &set).await.map_err(backend);
        #[cfg(windows)]
        if r.is_err() {
            if let Some(now) = h.only_files() {
                self.link.lock().unwrap().set_picks(&h.info_hash(), &now.into_iter().collect());
            }
        }
        r?;
        if let Some(plan) = deletion {
            let (deleted, left) = tokio::task::spawn_blocking(move || plan.run()).await.map_err(backend)?;
            if deleted {
                self.session().recheck(&h).map_err(backend)?;
            }
            if !left.is_empty() {
                return Err(EngineError::Backend(format!("couldn't delete {}", left.join("\n"))));
            }
        }
        Ok(())
    }

    async fn set_torrent_limits(&self, id: &TorrentId, limits: Limits) -> Result<()> {
        let want = LimitsConfig { download_bps: limits.down_bps.and_then(NonZeroU32::new), upload_bps: limits.up_bps.and_then(NonZeroU32::new) };
        let h = self.handle(id)?;
        if h.ratelimits() != want {
            h.set_ratelimits(want);
        }
        Ok(())
    }

    async fn set_live_limits(&self, id: &TorrentId, limits: Limits) -> Result<()> {
        let Some(live) = self.handle(id)?.live() else { return Ok(()) };
        let l = live.ratelimits();
        let (down, up) = (limits.down_bps.and_then(NonZeroU32::new), limits.up_bps.and_then(NonZeroU32::new));
        // A new limiter starts with a full bucket, so only swap it when the cap really changes.
        if l.get_download_bps() != down {
            l.set_download_bps(down);
        }
        if l.get_upload_bps() != up {
            l.set_upload_bps(up);
        }
        Ok(())
    }

    async fn set_limits(&self, limits: Limits) -> Result<()> {
        *self.limits.lock().unwrap() = limits;
        Self::apply_limits(&self.session(), limits);
        Ok(())
    }

    async fn set_network(&self, n: NetworkConfig) -> Result<()> {
        let _alone = self.rebuild.write().await;
        let no_move = self.moves.try_lock();
        let old_cfg = self.cfg.lock().unwrap().clone();
        let mut new_cfg = old_cfg.clone();
        new_cfg.listen = n.listen_port.map(|p| SocketAddr::from((Ipv6Addr::UNSPECIFIED, p)));
        new_cfg.dht = n.dht;
        new_cfg.upnp = n.upnp;
        new_cfg.proxy = n.proxy.filter(|p| !p.trim().is_empty());
        new_cfg.blocklist_file = n.blocklist_file;
        let filter = filter_print(&new_cfg);
        let same_list = filter.is_none() || filter == *self.filter.lock().unwrap();
        if new_cfg.network_key() == old_cfg.network_key() && same_list {
            return Ok(());
        }
        if let Some(p) = &new_cfg.proxy {
            let ok = reqwest::Url::parse(p).is_ok_and(|u| u.scheme() == "socks5" && u.host_str().is_some() && u.port().is_some());
            if !ok {
                return Err(EngineError::InvalidInput("not a valid socks5://host:port proxy address".into()));
            }
        }

        // The old session must release its port and state files before a new one can take them over.
        self.session().stop().await;
        *self.filter.lock().unwrap() = filter;
        let (session, link, unfinished) = match build_session(&new_cfg, no_move.is_ok(), &self.held, Default::default()).await {
            Ok(s) => s,
            Err(e) => {
                // Put the previous settings back so the app isn't left without an engine.
                *self.filter.lock().unwrap() = filter_print(&old_cfg);
                let (restored, link, unfinished) = build_session(&old_cfg, no_move.is_ok(), &self.held, Default::default()).await?;
                Self::apply_limits(&restored, *self.limits.lock().unwrap());
                *self.session.write().unwrap() = restored;
                *self.link.lock().unwrap() = link;
                *self.unfinished.lock().unwrap() = unfinished.map(|wait| Instant::now() + wait);
                return Err(e);
            }
        };
        Self::apply_limits(&session, *self.limits.lock().unwrap());
        // First: whoever gets the new session must not find the old proxy here (see `look`).
        *self.cfg.lock().unwrap() = new_cfg;
        *self.session.write().unwrap() = session;
        *self.link.lock().unwrap() = link;
        *self.unfinished.lock().unwrap() = unfinished.map(|wait| Instant::now() + wait);
        Ok(())
    }

    async fn network_status(&self) -> Result<NetworkStatus> {
        Ok(NetworkStatus { listen_port: self.session().listen_addr().map(|a| a.port()) })
    }

    fn set_held(&self, held: bool) {
        self.held.send_if_modified(|h| std::mem::replace(h, held) != held);
    }

    fn held_back(&self) -> Vec<TorrentId> {
        self.held_back.clone()
    }

    fn held(&self) -> bool {
        *self.held.borrow()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn drift_announces_under_its_own_name() {
        let (id, name) = super::identity();
        let (ver, bytes) = (env!("CARGO_PKG_VERSION"), id.0);
        let p: Vec<u32> = ver.split('.').map(|x| x.parse().unwrap()).collect();
        assert_eq!(&bytes[..8], format!("-DR{}{}{}{}-", p[0] % 10, p[1] % 10, p[2] / 10 % 10, p[2] % 10).as_bytes());
        assert_eq!(name, format!("Drift {ver}"));
    }

    use std::time::{Duration, Instant};

    use librqbit::spawn_utils::BlockingSpawner;
    use librqbit::{create_torrent, CreateTorrentOptions};

    use super::*;

    fn payload() -> Vec<u8> {
        (0..3 * 1024 * 1024u32).map(|i| (i.wrapping_mul(31) >> 3) as u8).collect()
    }

    #[tokio::test]
    async fn removing_a_torrent_preserves_a_file_created_in_a_skipped_slot() {
        let root = scratch("remove-skipped");
        let seed = root.join("seed/pair");
        let dl = root.join("dl");
        std::fs::create_dir_all(&seed).unwrap();
        for name in ["a.bin", "b.bin"] {
            std::fs::write(seed.join(name), vec![7; 32768]).unwrap();
        }
        let bytes = create_torrent(&seed, CreateTorrentOptions { piece_length: Some(16384), ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(bytes.to_vec()));
        req.only_files = Some(vec![0]);
        let id = engine.add(req).await.unwrap();
        let details = engine.details(&id).await.unwrap();
        let skipped = dl.join("pair").join(&details.files.iter().find(|f| !f.selected).unwrap().path);
        for _ in 0..200 {
            if engine.list().await.unwrap()[0].state == TorrentState::Downloading {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::create_dir_all(skipped.parent().unwrap()).unwrap();
        std::fs::write(&skipped, b"personal document").unwrap();
        engine.remove(&id, true).await.unwrap();
        assert_eq!(std::fs::read(skipped).unwrap(), b"personal document");
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn moving_leaves_a_skipped_document_and_rejects_a_shared_source() {
        let root = scratch("move-ownership");
        let (_, engine, album) = saved_album(&root).await;
        let folder = root.join("dl/album");
        let shared = folder.join("a.bin");
        let bytes = create_torrent(&shared, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(bytes.to_vec()));
        req.output_dir = Some(folder.clone());
        let other = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &other, 20).await.0, TorrentState::Seeding);
        let done = root.join("done");
        assert!(engine.relocate(&album, &done).await.is_err());
        assert_eq!(std::fs::read(&shared).unwrap(), payload());
        engine.remove(&other, false).await.unwrap();
        let keep = engine.details(&album).await.unwrap().files.into_iter().find(|f| f.path == "a.bin").unwrap().index;
        engine.set_files(&album, vec![keep], None).await.unwrap();
        let skipped = folder.join("b.bin");
        std::fs::write(&skipped, b"personal document").unwrap();
        engine.relocate(&album, &done).await.unwrap();
        assert_eq!(std::fs::read(skipped).unwrap(), b"personal document");
        assert!(!done.join("album/b.bin").exists());
        assert_eq!(std::fs::read(done.join("album/a.bin")).unwrap(), payload());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn removing_a_torrent_preserves_files_another_torrent_uses() {
        let root = scratch("remove-shared");
        let file = root.join("data.bin");
        std::fs::write(&file, payload()).unwrap();
        let engine = RqbitEngine::new(engine_cfg(&root, None)).await.unwrap();
        let mut ids = Vec::new();
        for size in [16384, 32768] {
            let bytes = create_torrent(&file, CreateTorrentOptions { piece_length: Some(size), ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
            let id = engine.add(AddRequest::new(AddSource::FileBytes(bytes.to_vec()))).await.unwrap();
            assert_eq!(state_after(&engine, &id, 20).await.0, TorrentState::Seeding);
            ids.push(id);
        }
        assert_ne!(ids[0], ids[1]);
        assert!(!engine.details(&ids[0]).await.unwrap().stats.received_data, "checking existing data did not download it");
        let result = engine.remove(&ids[0], true).await;
        assert_eq!(std::fs::read(&file).unwrap(), payload());
        assert!(result.unwrap_err().to_string().contains("data.bin"));
        assert_eq!(engine.list().await.unwrap().len(), 1);
        engine.remove(&ids[1], true).await.unwrap();
        assert!(!file.exists());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn move_recovery_ignores_a_personal_document_in_a_skipped_slot() {
        let root = scratch("recover-skipped");
        let (_, engine, id) = saved_album(&root).await;
        let folder = root.join("dl/album");
        let keep = engine.details(&id).await.unwrap().files.into_iter().find(|f| f.path == "a.bin").unwrap().index;
        engine.set_files(&id, vec![keep], None).await.unwrap();
        let skipped = folder.join("b.bin");
        std::fs::write(&skipped, b"personal document").unwrap();
        let mv = Move {
            torrent: engine.saved(&id).unwrap(), to: root.join("done/album"),
            files: fsmove::present(&folder, &[PathBuf::from("a.bin")]).unwrap(),
            absent: vec![PathBuf::from("b.bin")], moved: false, only_spares: false, older: vec![],
        };
        engine.remove(&id, false).await.unwrap();
        std::fs::create_dir_all(&mv.to).unwrap();
        std::fs::rename(folder.join("a.bin"), mv.to.join("a.bin")).unwrap();
        let note = move_file(&root.join("state"), &id.0);
        mv.save(&note).unwrap();
        try_again_now(&engine).await;
        assert!(!note.exists());
        assert_eq!(engine.details(&id).await.unwrap().save_path, folder.to_string_lossy());
        assert_eq!(std::fs::read(skipped).unwrap(), b"personal document");
        assert_eq!(std::fs::read(folder.join("a.bin")).unwrap(), payload());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stale_delete_confirmation_cannot_drop_another_clients_selection() {
        let root = scratch("stale-selection");
        let (_, engine, id) = saved_album(&root).await;
        engine.set_files(&id, vec![0], None).await.unwrap();
        let stale = crate::engine::FileDeletion { expected: vec![0], confirmed: vec![0] };
        engine.set_files(&id, vec![0, 1], None).await.unwrap();
        let result = engine.set_files(&id, vec![], Some(stale)).await;
        assert!(matches!(result, Err(EngineError::SelectionChanged)));
        assert!(engine.details(&id).await.unwrap().files.iter().all(|f| f.selected));
        assert_eq!(std::fs::read(root.join("dl/album/a.bin")).unwrap(), payload());
        assert_eq!(std::fs::read(root.join("dl/album/b.bin")).unwrap(), &payload()[..1_000_000]);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn deselecting_a_shared_file_keeps_the_other_torrents_copy() {
        let root = scratch("shared-deselect");
        let (_, engine, album) = saved_album(&root).await;
        let folder = root.join("dl/album");
        let shared = folder.join("a.bin");
        let bytes = create_torrent(&shared, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(bytes.to_vec()));
        req.output_dir = Some(folder);
        let other = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &other, 20).await.0, TorrentState::Seeding);
        let keep = engine.details(&album).await.unwrap().files.into_iter().find(|f| f.path == "b.bin").unwrap().index;
        let err = engine.set_files(&album, vec![keep], Some(crate::engine::FileDeletion { expected: vec![0, 1], confirmed: vec![1 - keep] })).await.unwrap_err();
        assert!(err.to_string().contains("a.bin"));
        assert_eq!(std::fs::read(shared).unwrap(), payload());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn locked_files_are_reported_even_after_the_torrent_is_removed() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("remove-locked");
        let (_, engine, id) = saved_album(&root).await;
        let locked = root.join("dl/album/b.bin");
        let guard = std::fs::OpenOptions::new().read(true).share_mode(3).open(&locked).unwrap();
        let engine = Arc::new(engine);
        let manager = crate::manager::Manager::new(engine.clone(), Arc::new(crate::library::MemoryMetaStore::default()), Default::default());
        manager.tick().await.unwrap();
        let err = crate::errors::ApiError::from(manager.remove(&id, true).await.unwrap_err());
        assert_eq!(err.code, "files_left");
        assert!(err.detail.unwrap().contains("b.bin"));
        assert!(locked.exists() && !root.join("dl/album/a.bin").exists());
        assert!(manager.snapshot().await.unwrap().is_empty());
        assert!(matches!(manager.set_category(&id, None), Err(EngineError::NotFound)));
        drop(guard);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    /// A real seeder session and our engine, talking over loopback: no internet, no DHT, no trackers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn downloads_a_torrent_from_a_loopback_peer() {
        let root = std::env::temp_dir().join(format!("drift-rqbit-test-{}", std::process::id()));
        let (seed_dir, dl_dir) = (root.join("seed"), root.join("dl"));
        std::fs::create_dir_all(&seed_dir).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();
        let data = payload();
        let file = seed_dir.join("payload.bin");
        std::fs::write(&file, &data).unwrap();

        let torrent = create_torrent(&file, CreateTorrentOptions::default(), &BlockingSpawner::new(1))
            .await
            .unwrap();
        let torrent_bytes = torrent.as_bytes().unwrap();

        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let mut seeder_opts = SessionOptions { dht: None, disable_local_service_discovery: true, ..Default::default() };
        seeder_opts.listen = Some(ListenerOptions { listen_addr: loopback, ..Default::default() });
        let seeder = Session::new_with_opts(seed_dir.clone(), seeder_opts).await.unwrap();
        seeder
            .add_torrent(
                AddTorrent::from_bytes(torrent_bytes.clone()),
                Some(AddTorrentOptions { overwrite: true, ..Default::default() }),
            )
            .await
            .unwrap();
        let seeder_addr = seeder.listen_addr().expect("seeder listens");

        let engine = RqbitEngine::new(RqbitConfig {
            output_dir: dl_dir.clone(),
            listen: Some(loopback),
            dht: false,
            upnp: false,
            persistence_dir: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent_bytes.to_vec()));
        req.peers = vec![SocketAddr::from(([127, 0, 0, 1], seeder_addr.port()))];
        let id = engine.add(req).await.unwrap();
        assert_eq!(engine.add(AddRequest::new(AddSource::Magnet(id.0.clone()))).await.unwrap(), id);

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let s = engine.list().await.unwrap().into_iter().find(|s| s.id == id).unwrap();
            if s.state == TorrentState::Seeding {
                break;
            }
            assert!(Instant::now() < deadline, "timed out, last state {:?} {}/{}", s.state, s.progress_bytes, s.total_bytes);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        assert_eq!(std::fs::read(dl_dir.join("payload.bin")).unwrap(), data);
        let d = engine.details(&id).await.unwrap();
        assert_eq!(d.files.len(), 1);
        assert!(d.files[0].selected);
        assert!(d.stats.received_data, "a download between polls must be distinguishable from restoring a seed");

        engine.pause(&id).await.unwrap();
        assert_eq!(engine.details(&id).await.unwrap().stats.state, TorrentState::Paused);
        engine.resume(&id).await.unwrap();
        engine.remove(&id, false).await.unwrap();
        assert!(engine.list().await.unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Multi-file torrent over loopback: download only one file, then widen the selection while running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn file_selection_limits_then_widens_the_download() {
        let root = std::env::temp_dir().join(format!("drift-select-test-{}", std::process::id()));
        let (seed_dir, dl_dir) = (root.join("seed"), root.join("dl"));
        let content = seed_dir.join("album");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();
        let (a, b) = (payload(), payload().into_iter().rev().collect::<Vec<u8>>());
        std::fs::write(content.join("a.bin"), &a).unwrap();
        std::fs::write(content.join("b.bin"), &b).unwrap();

        let torrent = create_torrent(&content, CreateTorrentOptions::default(), &BlockingSpawner::new(1))
            .await
            .unwrap()
            .as_bytes()
            .unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder_opts = SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }),
            ..Default::default()
        };
        let seeder = Session::new_with_opts(seed_dir.clone(), seeder_opts).await.unwrap();
        seeder
            .add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() }))
            .await
            .unwrap();
        let seeder_port = seeder.listen_addr().expect("seeder listens").port();

        let engine = RqbitEngine::new(RqbitConfig { output_dir: dl_dir.clone(), listen: Some(loopback), dht: false, upnp: false, persistence_dir: None, ..Default::default() })
            .await
            .unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.peers = vec![SocketAddr::from(([127, 0, 0, 1], seeder_port))];
        req.only_files = Some(vec![0]);
        let id = engine.add(req).await.unwrap();

        let wait_for = |what: &'static str, f: Box<dyn Fn(&TorrentDetails) -> bool + Send>| {
            let engine = &engine;
            let id = id.clone();
            async move {
                let deadline = Instant::now() + Duration::from_secs(60);
                loop {
                    let d = engine.details(&id).await.unwrap();
                    if f(&d) {
                        return d;
                    }
                    assert!(Instant::now() < deadline, "timed out waiting for: {what}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        };

        // First: only file 0 is selected and gets downloaded; file 1 stays untouched.
        let d = wait_for("file 0 complete", Box::new(|d| d.files.first().is_some_and(|f| f.progress_bytes == f.size && f.size > 0))).await;
        assert_eq!(d.files.len(), 2);
        assert!(d.files[0].selected && !d.files[1].selected, "selection should be [true, false]");
        // A piece spanning the file boundary legitimately brings in a little of file 1, never all of it.
        assert!(d.files[1].progress_bytes < d.files[1].size, "unselected file must not fully download");
        assert!(!d.save_path.is_empty());

        // Then widen the selection while the torrent is live.
        engine.set_files(&id, vec![0, 1], None).await.unwrap();
        let d = wait_for("both files complete", Box::new(|d| d.files.iter().all(|f| f.progress_bytes == f.size))).await;
        assert!(d.files.iter().all(|f| f.selected));
        assert_eq!(d.stats.state, TorrentState::Seeding);
        // Playlists and "Show in folder" rely on save_path + file path being the real file on disk.
        for f in &d.files {
            let on_disk = std::path::Path::new(&d.save_path).join(&f.path);
            assert!(on_disk.exists(), "{} is not where details say it is", on_disk.display());
        }
        // The stream reader returns the real bytes, seekable.
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut open = engine.open_file(&id, 1).await.unwrap();
        assert_eq!(open.len, b.len() as u64);
        open.reader.seek(std::io::SeekFrom::Start(1000)).await.unwrap();
        let mut buf = vec![0u8; 64];
        open.reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf, &b[1000..1064]);

        let _ = std::fs::remove_dir_all(&root);
    }


    // ---- M5: IP filter and network settings -------------------------------------------------------

    struct Seeder {
        _session: Arc<Session>,
        torrent: Vec<u8>,
        addr: SocketAddr,
    }

    /// A real seeding session on loopback; `blocklist` makes it refuse the listed addresses.
    async fn seeder(dir: &Path, blocklist: Option<&Path>) -> Seeder {
        let file = dir.join("seedme.bin");
        std::fs::write(&file, payload()).unwrap();
        let torrent = create_torrent(&file, CreateTorrentOptions::default(), &BlockingSpawner::new(1))
            .await
            .unwrap()
            .as_bytes()
            .unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let opts = SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }),
            blocklist_url: blocklist.map(file_url),
            ..Default::default()
        };
        let session = Session::new_with_opts(dir.to_path_buf(), opts).await.unwrap();
        session
            .add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() }))
            .await
            .unwrap();
        let port = session.listen_addr().expect("seeder listens").port();
        Seeder { _session: session, torrent: torrent.to_vec(), addr: SocketAddr::from(([127, 0, 0, 1], port)) }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("drift-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn engine_cfg(dl: &Path, blocklist: Option<&Path>) -> RqbitConfig {
        RqbitConfig {
            output_dir: dl.to_path_buf(),
            listen: Some(([127, 0, 0, 1], 0).into()),
            dht: false,
            blocklist_file: blocklist.map(Path::to_path_buf),
            ..Default::default()
        }
    }

    async fn download_from(engine: &RqbitEngine, s: &Seeder) -> TorrentId {
        let mut req = AddRequest::new(AddSource::FileBytes(s.torrent.clone()));
        req.peers = vec![s.addr];
        engine.add(req).await.unwrap()
    }

    async fn state_after(engine: &RqbitEngine, id: &TorrentId, secs: u64) -> (TorrentState, u64) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let t = engine.list().await.unwrap().into_iter().find(|t| &t.id == id).unwrap();
            if t.state == TorrentState::Seeding || Instant::now() >= deadline {
                return (t.state, t.progress_bytes);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Neither the list nor the .torrent files are written again at a start that changes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_start_does_not_write_the_saved_torrents_again() {
        let root = scratch("quiet-start");
        let (cfg, engine, id) = saved_album(&root).await;
        engine.shutdown().await;
        drop(engine);
        let files = [root.join("state/session.json"), root.join(format!("state/{}.torrent", id.0))];
        let written = || files.each_ref().map(|f| std::fs::metadata(f).unwrap().modified().unwrap());
        let before = written();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let engine = RqbitEngine::new(cfg).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        assert_eq!(written(), before);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Starting up must not touch the files of the torrents it restores (that made the window wait for thousands of file
    /// opens) and must not bring back a folder that was deleted while the app was closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restoring_the_torrent_list_opens_no_files() {
        let root = scratch("restore-no-files");
        let (src, dl, state) = (root.join("src"), root.join("dl"), root.join("state"));
        std::fs::create_dir_all(&state).unwrap();
        let folder = src.join("album");
        std::fs::create_dir_all(&folder).unwrap();
        for i in 0..5u8 {
            std::fs::write(folder.join(format!("f{i}.bin")), vec![i; 300]).unwrap();
        }
        let torrent = create_torrent(&folder, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let cfg = || RqbitConfig { persistence_dir: Some(state.clone()), ..engine_cfg(&dl, None) };
        let first = RqbitEngine::new(cfg()).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.paused = true;
        first.add(req).await.unwrap();
        assert!(dl.join("album").exists(), "a new add still checks the folder for a clash");
        first.shutdown().await;
        drop(first);

        std::fs::remove_dir_all(&dl).unwrap();
        let second = RqbitEngine::new(cfg()).await.unwrap();
        assert_eq!(second.list().await.unwrap().len(), 1, "the torrent came back");
        assert!(!dl.exists(), "restoring created nothing on disk");
        second.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Files deleted while the app was closed stay deleted when it starts: the torrent is checked (and found empty), but its
    /// folders are not made again and no space is reserved for it.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restoring_a_torrent_whose_files_are_gone_does_not_bring_them_back() {
        let root = scratch("restore-gone");
        let (src, dl, state) = (root.join("src"), root.join("dl"), root.join("state"));
        std::fs::create_dir_all(&state).unwrap();
        let folder = src.join("album");
        std::fs::create_dir_all(&folder).unwrap();
        for i in 0..3u8 {
            std::fs::write(folder.join(format!("f{i}.bin")), vec![i; 300_000]).unwrap();
        }
        let torrent = create_torrent(&folder, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let cfg = || RqbitConfig { persistence_dir: Some(state.clone()), ..engine_cfg(&dl, None) };
        let first = RqbitEngine::new(cfg()).await.unwrap();
        let id = first.add(AddRequest::new(AddSource::FileBytes(torrent.to_vec()))).await.unwrap();
        assert!(dl.join("album").exists(), "a new add still checks the folder for a clash");
        first.shutdown().await;
        drop(first);

        std::fs::remove_dir_all(&dl).unwrap();
        let second = RqbitEngine::new(cfg()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while second.list().await.unwrap().iter().any(|t| t.id == id && t.state == TorrentState::Checking) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(second.list().await.unwrap().len(), 1, "the torrent came back");
        assert!(!dl.exists(), "checking the torrent made nothing on disk");
        second.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A damaged file is found by a recheck (progress drops, good pieces stay); a repaired one checks out clean.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn recheck_finds_damage_and_clears_a_repaired_file() {
        let root = scratch("recheck");
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        std::fs::create_dir_all(&seed_dir).unwrap();
        std::fs::create_dir_all(&dl).unwrap();
        let sd = seeder(&seed_dir, None).await;
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let id = download_from(&engine, &sd).await;
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        let original = payload();
        let sd_len = || original.len() as u64;

        // Pause so the files are closed, then damage the middle of the file without changing its size.
        engine.pause(&id).await.unwrap();
        let file = dl.join("seedme.bin");
        let mut bad = std::fs::read(&file).unwrap();
        let mid = bad.len() / 2;
        bad[mid..mid + 64].fill(0xAA);
        std::fs::write(&file, &bad).unwrap();

        engine.recheck(&id).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let found = loop {
            let t = engine.list().await.unwrap().into_iter().find(|t| t.id == id).unwrap();
            // While the check runs a paused torrent also reads as Paused with no progress, so wait for real numbers.
            if t.state == TorrentState::Paused && t.progress_bytes > 0 && t.progress_bytes < t.total_bytes {
                break t.progress_bytes;
            }
            assert!(Instant::now() < deadline, "recheck never reported the damage, last {:?} {}/{}", t.state, t.progress_bytes, t.total_bytes);
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(found > 0 && found < sd_len(), "undamaged pieces are kept, the damaged one is not");

        // Put the good bytes back (a repair): the next check finds everything and the torrent seeds again.
        std::fs::write(&file, &original).unwrap();
        engine.recheck(&id).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let t = engine.list().await.unwrap().into_iter().find(|t| t.id == id).unwrap();
            if t.state == TorrentState::Paused && t.progress_bytes == t.total_bytes {
                break;
            }
            assert!(Instant::now() < deadline, "the repaired file never checked out clean");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        engine.resume(&id).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Four files in two folders, two picked: only those come down; a deleted picked file is fetched again after a
    /// recheck, and the files that were never picked stay absent throughout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_picked_files_download_and_a_recheck_refetches_a_deleted_one_but_not_the_skipped() {
        let root = scratch("pick-recheck");
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        let content = seed_dir.join("pack");
        std::fs::create_dir_all(content.join("docs")).unwrap();
        std::fs::create_dir_all(content.join("media")).unwrap();
        std::fs::create_dir_all(&dl).unwrap();
        // Each file is a whole number of 64 KiB pieces, so no piece straddles two files and "skipped" means untouched.
        let body = |salt: u8| -> Vec<u8> { (0..256 * 1024u32).map(|i| (i.wrapping_mul(31) >> 3) as u8 ^ salt).collect() };
        let names = ["docs/a.bin", "docs/b.bin", "media/c.bin", "media/d.bin"];
        for (n, name) in names.iter().enumerate() {
            std::fs::write(content.join(name), body(n as u8 + 1)).unwrap();
        }
        let torrent = create_torrent(&content, CreateTorrentOptions { piece_length: Some(64 * 1024), ..Default::default() }, &BlockingSpawner::new(1))
            .await
            .unwrap()
            .as_bytes()
            .unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder_opts = SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }),
            ..Default::default()
        };
        let seeder = Session::new_with_opts(seed_dir.clone(), seeder_opts).await.unwrap();
        seeder
            .add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() }))
            .await
            .unwrap();
        let seeder_port = seeder.listen_addr().expect("seeder listens").port();
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();

        // Pick a.bin (docs) and c.bin (media); skip b.bin and d.bin.
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.peers = vec![SocketAddr::from(([127, 0, 0, 1], seeder_port))];
        req.only_files = Some(vec![0, 2]);
        let id = engine.add(req).await.unwrap();

        let wait = |what: &'static str, f: Box<dyn Fn(&TorrentDetails) -> bool + Send>| {
            let engine = &engine;
            let id = id.clone();
            async move {
                let deadline = Instant::now() + Duration::from_secs(60);
                loop {
                    let d = engine.details(&id).await.unwrap();
                    if f(&d) {
                        return d;
                    }
                    assert!(Instant::now() < deadline, "timed out waiting for: {what}; files: {:?}", d.files.iter().map(|f| (f.path.clone(), f.selected, f.progress_bytes)).collect::<Vec<_>>());
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        };
        let full = |f: &FileDetails| f.progress_bytes == f.size && f.size > 0;
        let picked = [0usize, 2];

        // 1) the picked files complete and are on disk with the right bytes
        let d = wait("picked files complete", Box::new(move |d| picked.iter().all(|&i| d.files.get(i).is_some_and(full)))).await;
        assert_eq!(d.files.len(), 4);
        for (i, f) in d.files.iter().enumerate() {
            assert_eq!(f.path.replace('\\', "/"), names[i].to_string(), "file order");
            assert_eq!(f.selected, picked.contains(&i));
        }
        let on_disk = |i: usize| dl.join("pack").join(names[i]);
        // What is physically in the download folder: every file with its size, how many bytes are non-zero, and
        // whether the name is there at all.
        let dump = |stage: &str| {
            println!("--- {stage} ---");
            for (i, n) in names.iter().enumerate() {
                match std::fs::read(on_disk(i)) {
                    Ok(b) => println!("  {n:<12} on disk, size {:>7}, non-zero bytes {:>7}, matches original: {}", b.len(), b.iter().filter(|&&x| x != 0).count(), b == body(i as u8 + 1)),
                    Err(_) => println!("  {n:<12} NOT on disk"),
                }
            }
        };
        for &i in &picked {
            assert_eq!(std::fs::read(on_disk(i)).unwrap(), body(i as u8 + 1), "{} content", names[i]);
        }
        // 2) the skipped files got nothing: no progress, and no data on disk
        let skipped_untouched = |dd: &TorrentDetails| {
            for i in [1usize, 3] {
                assert_eq!(dd.files[i].progress_bytes, 0, "{} must not download", names[i]);
                let p = on_disk(i);
                assert!(!p.exists() || std::fs::read(&p).unwrap().iter().all(|&b| b == 0), "{} has data on disk", p.display());
            }
        };
        skipped_untouched(&d);
        dump("1. after first download (picked: a.bin, c.bin)");
        let seeding_state = engine.details(&id).await.unwrap().stats.state;
        println!("after first download: state {seeding_state:?}, skipped on disk: {:?}", [1usize, 3].map(|i| on_disk(i).exists()));

        // Delete one picked file (c.bin), pause so the files are closed, and recheck.
        engine.pause(&id).await.unwrap();
        dump("2. before delete");
        std::fs::remove_file(on_disk(2)).unwrap();
        dump("3. after deleting c.bin, before recheck");
        engine.recheck(&id).await.unwrap();
        let d = wait("recheck sees c.bin missing", Box::new(|d| d.files.get(2).is_some_and(|f| f.progress_bytes == 0) && d.files.first().is_some_and(full))).await;
        dump("4. after recheck, paused");
        assert!(!on_disk(2).exists() || std::fs::metadata(on_disk(2)).unwrap().len() == 0 || d.files[2].progress_bytes == 0);
        assert!(d.files[0].selected && !d.files[1].selected && d.files[2].selected && !d.files[3].selected, "selection survives the recheck");

        // 3) resume: the deleted file comes back whole; 4) the skipped ones are still not downloaded
        engine.resume(&id).await.unwrap();
        // A recheck re-adds the torrent and, with no DHT or tracker on loopback, nothing tells it where a seeder is
        // (a real swarm finds peers again by itself), so a second seeder dials the downloader instead.
        let dl_port = engine.network_status().await.unwrap().listen_port.expect("downloader listens");
        let dialer_opts = SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() };
        let dialer = Session::new_with_opts(seed_dir.clone(), dialer_opts).await.unwrap();
        dialer
            .add_torrent(
                AddTorrent::from_bytes(torrent.clone()),
                Some(AddTorrentOptions { overwrite: true, initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], dl_port))]), ..Default::default() }),
            )
            .await
            .unwrap();
        let d = wait("c.bin downloaded again", Box::new(|d| d.files.get(2).is_some_and(full) && d.files.first().is_some_and(full))).await;
        assert_eq!(std::fs::read(on_disk(2)).unwrap(), body(3), "c.bin is back, byte for byte");
        assert_eq!(std::fs::read(on_disk(0)).unwrap(), body(1));
        skipped_untouched(&d);
        assert!(d.files[0].selected && !d.files[1].selected && d.files[2].selected && !d.files[3].selected);
        dump("5. after resume and re-download");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Skipped file sandwiched between two picked ones, with sizes that don't line up with the pieces: the pieces on
    /// the boundaries carry a little of the skipped file. It gets its full length but must not take that space on disk.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_skipped_file_next_to_a_picked_one_takes_almost_no_disk() {
        let root = scratch("edge");
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        let content = seed_dir.join("pack");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::create_dir_all(&dl).unwrap();
        let sizes = [100_000usize, 3_000_000, 100_000];
        let names = ["a.bin", "b.bin", "c.bin"];
        for (i, (n, sz)) in names.iter().zip(sizes).enumerate() {
            std::fs::write(content.join(n), (0..sz).map(|k| ((k * 31) >> 3) as u8 ^ (i as u8 + 1)).collect::<Vec<u8>>()).unwrap();
        }
        let torrent = create_torrent(&content, CreateTorrentOptions { piece_length: Some(64 * 1024), ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder = Session::new_with_opts(
            seed_dir.clone(),
            SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() },
        )
        .await
        .unwrap();
        seeder.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() })).await.unwrap();
        let port = seeder.listen_addr().expect("seeder listens").port();
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.peers = vec![SocketAddr::from(([127, 0, 0, 1], port))];
        req.only_files = Some(vec![0, 2]);
        let id = engine.add(req).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let d = engine.details(&id).await.unwrap();
            if d.files[0].progress_bytes == d.files[0].size && d.files[2].progress_bytes == d.files[2].size {
                break;
            }
            assert!(Instant::now() < deadline, "timed out");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let d = engine.details(&id).await.unwrap();
        for (i, n) in names.iter().enumerate() {
            let p = dl.join("pack").join(n);
            match std::fs::read(&p) {
                Ok(b) => println!("{n}: app progress {:>8}, on disk size {:>8} (torrent size {:>8}), non-zero bytes {:>8}", d.files[i].progress_bytes, b.len(), sizes[i], b.iter().filter(|&&x| x != 0).count()),
                Err(_) => println!("{n}: app progress {:>8}, NOT on disk", d.files[i].progress_bytes),
            }
        }
        // The skipped file is not in the folder at all: the few hundred KB it shares with its neighbours are in one small
        // hidden file, and picking the file later makes it, whole and byte for byte.
        let skipped = dl.join("pack").join("b.bin");
        assert!(d.files[1].progress_bytes < 200_000);
        assert!(!skipped.exists(), "the skipped file must not exist");
        let hash = librqbit::dht::Id20::from_str(&id.0).unwrap();
        #[cfg(windows)]
        {
            let store = dl.join("pack").join(format!(".drift-skipped-{}", &hash.as_string()[..12]));
            let len = std::fs::metadata(&store).expect("the edge bytes are kept in a hidden file").len();
            println!("hidden file: {len} bytes for {} bytes of data", d.files[1].progress_bytes);
            assert!(len < 200_000 && len >= d.files[1].progress_bytes, "{len}");
            use std::os::windows::fs::MetadataExt;
            assert!(std::fs::metadata(&store).unwrap().file_attributes() & 0x2 != 0, "and it is hidden");
        }
        let _ = hash;

        // After a check (what a restart does) the picked files still verify with no seeder around: the pieces they share
        // with the skipped file are read back from the hidden file.
        engine.recheck(&id).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(d) = engine.details(&id).await {
                if d.files.len() == 3 && d.files[0].progress_bytes == d.files[0].size && d.files[2].progress_bytes == d.files[2].size {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "the picked files did not verify from the hidden file");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!skipped.exists(), "still no skipped file after the check");

        // A running torrent answers for the pieces it shares with the skipped file from the hidden file, strictly: another
        // client that wants only a.bin (whose last piece includes the start of b.bin) gets it, byte for byte.
        {
            let leech_dir = root.join("leech");
            std::fs::create_dir_all(&leech_dir).unwrap();
            let our_port = engine.network_status().await.unwrap().listen_port.expect("downloader listens");
            let leech = Session::new_with_opts(leech_dir.clone(), SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() }).await.unwrap();
            let opts = AddTorrentOptions { overwrite: true, only_files: Some(vec![0]), initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], our_port))]), ..Default::default() };
            leech.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(opts)).await.unwrap();
            let a_data: Vec<u8> = (0..sizes[0]).map(|k| ((k * 31) >> 3) as u8 ^ 1).collect();
            let got = leech_dir.join("pack").join("a.bin");
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if std::fs::read(&got).is_ok_and(|b| b == a_data) {
                    break;
                }
                assert!(Instant::now() < deadline, "the other client never got a.bin from us");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            leech.stop().await;
        }

        engine.set_files(&id, vec![0, 1, 2], None).await.unwrap();
        // The check forgot the peers; a second seeder dials in so the rest of the file can come.
        let dl_port = engine.network_status().await.unwrap().listen_port.expect("downloader listens");
        let dialer = Session::new_with_opts(seed_dir.clone(), SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() }).await.unwrap();
        dialer
            .add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], dl_port))]), ..Default::default() }))
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let d = engine.details(&id).await.unwrap();
            if d.files.iter().all(|f| f.progress_bytes == f.size) {
                break;
            }
            assert!(Instant::now() < deadline, "the picked file never completed");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        for (i, n) in names.iter().enumerate() {
            let expect: Vec<u8> = (0..sizes[i]).map(|k| ((k * 31) >> 3) as u8 ^ (i as u8 + 1)).collect();
            assert_eq!(std::fs::read(dl.join("pack").join(n)).unwrap(), expect, "{n} is byte for byte what was shared");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Downloads a 768 KiB torrent from a seeder over loopback with the given overall and per-torrent limits (bytes
    /// per second) and says how long the transfer took.
    async fn timed_download(name: &str, overall: Option<u32>, own: Option<u32>, live: Option<Limits>) -> Duration {
        let root = scratch(name);
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        std::fs::create_dir_all(&seed_dir).unwrap();
        std::fs::create_dir_all(&dl).unwrap();
        let file = seed_dir.join("limited.bin");
        std::fs::write(&file, payload().into_iter().take(768 * 1024).collect::<Vec<u8>>()).unwrap();
        let torrent = create_torrent(&file, CreateTorrentOptions { piece_length: Some(64 * 1024), ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder_opts = |l: SocketAddr| SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: l, ..Default::default() }), ..Default::default() };
        let seeder = Session::new_with_opts(seed_dir.clone(), seeder_opts(loopback)).await.unwrap();
        seeder.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() })).await.unwrap();

        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        engine.set_limits(Limits { down_bps: overall, up_bps: None }).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.paused = true;
        let id = engine.add(req).await.unwrap();
        if own.is_some() {
            engine.set_torrent_limits(&id, Limits { down_bps: own, up_bps: None }).await.unwrap();
        }
        // It was added without knowing any peer; a second seeder dials in.
        let port = engine.network_status().await.unwrap().listen_port.expect("downloader listens");
        let dialer = Session::new_with_opts(seed_dir.clone(), seeder_opts(loopback)).await.unwrap();
        dialer
            .add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], port))]), ..Default::default() }))
            .await
            .unwrap();
        let started = Instant::now();
        engine.resume(&id).await.unwrap();
        if let Some(live) = live {
            // Only a running torrent takes a live cap: wait until it has started and has some of the data.
            let deadline = Instant::now() + Duration::from_secs(60);
            while engine.handle(&id).unwrap().live().is_none_or(|_| stats_of(&engine.handle(&id).unwrap()).progress_bytes == 0) {
                assert!(Instant::now() < deadline, "{name} never started downloading");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            engine.set_live_limits(&id, live).await.unwrap();
        }
        assert_eq!(state_after(&engine, &id, 90).await.0, TorrentState::Seeding, "{name} never finished");
        let took = started.elapsed();
        let _ = std::fs::remove_dir_all(&root);
        took
    }

    /// A torrent's own limit slows that torrent, and the overall limit wins when it is the lower one: 20 MB/s for the
    /// torrent under a 128 KB/s overall limit still goes at 128 KB/s. A cap changed on a running torrent (bandwidth
    /// priority) takes effect at once: a torrent started at 32 KB/s
    /// (about 24 s for 768 KiB) and lifted while running is quick. One test, run one after another: these loopback
    /// downloads interfere when run in parallel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_limit_slows_it_and_the_overall_limit_still_wins_when_lower() {
        let free = timed_download("lim-free", None, None, None).await;
        let own = timed_download("lim-own", None, Some(128 * 1024), None).await;
        let overall_wins = timed_download("lim-overall", Some(128 * 1024), Some(20 * 1024 * 1024), None).await;
        let lifted = timed_download("lim-live", None, Some(32 * 1024), Some(Limits::default())).await;
        println!("unlimited {free:?}, own 128 KB/s {own:?}, overall 128 KB/s with own 20 MB/s {overall_wins:?}, 32 KB/s lifted live {lifted:?}");
        assert!(free < Duration::from_secs(3), "unlimited should be quick, took {free:?}");
        assert!(own >= Duration::from_millis(3500), "128 KB/s on the torrent should take about 5 s for 768 KiB, took {own:?}");
        assert!(overall_wins >= Duration::from_millis(3500), "the overall 128 KB/s must hold even though the torrent allows 20 MB/s, took {overall_wins:?}");
        assert!(lifted < Duration::from_secs(8), "the cap lifted while running should finish well before the 24 s of 32 KB/s, took {lifted:?}");
    }

    /// Unticking a file that already has data, and choosing to delete it: the file is gone from disk, the neighbours that
    /// shared a download piece with it are repaired by the check that follows, and the rest keeps its data.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unticking_a_file_with_delete_removes_it_and_repairs_its_neighbours() {
        use crate::library::MemoryMetaStore;
        use crate::manager::Manager;
        let root = scratch("untick");
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        let content = seed_dir.join("pack");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::create_dir_all(&dl).unwrap();
        let sizes = [100_000usize, 3_000_000, 100_000];
        let names = ["a.bin", "b.bin", "c.bin"];
        let data: Vec<Vec<u8>> = sizes.iter().enumerate().map(|(i, &sz)| (0..sz).map(|k| ((k * 31) >> 3) as u8 ^ (i as u8 + 1)).collect()).collect();
        for (n, d) in names.iter().zip(&data) {
            std::fs::write(content.join(n), d).unwrap();
        }
        let torrent = create_torrent(&content, CreateTorrentOptions { piece_length: Some(64 * 1024), ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder = Session::new_with_opts(
            seed_dir.clone(),
            SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() },
        )
        .await
        .unwrap();
        seeder.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() })).await.unwrap();
        let port = seeder.listen_addr().expect("seeder listens").port();

        let engine = Arc::new(RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap());
        let settings = Arc::new(Mutex::new(crate::settings::Settings::default()));
        let manager = Manager::new(engine.clone(), Arc::new(MemoryMetaStore::default()), settings);
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.peers = vec![SocketAddr::from(([127, 0, 0, 1], port))];
        let id = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        let folder = dl.join("pack");
        assert!(folder.join("b.bin").exists());

        manager.set_files(&id, vec![0, 2], Some(crate::engine::FileDeletion { expected: vec![0, 1, 2], confirmed: vec![1] })).await.unwrap();
        // The check adds the torrent again and, with no tracker or DHT on loopback, nothing says where a seeder is
        // (a real swarm finds peers by itself), so a second seeder dials in.
        let dl_port = engine.network_status().await.unwrap().listen_port.expect("downloader listens");
        let dialer = Session::new_with_opts(seed_dir.clone(), SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() }).await.unwrap();
        dialer
            .add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], dl_port))]), ..Default::default() }))
            .await
            .unwrap();
        // The check runs in the background; wait until the two kept files are whole again.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(d) = engine.details(&id).await {
                if d.files.len() == 3 && d.files[0].progress_bytes == d.files[0].size && d.files[2].progress_bytes == d.files[2].size && d.files[1].progress_bytes < d.files[1].size {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "the kept files did not come back whole");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(std::fs::read(folder.join("a.bin")).unwrap(), data[0], "a.bin is intact");
        assert_eq!(std::fs::read(folder.join("c.bin")).unwrap(), data[2], "c.bin is intact");
        // The deleted file may be back as a few pieces that it shares with its neighbours, but not as the whole file.
        let left = std::fs::metadata(folder.join("b.bin")).map(|m| allocated(&folder.join("b.bin"), m.len())).unwrap_or(0);
        assert!(left < 600_000, "the deleted file did not come back ({left} bytes on disk)");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bytes a file really takes on disk (a sparse file takes less than its length).
    #[cfg(windows)]
    fn allocated(p: &Path, _len: u64) -> u64 {
        crate::fsmove::sparse::allocated_bytes(p)
    }
    #[cfg(not(windows))]
    fn allocated(_p: &Path, len: u64) -> u64 {
        len
    }

    /// A sparse stub left by an older Drift for a file that was not picked: the first time the torrent is opened its few real
    /// bytes move to the hidden file and the stub is deleted, and the picked files around it still check out.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_old_sparse_stub_of_a_skipped_file_is_replaced_by_the_hidden_file() {
        use std::io::{Seek, SeekFrom, Write};
        let root = scratch("stub");
        let dl = root.join("dl");
        let folder = dl.join("pack");
        std::fs::create_dir_all(&folder).unwrap();
        let sizes = [100_000usize, 3_000_000, 100_000];
        let names = ["a.bin", "b.bin", "c.bin"];
        let data: Vec<Vec<u8>> = sizes.iter().enumerate().map(|(i, &sz)| (0..sz).map(|k| ((k * 31) >> 3) as u8 ^ (i as u8 + 1)).collect()).collect();
        // The torrent is made from a copy of the data elsewhere.
        let src = root.join("src").join("pack");
        std::fs::create_dir_all(&src).unwrap();
        for (n, d) in names.iter().zip(&data) {
            std::fs::write(src.join(n), d).unwrap();
        }
        let torrent = create_torrent(&src, CreateTorrentOptions { piece_length: Some(64 * 1024), ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        // What an older Drift left: the picked files whole, and for the skipped one a sparse file at full length that holds
        // only the bytes that share a piece with them (its first 31072 and last 19808 bytes).
        std::fs::write(folder.join("a.bin"), &data[0]).unwrap();
        std::fs::write(folder.join("c.bin"), &data[2]).unwrap();
        {
            let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(folder.join("b.bin")).unwrap();
            crate::fsmove::sparse::mark_sparse(&f).unwrap();
            f.set_len(3_000_000).unwrap();
            f.write_all(&data[1][..31072]).unwrap();
            f.seek(SeekFrom::Start(2_980_192)).unwrap();
            f.write_all(&data[1][2_980_192..]).unwrap();
        }
        assert!(crate::fsmove::sparse::allocated_bytes(&folder.join("b.bin")) < 1_000_000);

        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let opts = AddTorrentOptions { overwrite: true, only_files: Some(vec![0, 2]), output_folder: Some(folder.to_string_lossy().into_owned()), ..Default::default() };
        let r = engine.session().add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(opts)).await.unwrap();
        let AddTorrentResponse::Added(_, h) = r else { panic!("not added") };
        let id = id_of(&h);

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(d) = engine.details(&id).await {
                if d.files.len() == 3 && d.files[0].progress_bytes == d.files[0].size && d.files[2].progress_bytes == d.files[2].size {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "the picked files did not check out from the stub's bytes");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!folder.join("b.bin").exists(), "the stub is gone");
        let store = std::fs::read_dir(&folder).unwrap().filter_map(|e| e.ok()).find(|e| e.file_name().to_string_lossy().starts_with(".drift-skipped-")).expect("the hidden file");
        let store_len = std::fs::metadata(store.path()).unwrap().len();
        assert!(store_len > 40_000 && store_len < 200_000, "the hidden file is {store_len} bytes");

        // And it holds up across a check: nothing is read from the stub any more.
        engine.recheck(&id).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(d) = engine.details(&id).await {
                if d.files.len() == 3 && d.files[0].progress_bytes == d.files[0].size && d.files[2].progress_bytes == d.files[2].size {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "the picked files did not verify after a check");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!folder.join("b.bin").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Adding a torrent whose file is already in the folder is refused, and the file is left alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn adding_a_torrent_onto_an_existing_file_is_refused_and_leaves_it_alone() {
        let root = scratch("clash");
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        for d in [&seed_dir, &dl] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sd = seeder(&seed_dir, None).await;
        std::fs::write(dl.join("seedme.bin"), b"my own data").unwrap();
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(sd.torrent.clone()));
        req.peers = vec![sd.addr];
        // Also after the torrent has been here with files of its own.
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("seedme.bin"), payload()).unwrap();
        let mut own = AddRequest::new(AddSource::FileBytes(sd.torrent.clone()));
        own.output_dir = Some(other);
        for _ in 0..2 {
            let e = engine.add(req.clone()).await.expect_err("a foreign file").to_string();
            assert!(e.contains(crate::engine::TAKEN) && e.contains("seedme.bin"), "{e}");
            assert_eq!(std::fs::read(dl.join("seedme.bin")).unwrap(), b"my own data");
            assert_eq!(engine.list().await.unwrap().len(), 0);
            let id = engine.add(own.clone()).await.unwrap();
            engine.remove(&id, false).await.unwrap();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Files that are the torrent's own, whole or in part, are checked and used; only what is missing is fetched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn adding_a_torrent_whose_files_are_there_goes_on_from_them() {
        let root = scratch("own-files");
        let (seed_dir, whole, part) = (root.join("seed"), root.join("whole"), root.join("part"));
        for d in [&seed_dir, &whole, &part] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sd = seeder(&seed_dir, None).await;
        let engine = RqbitEngine::new(engine_cfg(&whole, None)).await.unwrap();
        std::fs::write(whole.join("seedme.bin"), payload()).unwrap();
        // Nobody to download from: what is there has to be enough.
        let id = engine.add(AddRequest::new(AddSource::FileBytes(sd.torrent.clone()))).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await, (TorrentState::Seeding, payload().len() as u64));
        engine.remove(&id, false).await.unwrap();
        assert_eq!(std::fs::read(whole.join("seedme.bin")).unwrap(), payload());

        // An interrupted download: the file stops in the second of its two pieces.
        std::fs::write(part.join("seedme.bin"), &payload()[..2_500_000]).unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(sd.torrent.clone()));
        (req.output_dir, req.paused, req.peers) = (Some(part.clone()), true, vec![sd.addr]);
        let id = engine.add(req).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while engine.list().await.unwrap()[0].progress_bytes < 2 << 20 {
            assert!(Instant::now() < deadline, "what is there is not counted: {:?}", engine.list().await.unwrap());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        engine.resume(&id).await.unwrap();
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        assert_eq!(std::fs::read(part.join("seedme.bin")).unwrap(), payload());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file that is there although it isn't picked stays, even an empty one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn files_that_are_there_but_not_picked_stay() {
        let root = scratch("own-unpicked");
        let (cfg, engine, id) = saved_album(&root).await;
        engine.remove(&id, false).await.unwrap();
        let album = root.join("dl/album");
        // (librqbit makes a torrent without its last hash when an empty file comes last.)
        std::fs::write(album.join("0.txt"), b"").unwrap();
        let torrent = create_torrent(&album, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.only_files = Some(vec![engine.inspect(req.source.clone()).await.unwrap().files.iter().find(|f| f.path == "a.bin").unwrap().index]);
        let id = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        let all_there = || {
            assert_eq!(std::fs::read(album.join("a.bin")).unwrap(), payload());
            assert_eq!(std::fs::read(album.join("b.bin")).unwrap(), &payload()[..1_000_000]);
            assert!(album.join("0.txt").exists());
        };
        all_there();
        engine.shutdown().await;
        drop(engine);
        let again = RqbitEngine::new(cfg).await.unwrap();
        assert_eq!(state_after(&again, &id, 30).await.0, TorrentState::Seeding);
        again.recheck(&id).await.unwrap();
        assert_eq!(state_after(&again, &id, 30).await.0, TorrentState::Seeding);
        all_there();
        again.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The user's file got longer while Drift was closed: starting the torrent does not cut it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_that_is_longer_than_the_torrents_is_not_cut() {
        let root = scratch("longer");
        let (cfg, engine, id) = saved_album(&root).await;
        engine.shutdown().await;
        drop(engine);
        let a = root.join("dl/album/a.bin");
        let mut longer = payload();
        longer.extend(b"added by the user");
        std::fs::write(&a, &longer).unwrap();
        let engine = RqbitEngine::new(cfg).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        assert_eq!(std::fs::read(&a).unwrap().len(), longer.len());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Windows will not start a program that something else has open for writing (its icon is lost too). Opening a file
    /// the way it does, allowing others only to read, fails while any handle with write access is open.
    #[cfg(windows)]
    fn can_be_run(p: &Path) -> bool {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARE_READ_DELETE: u32 = 1 | 4;
        std::fs::OpenOptions::new().read(true).share_mode(SHARE_READ_DELETE).open(p).is_ok()
    }

    /// A downloaded file must not stay open for writing: not once the data is in, and not while the torrent is paused.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn downloaded_files_are_not_left_open_for_writing_so_they_can_be_run() {
        let root = scratch("runnable");
        let (seed_dir, dl) = (root.join("seed"), root.join("dl"));
        for d in [&seed_dir, &dl] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sd = seeder(&seed_dir, None).await;
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let id = download_from(&engine, &sd).await;
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        let file = dl.join("seedme.bin");
        assert_eq!(std::fs::read(&file).unwrap(), payload(), "the data is all there");

        // While data is arriving the file is open for writing; a moment after the last write it is not.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert!(can_be_run(&file), "a finished, seeding file is open only for reading");
        // The check itself works: a handle with write access makes it fail.
        let held = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        assert!(!can_be_run(&file));
        drop(held);
        assert!(can_be_run(&file));

        // Paused: nothing is held at all, and starting again brings the torrent back without a new write handle.
        engine.pause(&id).await.unwrap();
        assert!(can_be_run(&file), "a paused torrent holds no write handle");
        engine.resume(&id).await.unwrap();
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert!(can_be_run(&file), "and a resumed one doesn't either");
        assert_eq!(std::fs::read(&file).unwrap(), payload());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Changing a torrent's limit must not throw away what the engine knows about which pieces are done (without that record
    /// the whole torrent is hashed again).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn changing_a_torrent_limit_keeps_the_record_of_finished_pieces() {
        let root = scratch("limit-resume");
        let (seed_dir, dl, state) = (root.join("seed"), root.join("dl"), root.join("state"));
        for d in [&seed_dir, &dl, &state] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sd = seeder(&seed_dir, None).await;
        let engine = RqbitEngine::new(RqbitConfig { persistence_dir: Some(state.clone()), ..engine_cfg(&dl, None) }).await.unwrap();
        let id = download_from(&engine, &sd).await;
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        let record = state.join(format!("{}.bitv", id.0));
        assert!(record.exists(), "the record of finished pieces is there before the change");

        engine.set_torrent_limits(&id, Limits { down_bps: Some(1 << 20), up_bps: Some(1 << 20) }).await.unwrap();
        assert!(record.exists(), "and still there after it");
        assert!(std::fs::metadata(&record).unwrap().len() > 0);
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding, "the torrent carries on seeding");
        // The same limits again are a no-op; clearing them works too.
        engine.set_torrent_limits(&id, Limits { down_bps: Some(1 << 20), up_bps: Some(1 << 20) }).await.unwrap();
        engine.set_torrent_limits(&id, Limits::default()).await.unwrap();
        assert!(record.exists());
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Moving a finished torrent: files change folder, the torrent is checked there and is seeding again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relocate_moves_the_files_and_the_torrent_follows() {
        let root = scratch("relocate");
        let (seed_dir, dl, dest) = (root.join("seed"), root.join("dl"), root.join("done"));
        for d in [&seed_dir, &dl, &dest] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sd = seeder(&seed_dir, None).await;
        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let id = download_from(&engine, &sd).await;
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);

        engine.relocate(&id, &dest).await.unwrap();
        assert!(dest.join("seedme.bin").exists() && !dl.join("seedme.bin").exists());
        assert_eq!(std::fs::read(dest.join("seedme.bin")).unwrap(), payload());
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding, "checked at the new place and seeding");
        assert_eq!(Path::new(&engine.details(&id).await.unwrap().save_path), dest);

        // A file already in the way stops the move and the torrent stays where it was.
        let back = root.join("elsewhere");
        std::fs::create_dir_all(&back).unwrap();
        std::fs::write(back.join("seedme.bin"), b"someone else's").unwrap();
        assert!(engine.relocate(&id, &back).await.is_err());
        assert!(dest.join("seedme.bin").exists());
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        assert_eq!(Path::new(&engine.details(&id).await.unwrap().save_path), dest);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two complete files in `<root>/dl/album`, managed by an engine that saves its list in `<root>/state`.
    #[cfg(windows)]
    async fn saved_album(root: &Path) -> (RqbitConfig, RqbitEngine, TorrentId) {
        let album = root.join("dl/album");
        std::fs::create_dir_all(&album).unwrap();
        std::fs::write(album.join("a.bin"), payload()).unwrap();
        std::fs::write(album.join("b.bin"), &payload()[..1_000_000]).unwrap();
        let torrent = create_torrent(&album, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let cfg = RqbitConfig { persistence_dir: Some(root.join("state")), ..engine_cfg(&root.join("dl"), None) };
        let engine = RqbitEngine::new(cfg.clone()).await.unwrap();
        let opts = AddTorrentOptions { overwrite: true, output_folder: Some(album.to_string_lossy().into_owned()), ..Default::default() };
        let id = id_of(&engine.session().add_torrent(AddTorrent::from_bytes(torrent), Some(opts)).await.unwrap().into_handle().unwrap());
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        (cfg, engine, id)
    }

    /// The saved torrent list, held the way a virus scanner can hold it: nobody can read, write or replace it.
    #[cfg(windows)]
    fn hold_list(root: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(0).open(root.join("state/session.json")).unwrap()
    }

    /// Has `list` finish the moves it can, without the wait between two tries.
    #[cfg(windows)]
    async fn try_again_now(engine: &RqbitEngine) {
        for _ in 0..100 {
            engine.finish_later(Duration::ZERO);
            engine.list().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The torrent is in the list, complete, in `folder`, with both files whole; and saved exactly once.
    #[cfg(windows)]
    async fn assert_album_in(engine: &RqbitEngine, id: &TorrentId, root: &Path, folder: &Path) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !engine.list().await.unwrap().iter().any(|t| &t.id == id && t.state == TorrentState::Seeding && t.progress_bytes == t.total_bytes) {
            assert!(Instant::now() < deadline, "the torrent did not come back: {:?}", engine.list().await.unwrap());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(Path::new(&engine.details(id).await.unwrap().save_path), folder);
        assert_eq!(std::fs::read(folder.join("a.bin")).unwrap(), payload());
        assert_eq!(std::fs::read(folder.join("b.bin")).unwrap(), &payload()[..1_000_000]);
        let list = std::fs::read_to_string(root.join("state/session.json")).unwrap();
        assert_eq!(list.matches(&id.0).count(), 1, "saved once: {list}");
        assert_eq!(std::fs::read_dir(root.join("state/moves")).map_or(0, |d| d.count()), 0, "nothing is left to finish");
    }

    /// Changing limits and checking again never take the torrent out of the engine, so a list that can't be saved at that
    /// moment loses nothing.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn limits_and_recheck_keep_the_torrent_when_the_list_cannot_be_saved() {
        let root = scratch("held-recheck");
        let (_, engine, id) = saved_album(&root).await;
        let before = engine.handle(&id).unwrap();
        let held = hold_list(&root);
        engine.set_torrent_limits(&id, Limits { down_bps: Some(1 << 20), up_bps: Some(1 << 21) }).await.unwrap();
        assert_eq!(before.live().expect("still running").ratelimits().get_upload_bps().map(|n| n.get()), Some(1 << 21), "in force at once");
        engine.recheck(&id).await.unwrap();
        if let Err(e) = engine.recheck(&id).await {
            assert!(e.to_string().contains("initializing torrent"), "one check at a time: {e}");
        }
        assert_eq!(engine.list().await.unwrap().len(), 1);
        drop(held);
        assert_album_in(&engine, &id, &root, &root.join("dl/album")).await;
        assert!(Arc::ptr_eq(&before, &engine.handle(&id).unwrap()));
        assert_eq!(before.live().unwrap().ratelimits().get_upload_bps().map(|n| n.get()), Some(1 << 21), "and kept over a restart of the torrent");
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The files moved, but the torrent can't be saved at its new place: it comes back by itself when it can.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_move_while_the_list_is_locked_ends_with_the_torrent_at_the_new_place() {
        let root = scratch("held-move");
        let (cfg, engine, id) = saved_album(&root).await;
        let dest = root.join("done");
        // The hidden file of the torrent goes along, over one that an old copy of the torrent left there.
        let hidden = |folder: PathBuf| sparse_storage::skipped_store(&folder, &parse_hash(&id.0).unwrap());
        std::fs::create_dir_all(dest.join("album")).unwrap();
        std::fs::write(hidden(dest.join("album")), "stale").unwrap();
        std::fs::write(hidden(root.join("dl/album")), "ours").unwrap();
        let held = hold_list(&root);
        engine.relocate(&id, &dest).await.unwrap();
        assert_eq!(std::fs::read(hidden(dest.join("album"))).unwrap(), b"ours");
        assert!(!hidden(root.join("dl/album")).exists());
        assert!(engine.list().await.unwrap().is_empty(), "it can't be added while the list is locked");
        drop(held);
        assert_album_in(&engine, &id, &root, &dest.join("album")).await;
        engine.shutdown().await;
        drop(engine);
        let again = RqbitEngine::new(cfg).await.unwrap();
        assert_album_in(&again, &id, &root, &dest.join("album")).await;
        again.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file that was downloaded and isn't there any more stops a move: moved without it, it would be fetched again.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_move_is_refused_when_a_downloaded_file_is_missing() {
        let root = scratch("move-missing");
        let (_, engine, id) = saved_album(&root).await;
        let from = root.join("dl/album");
        std::fs::rename(from.join("b.bin"), root.join("b.bin")).unwrap();
        let r = engine.relocate(&id, &root.join("done")).await;
        assert!(r.as_ref().is_err_and(|e| e.to_string().contains("b.bin")), "{r:?}");
        assert!(from.join("a.bin").exists() && !root.join("done/album").exists(), "nothing has moved");
        std::fs::rename(root.join("b.bin"), from.join("b.bin")).unwrap();
        assert_album_in(&engine, &id, &root, &from).await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file nobody else may even read can't be moved. The torrent is left as it was: taken out and added again, it would be
    /// checked while the file can't be read, and its pieces would count as missing for good.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_move_refused_for_a_locked_file_loses_no_progress() {
        use std::os::windows::fs::OpenOptionsExt;
        for paused in [false, true] {
            let root = scratch(&format!("move-locked-{paused}"));
            let (_, engine, id) = saved_album(&root).await;
            let from = root.join("dl/album");
            if paused {
                engine.pause(&id).await.unwrap();
            }
            let before = engine.handle(&id).unwrap();
            let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(from.join("b.bin")).unwrap();
            let r = engine.relocate(&id, &root.join("done")).await;
            assert!(r.as_ref().is_err_and(|e| e.to_string().contains("b.bin")), "{r:?}");
            drop(held);
            if paused {
                assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Paused);
                engine.resume(&id).await.unwrap();
            }
            assert_album_in(&engine, &id, &root, &from).await;
            assert!(Arc::ptr_eq(&before, &engine.handle(&id).unwrap()), "it never left the session");
            engine.shutdown().await;
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The same when the file is locked only later, as an undone move brings the torrent back: it is checked again when the
    /// file can be read.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_added_back_with_a_locked_file_is_checked_again_when_it_is_free() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("back-locked");
        let (_, engine, id) = saved_album(&root).await;
        let (from, to) = (root.join("dl/album"), root.join("done/album"));
        let torrent = engine.saved(&id).unwrap();
        let mv = Move { files: fsmove::present(&from, &torrent.files).unwrap(), torrent, to, absent: vec![], moved: false, only_spares: false, older: vec![] };
        engine.remove(&id, false).await.unwrap();
        mv.save(&move_file(&root.join("state"), &id.0)).unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(from.join("b.bin")).unwrap();
        try_again_now(&engine).await;
        let t = engine.list().await.unwrap().remove(0);
        assert!(t.progress_bytes < t.total_bytes, "it can't be checked yet: {t:?}");
        drop(held);
        assert_album_in(&engine, &id, &root, &from).await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Moving files is slow, blocking work: everything else on the runtime goes on meanwhile.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_move_does_not_hold_up_the_runtime() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("move-blocks");
        let (_, engine, id) = saved_album(&root).await;
        let (engine, dest) = (Arc::new(engine), root.join("done"));
        // A player has the file open: it is copied, and deleting the original is tried for 0.4 s.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(root.join("dl/album/b.bin")).unwrap();
        let moving = tokio::spawn({ let (e, id, dest) = (engine.clone(), id.clone(), dest.clone()); async move { e.relocate(&id, &dest).await } });
        let longest = tokio::spawn(async move {
            let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
            while !moving.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
                longest = longest.max(last.elapsed());
                last = Instant::now();
            }
            moving.await.unwrap().unwrap();
            longest
        });
        let longest = longest.await.unwrap();
        assert!(longest < Duration::from_millis(300), "nothing else ran for {longest:?}");
        drop(held);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Whatever changes the torrents waits for a network change to end: done to the session that is on its way out, it would
    /// be lost.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nothing_changes_torrents_while_the_session_is_replaced() {
        let root = scratch("replaced");
        let (_, engine, id) = saved_album(&root).await;
        let other = root.join("other.bin");
        std::fs::write(&other, payload()).unwrap();
        let t = create_torrent(&other, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let add = || AddRequest { paused: true, ..AddRequest::new(AddSource::FileBytes(t.to_vec())) };
        let soon = Duration::from_millis(300);
        let rebuilding = engine.rebuild.write().await;
        assert!(tokio::time::timeout(soon, engine.add(add())).await.is_err(), "add");
        assert!(tokio::time::timeout(soon, engine.recheck(&id)).await.is_err(), "recheck");
        assert!(tokio::time::timeout(soon, engine.relocate(&id, &root.join("done"))).await.is_err(), "move");
        assert!(tokio::time::timeout(soon, engine.set_files(&id, vec![0], None)).await.is_err(), "files");
        assert!(tokio::time::timeout(soon, engine.remove(&id, false)).await.is_err(), "remove");
        drop(rebuilding);
        engine.add(add()).await.unwrap();
        engine.remove(&id, false).await.unwrap();
        assert_eq!(engine.list().await.unwrap().len(), 1);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A long copy holds up nothing else, not even a network change, and that leaves the note of the move alone.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn torrents_and_the_network_can_change_during_a_move() {
        let root = scratch("during-move");
        let (_, engine, id) = saved_album(&root).await;
        let (from, to) = (root.join("dl/album"), root.join("done/album"));
        // As in the middle of `relocate`: noted, out of the session, one file there and one still to come.
        let moving = engine.moves.lock().await;
        let torrent = engine.saved(&id).unwrap();
        let bytes = base64::prelude::BASE64_STANDARD.decode(&torrent.torrent).unwrap();
        let mv = Move { files: fsmove::present(&from, &torrent.files).unwrap(), torrent, to: to.clone(), absent: vec![], moved: false, only_spares: false, older: vec![] };
        engine.remove(&id, false).await.unwrap();
        mv.save(&move_file(&root.join("state"), &id.0)).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::rename(from.join("a.bin"), to.join("a.bin")).unwrap();

        let soon = Duration::from_secs(20);
        let before = Arc::as_ptr(&engine.session());
        tokio::time::timeout(soon, engine.set_network(NetworkConfig::default())).await.expect("the network change waits for the move").unwrap();
        assert_ne!(before, Arc::as_ptr(&engine.session()));
        let again = tokio::time::timeout(soon, engine.add(AddRequest::new(AddSource::FileBytes(bytes)))).await.expect("an add waits for the move");
        assert!(again.is_err_and(|e| e.to_string().contains("being moved")));
        assert!(engine.list().await.unwrap().is_empty());
        assert!(to.join("a.bin").exists() && !from.join("a.bin").exists(), "somebody else undid the move");
        // Had it ended here (a crash), the next look at the list would put things right.
        drop(moving);
        assert_album_in(&engine, &id, &root, &from).await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An original that is in use when its copy is done is not forgotten: it goes once nobody uses it. The torrent runs at the
    /// new place all the while.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_original_in_use_is_deleted_after_the_move_when_it_is_free() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("spare");
        let (cfg, engine, id) = saved_album(&root).await;
        let (spare, to) = (root.join("dl/album/b.bin"), root.join("done/album"));
        let note = move_file(&root.join("state"), &id.0);
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&spare).unwrap();
        engine.relocate(&id, &root.join("done")).await.unwrap();
        assert!(spare.exists() && note.exists(), "it is written down that one is left");
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        engine.shutdown().await;
        drop(engine);

        let next = RqbitEngine::new(cfg).await.unwrap();
        let handle = next.handle(&id).unwrap();
        try_again_now(&next).await;
        assert!(spare.exists() && note.exists(), "still in use");
        drop(held);
        try_again_now(&next).await;
        assert!(!spare.exists());
        assert!(!root.join("dl/album").exists() && root.join("dl").exists(), "its own folder is empty and goes, the save folder stays");
        assert_album_in(&next, &id, &root, &to).await;
        assert!(Arc::ptr_eq(&handle, &next.handle(&id).unwrap()), "the torrent was left alone");
        next.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The originals of copies go right after the note says the move is done, so that has to be on the disk by then.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_note_on_a_move_is_flushed_under_its_name() {
        let root = scratch("note-flush");
        let (_, engine, id) = saved_album(&root).await;
        let torrent = engine.saved(&id).unwrap();
        let mv: Move = serde_json::from_value(serde_json::json!({ "torrent": torrent, "to": root.join("done"), "files": [], "moved": true })).unwrap();
        let before = crate::jsonfile::SYNCS.get();
        mv.save(&root.join("note.json")).unwrap();
        assert_eq!(crate::jsonfile::SYNCS.get(), before + 2);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file the torrent hasn't made yet has nothing to move. One of somebody else's that turns up under its name during the
    /// copy is not taken for it.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_that_turns_up_during_a_move_is_not_written_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("turns-up");
        let (_, engine, id) = saved_album(&root).await;
        let (from, to) = (root.join("dl/album"), root.join("done/album"));
        engine.set_files(&id, vec![0], None).await.unwrap();
        std::fs::remove_file(from.join("b.bin")).unwrap();
        // Copied, not renamed, which gives the other file time to turn up.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(from.join("a.bin")).unwrap();
        let other = std::thread::spawn({
            let to = to.clone();
            move || {
                while !to.exists() {
                    std::hint::spin_loop();
                }
                std::fs::write(to.join("b.bin"), "somebody's").unwrap();
            }
        });
        let r = engine.relocate(&id, &root.join("done")).await;
        other.join().unwrap();
        drop(held);
        assert!(r.as_ref().is_err_and(|e| e.to_string().contains("b.bin")), "{r:?}");
        assert_eq!(std::fs::read(to.join("b.bin")).unwrap(), b"somebody's");
        assert_eq!(std::fs::read(from.join("a.bin")).unwrap(), payload());
        assert_eq!(Path::new(&engine.details(&id).await.unwrap().save_path), from);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Also when it turns up after the move was noted as done: the torrent waits until it is gone.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_moved_torrent_is_not_added_over_somebody_elses_file() {
        let root = scratch("turned-up");
        let (cfg, engine, id) = saved_album(&root).await;
        let (from, to) = (root.join("dl/album"), root.join("done/album"));
        let mut mv: serde_json::Value = serde_json::json!({ "torrent": engine.saved(&id).unwrap(), "to": to, "files": [["a.bin", payload().len()]], "moved": true });
        mv["absent"] = serde_json::json!(["b.bin"]);
        engine.remove(&id, false).await.unwrap();
        engine.shutdown().await;
        drop(engine);
        std::fs::create_dir_all(&to).unwrap();
        std::fs::rename(from.join("a.bin"), to.join("a.bin")).unwrap();
        std::fs::write(to.join("b.bin"), "somebody's").unwrap();
        std::fs::create_dir_all(root.join("state/moves")).unwrap();
        std::fs::write(move_file(&root.join("state"), &id.0), mv.to_string()).unwrap();
        let engine = RqbitEngine::new(cfg).await.unwrap();
        try_again_now(&engine).await;
        assert!(engine.list().await.unwrap().is_empty());
        assert_eq!(std::fs::read(to.join("b.bin")).unwrap(), b"somebody's");
        std::fs::rename(from.join("b.bin"), to.join("b.bin")).unwrap();
        try_again_now(&engine).await;
        assert!(engine.list().await.unwrap().is_empty(), "nor is this one looked into");
        // What an add that failed half way leaves.
        std::fs::write(to.join("b.bin"), "").unwrap();
        try_again_now(&engine).await;
        assert_eq!(engine.list().await.unwrap().len(), 1);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Whatever happens to the torrent while an original waits to be deleted, it is deleted in the end. But not when the
    /// torrent uses it again, and nothing is removed "with its files" as long as one of them can't be.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_original_in_use_is_not_forgotten_by_another_move_or_a_removal() {
        use std::os::windows::fs::OpenOptionsExt;
        for then in ["move", "refused move", "remove", "remove and add", "delete"] {
            let root = scratch(&format!("spare-{}", then.replace(' ', "-")));
            let (_, engine, id) = saved_album(&root).await;
            let (spare, note) = (root.join("dl/album/b.bin"), move_file(&root.join("state"), &id.0));
            let torrent = base64::prelude::BASE64_STANDARD.decode(engine.saved(&id).unwrap().torrent).unwrap();
            let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&spare).unwrap();
            engine.relocate(&id, &root.join("done")).await.unwrap();
            assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding, "{then}");
            let mut now = root.join("done/album");
            match then {
                "move" => {
                    engine.relocate(&id, &root.join("again")).await.unwrap();
                    now = root.join("again/album");
                }
                "refused move" => {
                    // A file with the name of the folder: found out once the move is written down.
                    std::fs::write(root.join("file"), "x").unwrap();
                    assert!(engine.relocate(&id, &root.join("file/x")).await.is_err());
                }
                "delete" => {
                    let e = engine.remove(&id, true).await.expect_err("one of the files is in use");
                    assert!(e.to_string().contains(crate::engine::OLD_COPY), "{e}");
                    assert!(now.join("b.bin").exists() && engine.list().await.unwrap().len() == 1);
                }
                _ => engine.remove(&id, false).await.unwrap(),
            }
            if then == "remove and add" {
                // Back to the old folder, where a.bin is gone: only b.bin counts here.
                std::fs::copy(now.join("a.bin"), root.join("dl/album/a.bin")).unwrap();
                engine.add(AddRequest { output_dir: Some(root.join("DL")), ..AddRequest::new(AddSource::FileBytes(torrent)) }).await.unwrap();
            }
            drop(held);
            if then == "delete" {
                engine.remove(&id, true).await.unwrap();
                assert!(!now.exists());
            }
            try_again_now(&engine).await;
            assert_eq!(spare.exists(), then == "remove and add", "{then}");
            assert!(!note.exists(), "{then}");
            if then != "delete" {
                assert_eq!(std::fs::read(now.join("b.bin")).unwrap(), &payload()[..1_000_000], "{then}");
            }
            if ["move", "refused move"].contains(&then) {
                assert_album_in(&engine, &id, &root, &now).await;
            }
            engine.shutdown().await;
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// An original that waits to be deleted is left alone once another torrent uses it, but not if that one wasn't added.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_original_another_torrent_uses_is_not_deleted() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = scratch("spare-other");
        let (_, engine, id) = saved_album(&root).await;
        let (spare, note) = (root.join("dl/album/b.bin"), move_file(&root.join("state"), &id.0));
        // Another torrent of the same name, with one file in common.
        let content = root.join("other/album");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::copy(&spare, content.join("b.bin")).unwrap();
        std::fs::write(content.join("c.bin"), &payload()[7..700_007]).unwrap();
        let other = create_torrent(&content, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let add = || engine.add(AddRequest { output_dir: Some(root.join("dl")), ..AddRequest::new(AddSource::FileBytes(other.to_vec())) });

        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&spare).unwrap();
        engine.relocate(&id, &root.join("done")).await.unwrap();
        let before = std::fs::read(&note).unwrap();

        // Refused, for a file that is somebody else's: the original is still one.
        std::fs::write(root.join("dl/album/c.bin"), "somebody's").unwrap();
        assert!(add().await.is_err());
        assert_eq!(std::fs::read(&note).unwrap(), before);
        std::fs::copy(content.join("c.bin"), root.join("dl/album/c.bin")).unwrap();

        // A long move of another torrent: an answer, not a wait of hours.
        let moving = engine.moves.lock().await;
        let r = tokio::time::timeout(Duration::from_secs(20), add()).await.expect("it waits for the move");
        assert!(r.is_err_and(|e| e.to_string().contains("being moved")));
        drop(moving);

        // A move that isn't over (its torrent couldn't be added back, say) deletes without looking who uses the file.
        let mut open: serde_json::Value = serde_json::from_slice(&before).unwrap();
        open["only_spares"] = false.into();
        std::fs::write(&note, open.to_string()).unwrap();
        assert!(add().await.is_err_and(|e| e.to_string().contains("being moved")));
        std::fs::write(&note, &before).unwrap();

        let b = add().await.unwrap();
        drop(held);
        try_again_now(&engine).await;
        assert!(!note.exists(), "nothing is left to delete");
        assert_eq!(std::fs::read(&spare).unwrap(), &payload()[..1_000_000]);
        assert!(engine.list().await.unwrap().iter().any(|t| t.id == b && t.progress_bytes == 1_700_000), "and it is used");
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The folder a torrent leaves goes only if it is a real one, empty, and its own.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_old_folder_that_is_a_link_or_not_empty_stays() {
        let root = scratch("old-folder");
        let (_, engine, id) = saved_album(&root).await;
        let (from, target) = (root.join("from").join("album"), root.join("target"));
        for d in [root.join("from"), target.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(target.join("mine.txt"), "mine").unwrap();
        let mv = |to: &str| -> Move { serde_json::from_value(serde_json::json!({ "torrent": Saved { output: from.clone(), ..engine.saved(&id).unwrap() }, "to": root.join(to), "files": [], "moved": true })).unwrap() };
        assert!(std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&from).arg(&target).status().unwrap().success());
        mv("x").drop_old_folders();
        assert!(from.join("mine.txt").exists(), "a link");
        std::fs::remove_dir(&from).unwrap();
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("mine.txt"), "mine").unwrap();
        mv("x").drop_old_folders();
        assert!(from.join("mine.txt").exists(), "not empty");
        std::fs::remove_file(from.join("mine.txt")).unwrap();
        mv("from/album").drop_old_folders();
        assert!(from.exists(), "where it is now");
        mv("x").drop_old_folders();
        assert!(!from.exists());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The address can hold the key of a search source, and its answer can be anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_torrent_address_has_a_size_limit_and_is_in_no_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = scratch("address");
        let engine = RqbitEngine::new(engine_cfg(&root, None)).await.unwrap();
        let s = seeder(&root, None).await;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        let torrent = s.torrent.clone();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let torrent = torrent.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = c.read(&mut buf).await.unwrap_or(0);
                    let asked = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if asked.starts_with("GET /good") {
                        let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", torrent.len()).as_bytes()).await;
                        let _ = c.write_all(&torrent).await;
                    } else if asked.starts_with("GET /endless") {
                        let _ = c.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").await;
                        while c.write_all(&[b'a'; 1 << 16]).await.is_ok() {}
                    } else if asked.starts_with("GET /cut") {
                        let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\nConnection: close\r\n\r\nab").await;
                    } else {
                        let _ = c.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });
        let get = |what: &str| engine.inspect(AddSource::Url(format!("http://{at}/{what}?apikey=SECRET")));
        assert_eq!(get("good").await.unwrap().name, "seedme.bin");
        assert!(get("endless").await.unwrap_err().to_string().contains("too large"));
        let nobody = engine.inspect(AddSource::Url("http://127.0.0.1:9/x?apikey=SECRET".into())).await;
        for e in [get("cut").await.unwrap_err(), get("missing").await.unwrap_err(), nobody.unwrap_err()] {
            assert!(!format!("{:?}", crate::errors::ApiError::from(e)).contains("SECRET"));
        }
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A resume that finds the check of a paused torrent under way: it has peers when the check ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_resumed_during_a_recheck_finds_peers() {
        let root = scratch("resume-recheck");
        for d in ["seed", "dl"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let s = seeder(&root.join("seed"), None).await;
        let engine = RqbitEngine::new(engine_cfg(&root.join("dl"), None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(s.torrent.clone()));
        (req.peers, req.paused) = (vec![s.addr], true);
        let id = engine.add(req).await.unwrap();
        let h = engine.handle(&id).unwrap();
        h.wait_until_initialized().await.unwrap();
        // Something to check, so that it takes a moment.
        std::fs::write(root.join("dl/seedme.bin"), vec![0; payload().len()]).unwrap();
        engine.session().recheck(&h).unwrap();
        assert_eq!(engine.list().await.unwrap()[0].state, TorrentState::Paused);
        engine.resume(&id).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Telling a copy from somebody else's file means reading both. Drift doesn't wait for that when it starts.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn files_are_not_compared_while_drift_starts() {
        let root = scratch("compare-later");
        let (cfg, engine, id) = saved_album(&root).await;
        let (from, to) = (root.join("dl/album"), root.join("done/album"));
        let torrent = engine.saved(&id).unwrap();
        let mv = Move { files: fsmove::present(&from, &torrent.files).unwrap(), torrent, to: to.clone(), absent: vec![], moved: false, only_spares: false, older: vec![] };
        engine.shutdown().await;
        drop(engine);
        std::fs::create_dir_all(&to).unwrap();
        std::fs::copy(from.join("a.bin"), to.join("a.bin")).unwrap();
        mv.save(&move_file(&root.join("state"), &id.0)).unwrap();
        let next = RqbitEngine::new(cfg).await.unwrap();
        assert!(to.join("a.bin").exists(), "already compared");
        assert_album_in(&next, &id, &root, &from).await;
        assert!(!to.join("a.bin").exists(), "and tidied up later");
        next.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What a crash in the middle of a move leaves is put right at the next start, before anything is checked.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_move_cut_short_by_a_crash_is_finished_or_undone_at_the_next_start() {
        for moved in [false, true] {
            let root = scratch(if moved { "crash-after" } else { "crash-before" });
            let (cfg, engine, id) = saved_album(&root).await;
            let (from, to) = (root.join("dl/album"), root.join("done/album"));
            let torrent = engine.saved(&id).unwrap();
            let mv = Move { files: fsmove::present(&from, &torrent.files).unwrap(), torrent, to: to.clone(), absent: vec![], moved, only_spares: false, older: vec![] };
            engine.remove(&id, false).await.unwrap();
            engine.shutdown().await;
            drop(engine);
            std::fs::create_dir_all(&to).unwrap();
            // a.bin was renamed; b.bin was being copied, or was copied and its original not deleted yet.
            std::fs::rename(from.join("a.bin"), to.join("a.bin")).unwrap();
            std::fs::write(to.join(if moved { "b.bin" } else { "b.bin.drift-part" }), &payload()[..if moved { 1_000_000 } else { 5000 }]).unwrap();
            mv.save(&move_file(&root.join("state"), &id.0)).unwrap();
            std::fs::write(root.join("state/moves/broken.json"), "{").unwrap();

            // The note itself is locked while Drift starts: it is not forgotten, and the torrent can't be added twice.
            use std::os::windows::fs::OpenOptionsExt;
            let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(move_file(&root.join("state"), &id.0)).unwrap();
            let next = RqbitEngine::new(cfg).await.unwrap();
            let again = next.add(AddRequest::new(AddSource::FileBytes(base64::prelude::BASE64_STANDARD.decode(&mv.torrent.torrent).unwrap()))).await;
            assert!(again.is_err_and(|e| e.to_string().contains("being moved")));
            drop(held);
            assert!(root.join("state/moves/broken.json").exists(), "a journal that makes no sense is kept, and stops nothing");
            std::fs::remove_file(root.join("state/moves/broken.json")).unwrap();
            assert_album_in(&next, &id, &root, if moved { &to } else { &from }).await;
            assert!(!if moved { &from } else { &to }.join("b.bin").exists(), "one copy only");
            assert!(!to.join("b.bin.drift-part").exists());
            next.shutdown().await;
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn multi_file_torrents_get_a_folder_named_after_them_and_single_files_do_not() {
        let base = Path::new("E:\\hh");
        assert_eq!(torrent_folder(base, "Game v1.0", 5, false), PathBuf::from("E:\\hh\\Game v1.0"));
        assert_eq!(torrent_folder(base, "one.iso", 1, false), PathBuf::from("E:\\hh"));
        assert_eq!(torrent_folder(base, "one.iso", 1, true), PathBuf::from("E:\\hh\\one.iso"), "a single file gets a folder when asked");
        assert_eq!(torrent_folder(base, "a/b:c*", 2, false), PathBuf::from("E:\\hh\\a_b_c_"), "characters Windows forbids are replaced");
        assert_eq!(torrent_folder(base, "  ..  ", 2, false), PathBuf::from("E:\\hh\\torrent"));
    }

    /// A torrent's name comes from a stranger: it must never climb or jump out of the save folder.
    #[test]
    fn a_torrent_name_cannot_leave_the_save_folder() {
        let base = Path::new("E:\\hh");
        for name in ["..\\..\\x", "\\x", "\\\\host\\share", "a\\b", "..\\AppData\\Startup", "C:\\x", "..", ".. .", ".. ..", ". .", " .. . "] {
            let folder = torrent_folder(base, name, 2, false);
            // `parent()` alone would pass `E:\hh\..`, so the added part must be an ordinary name.
            assert_eq!(folder.parent(), Some(base), "{name:?} became {folder:?}");
            assert!(matches!(folder.components().next_back(), Some(std::path::Component::Normal(_))), "{name:?} became {folder:?}");
        }
    }

    /// With no save folder given, librqbit names the folder itself: a nameless torrent led by `...x` gets `..`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_folder_librqbit_picks_cannot_leave_the_save_folder() {
        let root = scratch("nameless");
        let engine = RqbitEngine::new(RqbitConfig { output_dir: root.join("save"), listen: None, dht: false, upnp: false, persistence_dir: None, ..Default::default() })
            .await
            .unwrap();
        let mut torrent = b"d4:infod5:filesld6:lengthi1e4:pathl4:...xeed6:lengthi1e4:pathl1:yeee12:piece lengthi16384e6:pieces20:".to_vec();
        torrent.extend([0u8; 20]);
        torrent.extend(b"ee");
        let mut req = AddRequest::new(AddSource::FileBytes(torrent));
        req.paused = true;
        engine.add(req).await.unwrap();
        assert!(!root.join("y").exists(), "nothing may be written above the save folder");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// librqbit refuses `..` in file paths but not a drive prefix, which `join` treats as a new base.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_path_with_a_drive_letter_is_refused() {
        let root = scratch("drivepath");
        let engine = RqbitEngine::new(RqbitConfig { output_dir: root.clone(), listen: None, dht: false, upnp: false, persistence_dir: None, ..Default::default() })
            .await
            .unwrap();
        // Q: does not exist here, so nothing can be written even if the check is missing.
        let mut torrent = b"d4:infod5:filesld6:lengthi1e4:pathl2:Q:5:x.exeeee4:name1:t12:piece lengthi16384e6:pieces20:".to_vec();
        torrent.extend([0u8; 20]);
        torrent.extend(b"ee");
        let mut req = AddRequest::new(AddSource::FileBytes(torrent));
        req.paused = true;
        req.output_dir = Some(root.clone());
        let err = engine.add(req).await.expect_err("a drive prefix must be refused").to_string();
        assert!(err.contains("unsafe file path"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With a save folder given (a category, or Settings), a multi-file torrent must not spill its folders into the
    /// save folder's root: its files go in `<save folder>/<torrent name>/`. Moving it keeps that shape.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_multi_file_torrent_lands_in_its_own_folder_and_moves_as_one() {
        let root = scratch("ownfolder");
        let (seed_dir, dl, shelf, dest) = (root.join("seed"), root.join("dl"), root.join("shelf"), root.join("done"));
        let content = seed_dir.join("album");
        for d in [&content, &dl, &shelf, &dest] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(content.join("a.bin"), payload()).unwrap();
        std::fs::write(content.join("b.bin"), payload().into_iter().rev().collect::<Vec<u8>>()).unwrap();
        let torrent = create_torrent(&content, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder = Session::new_with_opts(
            seed_dir.clone(),
            SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() },
        )
        .await
        .unwrap();
        seeder.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() })).await.unwrap();
        let seeder_addr = SocketAddr::from(([127, 0, 0, 1], seeder.listen_addr().expect("seeder listens").port()));

        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.output_dir = Some(shelf.clone());
        req.peers = vec![seeder_addr];
        let id = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        assert!(shelf.join("album").join("a.bin").exists(), "files are inside the torrent's own folder");
        assert!(!shelf.join("a.bin").exists(), "nothing is spilled into the save folder itself");
        assert_eq!(Path::new(&engine.details(&id).await.unwrap().save_path), shelf.join("album"));

        engine.relocate(&id, &dest).await.unwrap();
        assert!(dest.join("album").join("a.bin").exists() && !shelf.join("album").join("a.bin").exists());
        assert!(!dest.join("a.bin").exists());
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With "folder for single files" on, one file lands in `<save folder>/<name>/` and moving keeps that; with it
    /// off (the default) it goes straight into the save folder.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_single_file_gets_its_own_folder_only_when_asked() {
        let root = scratch("singlefolder");
        let (seed_dir, dl, shelf, dest) = (root.join("seed"), root.join("dl"), root.join("shelf"), root.join("done"));
        for d in [&seed_dir, &dl, &shelf, &dest] {
            std::fs::create_dir_all(d).unwrap();
        }
        let file = seed_dir.join("one.bin");
        std::fs::write(&file, payload()).unwrap();
        let torrent = create_torrent(&file, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seeder = Session::new_with_opts(
            seed_dir.clone(),
            SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() },
        )
        .await
        .unwrap();
        seeder.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(AddTorrentOptions { overwrite: true, ..Default::default() })).await.unwrap();
        let seeder_addr = SocketAddr::from(([127, 0, 0, 1], seeder.listen_addr().expect("seeder listens").port()));

        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.output_dir = Some(shelf.clone());
        req.peers = vec![seeder_addr];
        req.folder_for_single = true;
        let id = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &id, 60).await.0, TorrentState::Seeding);
        assert!(shelf.join("one.bin").join("one.bin").exists(), "inside a folder named after the torrent");
        engine.relocate(&id, &dest).await.unwrap();
        assert!(dest.join("one.bin").join("one.bin").exists() && !dest.join("one.bin").is_file(), "moving keeps the folder");
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_urls_survive_spaces_and_percent_signs() {
        let u = file_url(Path::new("C:\\Users\\a b\\100%\\list.txt"));
        assert_eq!(u, "file:///C:/Users/a%20b/100%25/list.txt");
        let parsed = reqwest::Url::parse(&u).unwrap();
        assert_eq!(parsed.to_file_path().unwrap(), PathBuf::from("C:\\Users\\a b\\100%\\list.txt"));
    }

    /// M5-05, outgoing: a peer inside a blocked range is never talked to. The unblocked control proves the
    /// seeder was reachable, so the block (and nothing else) is what stopped the transfer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_blocked_range_stops_outgoing_connections_and_an_unblocked_peer_works() {
        let root = scratch("ipf-out");
        let seed_dir = root.join("seed");
        std::fs::create_dir_all(&seed_dir).unwrap();
        let sd = seeder(&seed_dir, None).await;

        let list = root.join("block.txt");
        std::fs::write(&list, "x:127.0.0.1-127.0.0.1\n").unwrap();
        let blocked = RqbitEngine::new(engine_cfg(&root.join("dl-blocked"), Some(&list))).await.unwrap();
        let id = download_from(&blocked, &sd).await;
        let (state, progress) = state_after(&blocked, &id, 4).await;
        assert_ne!(state, TorrentState::Seeding);
        assert_eq!(progress, 0, "nothing may arrive from a blocked address");
        assert_eq!(blocked.details(&id).await.unwrap().peers.len(), 0);

        let open = RqbitEngine::new(engine_cfg(&root.join("dl-open"), None)).await.unwrap();
        let id = download_from(&open, &sd).await;
        assert_eq!(state_after(&open, &id, 30).await.0, TorrentState::Seeding, "control: the same seeder is reachable");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// M5-05, incoming: the seeder's own filter refuses a connection that comes from a blocked address.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_blocked_range_refuses_incoming_connections() {
        let root = scratch("ipf-in");
        let seed_dir = root.join("seed");
        std::fs::create_dir_all(&seed_dir).unwrap();
        let list = root.join("block.txt");
        std::fs::write(&list, "x:127.0.0.0-127.255.255.255\n").unwrap();
        let sd = seeder(&seed_dir, Some(&list)).await;

        let dl = RqbitEngine::new(engine_cfg(&root.join("dl"), None)).await.unwrap();
        let id = download_from(&dl, &sd).await;
        let (state, progress) = state_after(&dl, &id, 4).await;
        assert_ne!(state, TorrentState::Seeding);
        assert_eq!(progress, 0, "the seeder must refuse a downloader inside its blocked range");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Changing network settings restarts the session; the torrent list and the speed limits come back,
    /// and a bad setting leaves a working engine behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn network_changes_rebuild_the_session_and_keep_torrents_and_limits() {
        let root = scratch("net");
        let seed_dir = root.join("seed");
        std::fs::create_dir_all(&seed_dir).unwrap();
        let sd = seeder(&seed_dir, None).await;
        let mut cfg = engine_cfg(&root.join("dl"), None);
        cfg.persistence_dir = Some(root.join("state"));
        let engine = RqbitEngine::new(cfg).await.unwrap();

        let mut req = AddRequest::new(AddSource::FileBytes(sd.torrent.clone()));
        req.paused = true;
        let id = engine.add(req).await.unwrap();
        engine.set_limits(Limits { down_bps: Some(500_000), up_bps: Some(100_000) }).await.unwrap();

        // a fixed port, found by binding and releasing one
        let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        let base = NetworkConfig { listen_port: Some(port), dht: false, ..Default::default() };
        engine.set_network(base.clone()).await.unwrap();
        assert_eq!(engine.network_status().await.unwrap().listen_port, Some(port), "the new port is in use");
        assert!(engine.list().await.unwrap().iter().any(|t| t.id == id), "the torrent survived the restart");
        assert_eq!(engine.session().ratelimits.get_download_bps().map(|n| n.get()), Some(500_000));
        assert_eq!(engine.session().ratelimits.get_upload_bps().map(|n| n.get()), Some(100_000));

        // same settings again: nothing is restarted
        let before = Arc::as_ptr(&engine.session());
        engine.set_network(base.clone()).await.unwrap();
        assert_eq!(before, Arc::as_ptr(&engine.session()), "unchanged settings must not rebuild");

        // an IP list that changed is loaded, although it is the same file; an unchanged one restarts nothing
        let list = root.join("active.txt");
        let filtered = NetworkConfig { blocklist_file: Some(list.clone()), ..base.clone() };
        std::fs::write(&list, "x:9.9.9.0-9.9.9.255\n").unwrap();
        engine.set_network(filtered.clone()).await.unwrap();
        let before = Arc::as_ptr(&engine.session());
        engine.set_network(filtered.clone()).await.unwrap();
        assert_eq!(before, Arc::as_ptr(&engine.session()), "the same list again must not rebuild");
        std::fs::write(&list, "x:8.8.8.0-8.8.8.255\n").unwrap();
        engine.set_network(filtered).await.unwrap();
        assert_ne!(before, Arc::as_ptr(&engine.session()), "the new ranges never reach the engine");
        assert!(engine.list().await.unwrap().iter().any(|t| t.id == id));

        // a proxy turns incoming connections off (nothing may listen outside it)
        let proxied = NetworkConfig { proxy: Some("socks5://127.0.0.1:9".into()), ..base.clone() };
        engine.set_network(proxied).await.unwrap();
        assert_eq!(engine.network_status().await.unwrap().listen_port, None);
        assert!(engine.list().await.unwrap().iter().any(|t| t.id == id));

        // invalid input is rejected before anything restarts
        let bad = NetworkConfig { proxy: Some("http://nope".into()), ..base.clone() };
        assert!(matches!(engine.set_network(bad).await, Err(EngineError::InvalidInput(_))));

        // a list that can't be loaded fails the change but leaves the previous engine running
        let missing = NetworkConfig { blocklist_file: Some(root.join("does-not-exist.txt")), ..base.clone() };
        assert!(engine.set_network(missing).await.is_err());
        assert!(engine.list().await.unwrap().iter().any(|t| t.id == id), "the engine is still usable");
        assert_eq!(engine.session().ratelimits.get_download_bps().map(|n| n.get()), Some(500_000));
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With a proxy, the only thing that leaves is TCP to the proxy, tracker names included: the UDP tracker hears nothing.
    /// Without one the same torrent does reach it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_a_proxy_only_the_proxy_is_contacted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = scratch("proxy-leak");
        let file = root.join("x.bin");
        std::fs::write(&file, payload()).unwrap();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let udp_tracker = format!("udp://{}/announce", udp.local_addr().unwrap());
        let trackers = vec![udp_tracker.clone(), "http://tracker.invalid/announce".into()];
        let torrent = create_torrent(&file, CreateTorrentOptions { trackers, ..Default::default() }, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let mut buf = [0u8; 512];

        let cfg = RqbitConfig { proxy: Some(format!("socks5://{}", proxy.local_addr().unwrap())), ..engine_cfg(&root.join("a"), None) };
        let engine = RqbitEngine::new(cfg).await.unwrap();
        engine.add(AddRequest::new(AddSource::FileBytes(torrent.to_vec()))).await.unwrap();
        let (mut c, _) = tokio::time::timeout(Duration::from_secs(10), proxy.accept()).await.expect("the http tracker is asked through the proxy").unwrap();
        c.read_exact(&mut buf[..2]).await.unwrap();
        let methods = buf[1] as usize;
        c.read_exact(&mut buf[..methods]).await.unwrap();
        c.write_all(&[5, 0]).await.unwrap();
        let n = c.read(&mut buf).await.unwrap();
        assert!(buf[3] == 3 && String::from_utf8_lossy(&buf[..n]).contains("tracker.invalid"), "the proxy is given the name, so no DNS lookup is made here");
        assert!(tokio::time::timeout(Duration::from_secs(3), udp.recv_from(&mut buf)).await.is_err(), "the UDP tracker was contacted around the proxy");

        // A magnet that only has a UDP tracker has no way to be looked up, and says why.
        let e = engine.add(AddRequest::new(AddSource::Magnet(format!("magnet:?xt=urn:btih:{}&tr={udp_tracker}", "7".repeat(40))))).await.unwrap_err();
        assert_eq!(crate::errors::ApiError::from(e).message, "With a proxy set, this magnet has no tracker Drift can use.");
        engine.shutdown().await;

        let engine = RqbitEngine::new(engine_cfg(&root.join("b"), None)).await.unwrap();
        engine.add(AddRequest::new(AddSource::FileBytes(torrent.to_vec()))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), udp.recv_from(&mut buf)).await.expect("without a proxy the UDP tracker is used").unwrap();
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_proxy_switches_off_everything_that_would_go_around_it() {
        let options = |cfg: &RqbitConfig| session_options(cfg, tokio::sync::watch::Sender::new(false).subscribe(), Default::default());
        let direct = options(&RqbitConfig::default());
        assert!(!direct.disable_udp_trackers && !direct.disable_local_service_discovery && direct.dht.is_some() && direct.listen.is_some());
        let proxied = options(&RqbitConfig { proxy: Some("socks5://u:p@127.0.0.1:1080".into()), ..Default::default() });
        assert!(proxied.disable_udp_trackers && proxied.disable_local_service_discovery && proxied.dht.is_none() && proxied.listen.is_none());
        assert!(!proxied.disable_trackers, "http trackers do go through the proxy");
        assert_eq!(proxied.connect.unwrap().proxy_url.as_deref(), Some("socks5h://u:p@127.0.0.1:1080"));
        let upper = options(&RqbitConfig { proxy: Some("SOCKS5://127.0.0.1:1080".into()), ..Default::default() });
        assert_eq!(upper.connect.unwrap().proxy_url.as_deref(), Some("socks5h://127.0.0.1:1080"));
    }

    /// Add-dialog preview and input validation, no network needed (the torrent file carries its metadata).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inspect_reads_files_and_rejects_garbage() {
        let root = std::env::temp_dir().join(format!("drift-inspect-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("inspect.bin");
        std::fs::write(&file, payload()).unwrap();
        let torrent = create_torrent(&file, CreateTorrentOptions::default(), &BlockingSpawner::new(1))
            .await
            .unwrap()
            .as_bytes()
            .unwrap();

        let engine = RqbitEngine::new(RqbitConfig {
            output_dir: root.clone(),
            listen: Some(([127, 0, 0, 1], 0).into()),
            dht: false,
            upnp: false,
            persistence_dir: None,
            ..Default::default()
        })
        .await
        .unwrap();

        let p = engine.inspect(AddSource::FileBytes(torrent.to_vec())).await.unwrap();
        assert_eq!(p.name, "inspect.bin");
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.total_bytes, payload().len() as u64);
        assert!(engine.list().await.unwrap().is_empty(), "inspect must not start the torrent");

        for bad in [
            AddSource::Magnet("definitely not a magnet".into()),
            AddSource::FileBytes(b"not a torrent".to_vec()),
            AddSource::Url("ftp://example.org/x.torrent".into()),
        ] {
            assert!(matches!(engine.inspect(bad.clone()).await, Err(EngineError::InvalidInput(_))));
            assert!(matches!(engine.add(AddRequest::new(bad)).await, Err(EngineError::InvalidInput(_))));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// M1-07: the torrent list and its paused state survive a restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn torrent_list_survives_restart() {
        let root = std::env::temp_dir().join(format!("drift-persist-test-{}", std::process::id()));
        let (src, dl, state) = (root.join("src"), root.join("dl"), root.join("state"));
        for d in [&src, &dl, &state] {
            std::fs::create_dir_all(d).unwrap();
        }
        let file = src.join("persist.bin");
        std::fs::write(&file, payload()).unwrap();
        let torrent = create_torrent(&file, CreateTorrentOptions::default(), &BlockingSpawner::new(1))
            .await
            .unwrap()
            .as_bytes()
            .unwrap();

        let cfg = || RqbitConfig {
            output_dir: dl.clone(),
            listen: Some(([127, 0, 0, 1], 0).into()),
            dht: false,
            upnp: false,
            persistence_dir: Some(state.clone()),
            ..Default::default()
        };
        let first = RqbitEngine::new(cfg()).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
        req.paused = true;
        let id = first.add(req).await.unwrap();
        first.shutdown().await;
        drop(first);

        let second = RqbitEngine::new(cfg()).await.unwrap();
        let list = second.list().await.unwrap();
        assert_eq!(list.len(), 1, "torrent list was not restored");
        assert_eq!(list[0].id, id);
        let deadline = Instant::now() + Duration::from_secs(10);
        while second.list().await.unwrap()[0].state != TorrentState::Paused {
            assert!(Instant::now() < deadline, "restored torrent never reported Paused");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        second.shutdown().await;

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A hybrid v1+v2 torrent puts padding between its files and names it by size, so the same padding "file" comes up
    /// again and again. That is not a clash: it downloads, and the padding is nowhere to be seen.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_with_repeated_padding_names_downloads_and_hides_the_padding() {
        let root = scratch("padding");
        let (src, dl, dest) = (root.join("src"), root.join("dl"), root.join("moved"));
        let album = src.join("album");
        std::fs::create_dir_all(&album).unwrap();
        // 1000 bytes of file and zeros up to the next 64 KiB piece, twice; b and d are then renamed to the same padding.
        for (n, len, byte) in [("a", 1000, 1u8), ("b", 64_536, 0), ("c", 1000, 2), ("d", 64_536, 0)] {
            std::fs::write(album.join(n), vec![byte; len]).unwrap();
        }
        let opts = CreateTorrentOptions { piece_length: Some(65_536), ..Default::default() };
        let plain = create_torrent(&album, opts, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let mut bytes = plain.to_vec();
        for n in ["b", "d"] {
            let find = format!("d6:lengthi64536e4:pathl1:{n}ee").into_bytes();
            let at = bytes.windows(find.len()).position(|w| w == find).expect("the file entry");
            bytes.splice(at..at + find.len(), *b"d4:attr1:p6:lengthi64536e4:pathl4:.pad5:64536ee");
        }
        std::fs::remove_file(album.join("b")).unwrap();
        std::fs::remove_file(album.join("d")).unwrap();

        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let seed_opts = SessionOptions { dht: None, disable_local_service_discovery: true, listen: Some(ListenerOptions { listen_addr: loopback, ..Default::default() }), ..Default::default() };
        let session = Session::new_with_opts(src.clone(), seed_opts).await.unwrap();
        let add = AddTorrentOptions { overwrite: true, output_folder: Some(album.to_string_lossy().into_owned()), ..Default::default() };
        session.add_torrent(AddTorrent::from_bytes(bytes.clone()), Some(add)).await.unwrap();

        let engine = RqbitEngine::new(engine_cfg(&dl, None)).await.unwrap();
        let preview = engine.inspect(AddSource::FileBytes(bytes.clone())).await.unwrap();
        assert_eq!(preview.files.iter().map(|f| (f.index, f.path.as_str())).collect::<Vec<_>>(), [(0, "a"), (2, "c")]);
        assert_eq!(preview.total_bytes, 2000);

        let mut req = AddRequest::new(AddSource::FileBytes(bytes));
        req.output_dir = Some(dl.clone());
        req.peers = vec![SocketAddr::from(([127, 0, 0, 1], session.listen_addr().unwrap().port()))];
        // Choosing every file there is to choose, by its own number, is the whole torrent.
        req.only_files = Some(vec![0, 2]);
        let id = engine.add(req).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        let d = engine.details(&id).await.unwrap();
        assert_eq!(d.files.iter().map(|f| (f.index, f.selected, f.progress_bytes)).collect::<Vec<_>>(), [(0, true, 1000), (2, true, 1000)]);
        assert_eq!(std::fs::read(dl.join("album/a")).unwrap(), vec![1; 1000]);
        assert_eq!(std::fs::read(dl.join("album/c")).unwrap(), vec![2; 1000]);
        assert!(!dl.join("album/.pad").exists(), "padding is never written");

        engine.relocate(&id, &dest).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        assert!(dest.join("album/c").exists() && !dest.join("album/.pad").exists());
        engine.remove(&id, true).await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A magnet nobody answers ends in `Timeout` with nothing added, so that it can be asked for again.
    #[tokio::test]
    async fn adding_a_magnet_nobody_answers_ends_in_a_timeout() {
        let root = scratch("silent-magnet");
        let engine = RqbitEngine::new(engine_cfg(&root, None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::Magnet(format!("magnet:?xt=urn:btih:{}", "7".repeat(40))));
        (req.output_dir, req.patience) = (Some(root.clone()), Duration::from_secs(1));
        assert!(matches!(engine.add(req).await, Err(EngineError::Timeout)));
        assert!(engine.list().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn only_a_folder_the_torrents_name_led_to_is_astray() {
        let astray = |folder: &str, name: &str| led_astray(Path::new(folder), || Some(name.to_string()));
        assert!(astray(r"E:\dl\..\..\x", r"..\..\x"));
        assert!(astray(r"E:\dl\..", "whatever"));
        assert!(astray(r"\\evil\share\x", r"\\evil\share\x"));
        assert!(astray(r"\\evil\share", r"\\evil\share "), "as it was cleaned then");
        assert!(astray(r"\\evil\a_b", r"\\evil\a:b"));
        // A name from the root of the drive (or share) of the save folder.
        assert!(astray(r"C:\ProgramData\Start Menu\StartUp", r"\ProgramData\Start Menu\StartUp"));
        assert!(astray(r"C:\ProgramData\a_b", r"\ProgramData\a:b. "));
        assert!(astray(r"C:\ProgramData\x", "/ProgramData/x"));
        assert!(astray(r"\\nas\media\x", r"\x"));
        assert!(!astray(r"E:\dl\x", r"\x"));
        assert!(!astray(r"E:\dl\_x", r"\x"));
        assert!(!astray(r"E:\dl", "dl"));
        // Shares the user chose, whatever the torrent is called.
        assert!(!astray(r"\\nas\media\Album", "Album"));
        assert!(!astray(r"\\nas\media", "one file.bin"));
        assert!(!astray(r"\\nas\media\__evil_share", r"\\evil\share"));
        assert!(!astray(r"E:\dl\a\b", r"a\b"));
        assert!(!astray(r"E:\dl\..name", "..name"));
        assert!(!led_astray(Path::new(r"\\nas\media"), || None));
        let on_share = |folder: &str, name: &str| on_share_of_name(Path::new(folder), Some(name));
        assert!(on_share(r"\\evil\share\..\x", r"\\evil\share\..\x"));
        assert!(on_share("//evil/share/x", "//evil/share/x"));
        assert!(!on_share(r"\\nas\media\..\x", r"..\x"), "the user's own share: the files can be moved out");
        assert!(!on_share(r"\\nas\media\x", r"\x"));
        assert!(!on_share(r"E:\dl\..\x", r"..\x"));
    }

    /// A torrent whose folder was led astray before 0.1.58 is in the list, and nothing is done with its files until the
    /// user moves them.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_saved_outside_the_save_folder_is_held_at_the_start() {
        let root = scratch("astray");
        let (cfg, engine, id) = saved_album(&root).await;
        engine.shutdown().await;
        drop(engine);
        let list = root.join("state/session.json");
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
        let entry = saved["torrents"].as_object_mut().unwrap().values_mut().next().unwrap();
        assert_eq!(entry["is_paused"], false);
        entry["output_folder"] = root.join("dl/x/../album").to_string_lossy().into_owned().into();
        std::fs::write(&list, saved.to_string()).unwrap();
        // Any look at the files would create or change something: one is too long, the other not there.
        let (a, b) = (root.join("dl/album/a.bin"), root.join("dl/album/b.bin"));
        std::fs::rename(&b, root.join("b.bin")).unwrap();
        let mut longer = payload();
        longer.extend(b"more");
        std::fs::write(&a, &longer).unwrap();

        let engine = RqbitEngine::new(cfg).await.unwrap();
        for _ in 0..20 {
            let t = engine.list().await.unwrap().remove(0);
            assert_eq!((t.state, t.error_detail.as_deref()), (TorrentState::Error, Some(ASTRAY)));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(engine.resume(&id).await.is_err_and(|e| e.to_string().contains(ASTRAY)));
        assert!(engine.recheck(&id).await.is_err_and(|e| e.to_string().contains(ASTRAY)));
        assert_eq!(std::fs::read(&a).unwrap(), longer);
        assert!(!b.exists());

        // The way out: the files go to a folder the user chooses.
        std::fs::write(&a, payload()).unwrap();
        std::fs::rename(root.join("b.bin"), &b).unwrap();
        engine.relocate(&id, &root.join("done")).await.unwrap();
        assert_eq!(engine.list().await.unwrap()[0].state, TorrentState::Paused);
        engine.resume(&id).await.unwrap();
        assert_album_in(&engine, &id, &root, &root.join("done/album")).await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Looking at a share signs in to it, so a torrent whose name led to one is moved without a look at the old place. (There is
    /// no such share here: had Drift looked, the move would have failed.)
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_held_on_a_share_is_moved_without_opening_the_share() {
        const SHARE: &str = r"\\127.0.0.1\drift-no-such-share\x";
        let root = scratch("astray-share");
        let (cfg, engine, id) = saved_album(&root).await;
        engine.remove(&id, false).await.unwrap();
        let opts = CreateTorrentOptions { name: Some(SHARE), ..Default::default() };
        let torrent = create_torrent(&root.join("dl/album"), opts, &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let opts = AddTorrentOptions { overwrite: true, output_folder: Some(root.join("dl/album").to_string_lossy().into_owned()), ..Default::default() };
        let id = id_of(&engine.session().add_torrent(AddTorrent::from_bytes(torrent), Some(opts)).await.unwrap().into_handle().unwrap());
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        engine.shutdown().await;
        drop(engine);
        let list = root.join("state/session.json");
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
        saved["torrents"].as_object_mut().unwrap().values_mut().next().unwrap()["output_folder"] = SHARE.into();
        std::fs::write(&list, saved.to_string()).unwrap();

        let engine = RqbitEngine::new(cfg).await.unwrap();
        assert_eq!(engine.list().await.unwrap()[0].error_detail.as_deref(), Some(ASTRAY));
        engine.relocate(&id, &root.join("done")).await.unwrap();
        let t = engine.list().await.unwrap().remove(0);
        assert_eq!((t.state, t.progress_bytes), (TorrentState::Paused, 0), "it starts over, when the user says so");
        assert_eq!(engine.details(&id).await.unwrap().save_path, root.join("done").join(folder_name(SHARE)).to_string_lossy());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The folder of a held torrent can be the very one the user wants, only written with `..`: choosing it is enough.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn moving_a_held_torrent_to_where_it_is_lets_it_go() {
        let root = scratch("astray-same");
        let (cfg, engine, id) = saved_album(&root).await;
        engine.shutdown().await;
        drop(engine);
        let list = root.join("state/session.json");
        let mut saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
        saved["torrents"].as_object_mut().unwrap().values_mut().next().unwrap()["output_folder"] = root.join("dl/x/../album").to_string_lossy().into_owned().into();
        std::fs::write(&list, saved.to_string()).unwrap();
        let engine = RqbitEngine::new(cfg).await.unwrap();
        engine.relocate(&id, &root.join("dl")).await.unwrap();
        engine.resume(&id).await.unwrap();
        assert_album_in(&engine, &id, &root, &root.join("dl/album")).await;
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A `..` the user typed in a folder must not look like one a torrent's name put there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_folder_with_dots_is_saved_without_them() {
        let root = scratch("typed-dots");
        let s = seeder(&root, None).await;
        std::fs::create_dir_all(root.join("dl/x")).unwrap();
        let engine = RqbitEngine::new(engine_cfg(&root.join("dl/x/../y"), None)).await.unwrap();
        let mut req = AddRequest::new(AddSource::FileBytes(s.torrent.clone()));
        req.paused = true;
        let id = engine.add(req).await.unwrap();
        assert_eq!(engine.details(&id).await.unwrap().save_path, root.join("dl").join("y").to_string_lossy());
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What the VPN guard asks for while the VPN is down, from the first moment of a start on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_engine_runs_nothing_and_looks_nothing_up() {
        let root = scratch("held-start");
        let (cfg, engine, id) = saved_album(&root).await;
        // One that is being looked up when the hold begins ends.
        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine = Arc::new(engine);
        let address = |port: u16| AddSource::Url(format!("http://127.0.0.1:{port}/x.torrent"));
        let port = direct.local_addr().unwrap().port();
        let running = tokio::spawn({
            let engine = engine.clone();
            async move { engine.add(AddRequest::new(address(port))).await }
        });
        let _kept = tokio::time::timeout(Duration::from_secs(10), direct.accept()).await.unwrap().unwrap();
        engine.set_held(true);
        let r = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the lookup goes on").unwrap();
        assert!(matches!(r, Err(EngineError::Blocked)), "{r:?}");
        engine.shutdown().await;
        drop(engine);

        let engine = RqbitEngine::new(RqbitConfig { held: true, ..cfg }).await.unwrap();
        assert_eq!(engine.held_back(), std::slice::from_ref(&id));
        for _ in 0..20 {
            assert_eq!(engine.list().await.unwrap().iter().map(|t| t.state).collect::<Vec<_>>(), [TorrentState::Paused]);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(matches!(engine.inspect(AddSource::Magnet("7".repeat(40))).await, Err(EngineError::Blocked)));
        assert!(matches!(engine.add(AddRequest::new(address(port))).await, Err(EngineError::Blocked)));
        assert!(tokio::time::timeout(Duration::from_millis(300), direct.accept()).await.is_err(), "the address was asked");

        // A file needs no network: it is added, but waits too.
        let s = seeder(&root, None).await;
        let b = download_from(&engine, &s).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Nor does a new session let anything go.
        let list = root.join("list.txt");
        std::fs::write(&list, "x:9.9.9.0-9.9.9.255\n").unwrap();
        let before = engine.session();
        engine.set_network(NetworkConfig { dht: false, blocklist_file: Some(list), ..Default::default() }).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &engine.session()));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let states: Vec<_> = engine.list().await.unwrap().iter().map(|t| t.state).collect();
        assert_eq!(states, [TorrentState::Paused; 2]);

        engine.set_held(false);
        engine.resume(&id).await.unwrap();
        assert_eq!(state_after(&engine, &id, 30).await.0, TorrentState::Seeding);
        assert!(engine.list().await.unwrap().iter().any(|t| t.id == b && t.state == TorrentState::Paused));
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Nothing starts a torrent while the engine is held: not the user, and not a move that is refused half way.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_engine_resumes_nothing() {
        let root = scratch("held-resume");
        let (_, engine, id) = saved_album(&root).await;
        std::fs::rename(root.join("dl/album/b.bin"), root.join("b.bin")).unwrap();
        engine.set_held(true);
        assert!(engine.relocate(&id, &root.join("done")).await.is_err());
        assert_eq!(engine.list().await.unwrap()[0].state, TorrentState::Paused);
        let r = engine.resume(&id).await;
        assert!(matches!(r, Err(EngineError::Blocked)), "{r:?}");
        assert_eq!(engine.list().await.unwrap()[0].state, TorrentState::Paused);
        engine.set_held(false);
        engine.resume(&id).await.unwrap();
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Switching a proxy on ends the lookups that run without it, at once: a magnet's is asked for again by the manager, an
    /// address is fetched again here, through the proxy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proxy_switched_on_ends_the_lookups_already_running() {
        let root = scratch("lookup-proxy");
        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine = Arc::new(RqbitEngine::new(engine_cfg(&root, None)).await.unwrap());
        let ask = |source: AddSource| {
            let mut req = AddRequest::new(source);
            req.patience = Duration::from_secs(60);
            let engine = engine.clone();
            tokio::spawn(async move { engine.add(req).await })
        };
        let soon = Duration::from_secs(10);
        // Both are answered by nobody: the connection is taken and then nothing is said.
        let magnet = ask(AddSource::Magnet(format!("magnet:?xt=urn:btih:{}&tr=http://{}/announce", "7".repeat(40), direct.local_addr().unwrap())));
        let _held = tokio::time::timeout(soon, direct.accept()).await.expect("the tracker is asked directly").unwrap();
        let address = ask(AddSource::Url(format!("http://{}/x.torrent", direct.local_addr().unwrap())));
        let _held_too = tokio::time::timeout(soon, direct.accept()).await.expect("the address is fetched directly").unwrap();

        let n = NetworkConfig { proxy: Some(format!("socks5://{}", proxy.local_addr().unwrap())), ..Default::default() };
        engine.set_network(n).await.unwrap();
        let r = tokio::time::timeout(Duration::from_secs(2), magnet).await.expect("the old lookup is still running").unwrap();
        assert!(matches!(r, Err(EngineError::Timeout)), "{r:?}");
        tokio::time::timeout(soon, proxy.accept()).await.expect("the address is asked for again, through the proxy").unwrap();
        address.abort();
        assert!(tokio::time::timeout(Duration::from_secs(1), direct.accept()).await.is_err(), "somebody still goes around the proxy");

        // Asked while the old session has stopped and the new one isn't there yet: it waits instead of failing at once.
        let rebuilding = engine.rebuild.write().await;
        engine.session().stop().await;
        let early = engine.inspect(AddSource::Magnet("7".repeat(40)));
        assert!(tokio::time::timeout(Duration::from_millis(500), early).await.is_err(), "it gave up on the stopped session");
        drop(rebuilding);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One file of an interrupted move is on neither side. If it is really gone the torrent comes back (and can fetch it
    /// again); if its drive is away the torrent waits for it.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_torrent_comes_back_from_a_move_that_lost_a_file_unless_a_drive_is_away() {
        for away in [false, true] {
            let root = scratch(if away { "move-away" } else { "move-gone" });
            let (cfg, engine, id) = saved_album(&root).await;
            let from = root.join("dl/album");
            let torrent = engine.saved(&id).unwrap();
            let to = if away { fsmove::tests::absent_drive().join("album") } else { root.join("done/album") };
            let mv = Move { files: fsmove::present(&from, &torrent.files).unwrap(), torrent, to, absent: vec![], moved: false, only_spares: false, older: vec![] };
            engine.remove(&id, false).await.unwrap();
            engine.shutdown().await;
            drop(engine);
            std::fs::remove_file(from.join("b.bin")).unwrap();
            let note = move_file(&root.join("state"), &id.0);
            mv.save(&note).unwrap();

            let next = RqbitEngine::new(cfg).await.unwrap();
            assert_eq!(next.list().await.unwrap().iter().any(|t| t.id == id), !away, "away: {away}");
            assert_eq!(note.exists(), away);
            assert_eq!(std::fs::read(from.join("a.bin")).unwrap(), payload());
            next.shutdown().await;
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The notes on moves are plain files. One that was tampered with must not get Drift to move or delete files that are
    /// not the torrent's.
    #[tokio::test]
    async fn a_tampered_note_on_a_move_touches_no_file() {
        let root = scratch("tampered-move");
        let state = root.join("state");
        let make = async |name: &str| {
            std::fs::write(root.join(name), name).unwrap();
            let t = create_torrent(&root.join(name), CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap();
            (t.info_hash().as_string(), base64::prelude::BASE64_STANDARD.encode(t.as_bytes().unwrap()))
        };
        let (hash, torrent) = make("a.bin").await;
        let (_, other) = make("b.bin").await;
        let note = |hash: &str, torrent: &str, rel: &str, from: &Path, to: &Path| Move {
            torrent: Saved { hash: hash.into(), torrent: torrent.into(), paused: true, only_files: None, limits: Default::default(), output: from.to_path_buf(), files: vec![] },
            to: to.to_path_buf(),
            files: vec![(rel.into(), 5)],
            absent: vec![],
            moved: false,
            only_spares: false,
            older: vec![],
        };
        let (from, to) = (root.join("from/x"), root.join("to/x"));
        let name = format!("{hash}.json");
        let long = root.join("to/evil.txt").to_string_lossy().into_owned();
        let cases = [
            ("a file of another torrent", name.as_str(), note(&hash, &torrent, "evil.txt", &from, &to), false),
            ("a way out", &name, note(&hash, &torrent, "../evil.txt", &from, &to), false),
            ("a full path", &name, note(&hash, &torrent, &long, &from, &to), false),
            ("another file name", "0123.json", note(&hash, &torrent, "a.bin", &from, &to), false),
            ("another torrent inside", &name, note(&hash, &other, "b.bin", &from, &to), false),
            ("Drift's own folder", &name, note(&hash, &torrent, "a.bin", &from, &state.join("moves/x")), false),
            ("an honest one", &name, note(&hash, &torrent, "a.bin", &from, &to), true),
            ("a torrent an older Drift saved there, on its way out", &name, note(&hash, &torrent, "a.bin", &state.join("x"), &to), true),
        ];
        for (what, file, mv, honest) in cases {
            for d in ["from", "to", "state"] {
                let _ = std::fs::remove_dir_all(root.join(d));
            }
            std::fs::create_dir_all(root.join("to/x")).unwrap();
            let there = [root.join("to/evil.txt"), root.join("to/x/evil.txt"), root.join("to/x/a.bin"), root.join("to/x/b.bin")];
            there.iter().for_each(|p| std::fs::write(p, "whole").unwrap());
            let note = state.join("moves").join(file);
            mv.save(&note).unwrap();
            let (found, locked) = Move::unfinished(&state, true);
            assert_eq!(found.len(), usize::from(honest), "{what}");
            assert!(!locked && note.exists(), "{what}: it is left alone, and nothing waits for it");
            assert_eq!(there.iter().filter(|p| p.exists()).count(), if honest { 3 } else { 4 }, "{what}: a file was moved");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Nor may a torrent bring such a note along, or a torrent list, by being saved where Drift keeps them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_downloaded_or_moved_into_the_session_folder() {
        let root = scratch("own-folder");
        let state = root.join("state");
        // One file, but in folders: it goes into the save folder with those folders.
        std::fs::create_dir_all(root.join("src/state/moves")).unwrap();
        std::fs::write(root.join("src/state/moves/x.json"), payload()).unwrap();
        let torrent = create_torrent(&root.join("src"), CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
        let off_limits = OffLimits::new(&root.join("data"), None, []);
        let engine = RqbitEngine::new(RqbitConfig { persistence_dir: Some(state.clone()), off_limits, ..engine_cfg(&root.join("dl"), None) }).await.unwrap();
        let add = async |dir: PathBuf| {
            let mut req = AddRequest::new(AddSource::FileBytes(torrent.to_vec()));
            (req.output_dir, req.paused) = (Some(dir), true);
            engine.add(req).await
        };
        let mut own = vec![state.clone(), state.join("new/folder"), root.join("dl/../state"), root.clone(), root.join("data/plugins")];
        if cfg!(windows) {
            own.push(root.join("STATE"));
        }
        let refused = |e: EngineError| crate::errors::ApiError::from(e).message.contains("Drift doesn't save into its own folders");
        for dir in &own {
            assert!(add(dir.clone()).await.is_err_and(refused), "{}", dir.display());
        }
        assert!(engine.list().await.unwrap().is_empty());
        let id = add(root.join("dl")).await.unwrap();
        for dir in &own {
            assert!(engine.relocate(&id, dir).await.is_err_and(refused), "{}", dir.display());
        }
        assert_eq!(engine.list().await.unwrap().len(), 1);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// On Windows a datagram longer than the buffer it is read into is an error. It used to end the DHT until the next
    /// start, and with it every magnet that has no tracker.
    #[tokio::test]
    async fn one_oversized_packet_does_not_stop_the_dht() {
        use librqbit::dht::{DhtBuilder, DhtConfig};
        // Nobody answers here: the DHT under test talks to no one outside this machine.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dht = DhtBuilder::with_config(DhtConfig {
            bootstrap_addrs: Some(vec![silent.local_addr().unwrap().to_string()]),
            listen_addr: Some(([127, 0, 0, 1], 0).into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let to = SocketAddr::from(([127, 0, 0, 1], dht.listen_addr().port()));
        let us = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        us.send_to(&[b'x'; 20_000], to).await.unwrap();
        us.send_to(b"d1:ad2:id20:abcdefghij0123456789e1:q4:ping1:t2:aa1:y1:qe", to).await.unwrap();
        let mut buf = [0u8; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_secs(5), us.recv_from(&mut buf)).await.expect("the DHT still answers").unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("2:aa"), "a reply to our ping");
    }

    /// The DHT port of the last run can be gone: another program has it, or Windows reserved it at boot (error 10013).
    /// Drift used to insist on it and didn't start. The rest of the saved DHT state is still used.
    #[tokio::test]
    async fn a_saved_dht_port_that_is_gone_does_not_stop_the_start() {
        let root = scratch("dht-port");
        // Nobody answers here: the DHT under test talks to no one outside this machine.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let start = |file: &Path| {
            let cfg = RqbitConfig { dht: true, ..engine_cfg(&root, None) };
            let mut opts = session_options(&cfg, tokio::sync::watch::Sender::new(false).subscribe(), Default::default());
            opts.disable_local_service_discovery = true;
            let dht = opts.dht.as_mut().unwrap();
            dht.bootstrap_addrs = Some(vec![silent.local_addr().unwrap().to_string()]);
            let saved = dht.persistence.as_mut().expect("the DHT state is saved");
            (saved.config_filename, saved.dump_interval) = (Some(file.to_path_buf()), Some(Duration::from_millis(50)));
            Session::new_with_opts(root.clone(), opts)
        };

        // The first one keeps running, so the port in its saved state is taken.
        let (file, copy) = (root.join("first.json"), root.join("second.json"));
        let first = start(&file).await.unwrap();
        let running = first.get_dht().unwrap();
        for _ in 0..100 {
            if std::fs::copy(&file, &copy).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let port = running.listen_addr().port();
        assert!(std::fs::read_to_string(&copy).unwrap().contains(&format!(":{port}\"")), "the port is saved");

        let second = start(&copy).await.expect("starts on another port");
        let dht = second.get_dht().unwrap();
        assert_ne!(dht.listen_addr().port(), port);
        assert_eq!(dht.stats().id, running.stats().id, "the saved state is still used");
        first.stop().await;
        second.stop().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    /// "Pause all" right after a start, while the restored torrents are still being checked (most of them waiting their
    /// turn), keeps every one of them paused: they used to finish the check and start seeding anyway. Pausing them once
    /// they run does not check anything again either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pausing_torrents_while_they_are_checked_keeps_them_paused() {
        let root = scratch("pause-while-checking");
        let (dl, state) = (root.join("dl"), root.join("state"));
        std::fs::create_dir_all(&dl).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let cfg = || RqbitConfig { persistence_dir: Some(state.clone()), ..engine_cfg(&dl, None) };
        let first = RqbitEngine::new(cfg()).await.unwrap();
        let mut ids = Vec::new();
        for i in 0..8u32 {
            // Complete data already on disk, so each torrent seeds straight away.
            let file = dl.join(format!("f{i}.bin"));
            std::fs::write(&file, payload().into_iter().map(|b| b ^ i as u8).collect::<Vec<u8>>()).unwrap();
            let bytes = create_torrent(&file, CreateTorrentOptions::default(), &BlockingSpawner::new(1)).await.unwrap().as_bytes().unwrap();
            let opts = AddTorrentOptions { overwrite: true, output_folder: Some(dl.to_string_lossy().into_owned()), ..Default::default() };
            let r = first.session().add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await.unwrap();
            let (AddTorrentResponse::Added(_, h) | AddTorrentResponse::AlreadyManaged(_, h)) = r else { panic!("not added") };
            ids.push(id_of(&h));
        }
        async fn all_in(e: &RqbitEngine, ids: &[TorrentId], want: TorrentState) -> bool {
            e.list().await.unwrap().iter().filter(|t| ids.contains(&t.id)).all(|t| t.state == want)
        }
        async fn watch(e: &RqbitEngine, ids: &[TorrentId]) {
            let until = Instant::now() + Duration::from_secs(4);
            while Instant::now() < until {
                let wrong: Vec<_> = e.list().await.unwrap().into_iter().filter(|t| ids.contains(&t.id) && t.state != TorrentState::Paused).map(|t| (t.id.0[..6].to_string(), t.state)).collect();
                assert!(wrong.is_empty(), "paused torrents are not paused: {wrong:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while !all_in(&first, &ids, TorrentState::Seeding).await {
            assert!(Instant::now() < deadline, "the torrents never started seeding");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        first.shutdown().await;
        drop(first);

        let second = RqbitEngine::new(cfg()).await.unwrap();
        for id in &ids {
            second.pause(id).await.unwrap();
        }
        watch(&second, &ids).await;

        for id in &ids {
            second.resume(id).await.unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while !all_in(&second, &ids, TorrentState::Seeding).await {
            assert!(Instant::now() < deadline, "the torrents never started seeding after resume");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for id in &ids {
            second.pause(id).await.unwrap();
        }
        watch(&second, &ids).await;
        second.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
