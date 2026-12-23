//! The engine contract. Owned by `core`; implemented by `rqbit` (real) and `fake` (tests).
//! No third-party engine types may appear here.

use std::collections::HashSet;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncSeek};

use crate::model::{AddRequest, AddSource, Limits, NetworkConfig, NetworkStatus, TorrentDetails, TorrentId, TorrentPreview, TorrentStats};

pub mod fake;
pub mod rqbit;

/// A seekable byte source for one file of a torrent. Reads wait for the pieces they need, which also
/// makes the engine fetch them next.
pub trait ReadSeek: AsyncRead + AsyncSeek + Unpin + Send {}
impl<T: AsyncRead + AsyncSeek + Unpin + Send> ReadSeek for T {}

pub struct OpenFile {
    pub reader: Box<dyn ReadSeek>,
    pub len: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("file selection changed")]
    SelectionChanged,
    #[error("torrent not found")]
    NotFound,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The VPN guard is holding transfers because the chosen adapter is not connected.
    #[error("blocked by the VPN guard")]
    Blocked,
    /// Metadata could not be fetched in time (no peers, bad magnet, offline).
    #[error("timed out fetching torrent info")]
    Timeout,
    /// The session entry is gone, but these paths were shared, uncertain or locked.
    #[error("torrent removed with files left behind: {0}")]
    FilesLeft(String),
    #[error("engine error: {0}")]
    Backend(String),
}

/// The selection seen at confirmation time and the exact indices approved for removal.
#[derive(Debug, serde::Deserialize)]
pub struct FileDeletion {
    pub expected: Vec<usize>,
    pub confirmed: Vec<usize>,
}

impl FileDeletion {
    pub fn from_request(delete: bool, confirmation: Option<Self>) -> Result<Option<Self>> {
        if delete != confirmation.is_some() {
            return Err(EngineError::SelectionChanged);
        }
        Ok(confirmation)
    }

    fn validate(&self, current: impl Iterator<Item = usize>, next: &HashSet<usize>) -> Result<HashSet<usize>> {
        let actual: HashSet<_> = current.collect();
        let confirmed: HashSet<_> = self.confirmed.iter().copied().collect();
        if actual != self.expected.iter().copied().collect() || confirmed.is_empty() || !confirmed.is_subset(&actual) || !confirmed.is_disjoint(next) {
            return Err(EngineError::SelectionChanged);
        }
        Ok(confirmed)
    }
}

/// Part of the `Backend` text when a torrent would be saved in one of Drift's own folders or a startup folder.
pub const OWN_FOLDER: &str = "the folder is off limits for torrents";

/// Part of the `Backend` text when a file that isn't the torrent's is where one of its files would go.
pub const TAKEN: &str = "a file of something else is there already";

/// Part of the `Backend` text when a torrent can't be removed with its files because an original of a moved file can't be deleted.
pub const OLD_COPY: &str = "an old copy of a moved file can't be deleted now";

/// Error of a torrent whose saved folder its own name chose (possible before 0.1.58). It is held until its files are moved.
pub const ASTRAY: &str = "the torrent's saved folder is outside the save folder";

pub type Result<T> = std::result::Result<T, EngineError>;

#[async_trait]
pub trait TorrentEngine: Send + Sync {
    /// Adding a torrent that is already managed returns its existing id. `Timeout` means the details didn't come within
    /// `AddRequest::patience`, or that `set_network` ended the lookup: nothing was added, and asking again is how to keep
    /// waiting. Files that are in the folder already are used if they are this torrent's, whole or in part; if anything else is in
    /// the way nothing is changed and it is a `Backend` with `TAKEN` in it.
    async fn add(&self, req: AddRequest) -> Result<TorrentId>;
    /// Read a torrent's name and file list without starting it. Magnets are resolved from peers and
    /// may return `Timeout`.
    async fn inspect(&self, source: AddSource) -> Result<TorrentPreview>;
    /// Opens one file for reading while it is still downloading (used for play-while-downloading).
    /// Fails with `Backend` while the torrent is not running yet; callers may retry briefly.
    async fn open_file(&self, id: &TorrentId, file: usize) -> Result<OpenFile>;
    /// Cheap; called every tick.
    async fn list(&self) -> Result<Vec<TorrentStats>>;
    async fn details(&self, id: &TorrentId) -> Result<TorrentDetails>;
    async fn pause(&self, id: &TorrentId) -> Result<()>;
    async fn resume(&self, id: &TorrentId) -> Result<()>;
    /// With `delete_files` it is a `Backend` with `OLD_COPY` in it, and nothing is removed, while an original that an earlier
    /// move left can't be deleted. Without, that is still deleted later. FilesLeft means the entry
    /// itself is gone, but some of its current files could not safely be deleted.
    async fn remove(&self, id: &TorrentId, delete_files: bool) -> Result<()>;
    /// Hashes the files on disk again and keeps what is correct; the torrent shows as checking meanwhile and then
    /// carries on downloading whatever is missing or damaged. Keeps the torrent paused if it was paused. The torrent is
    /// never out of the list; `Backend` while a check is already running.
    async fn recheck(&self, id: &TorrentId) -> Result<()>;
    /// Moves the torrent's files into `dest` (a folder; the torrent keeps its own name and layout inside it) and
    /// carries on from there. The torrent is checked again at the new place. Nothing is overwritten; on failure the
    /// files are put back where they were. The torrent is out of `list` meanwhile, and after an `Ok` it can take a moment
    /// longer to be back; a crash part way is put right at the next start.
    async fn relocate(&self, id: &TorrentId, dest: &std::path::Path) -> Result<()>;
    /// Optionally delete previously selected files that are now unchecked, then repair shared pieces.
    async fn set_files(&self, id: &TorrentId, selected: Vec<usize>, confirmation: Option<FileDeletion>) -> Result<()>;
    async fn set_limits(&self, limits: Limits) -> Result<()>;
    /// Limits for this torrent alone, on top of the overall ones: the slower of the two always wins. Setting the
    /// same values again does nothing; a change is in force at once, without a restart. The engine forgets them if it
    /// rebuilds its session (callers set them again).
    async fn set_torrent_limits(&self, id: &TorrentId, limits: Limits) -> Result<()>;
    /// Changes a running torrent's own cap at once, without restarting it (bandwidth priority). Lasts until the
    /// torrent stops or restarts, when it falls back to what `set_torrent_limits` set; a torrent that isn't running
    /// is left alone. Setting the cap it already has does nothing.
    async fn set_live_limits(&self, id: &TorrentId, limits: Limits) -> Result<()>;
    /// Applies networking settings. Anything that changed restarts the engine's session, which briefly
    /// interrupts transfers and ends running lookups (`Timeout`); unchanged settings are a no-op.
    async fn set_network(&self, cfg: NetworkConfig) -> Result<()>;
    async fn network_status(&self) -> Result<NetworkStatus>;
    /// While held (the VPN guard has tripped) nothing new touches the network: a lookup of a magnet or an address is refused
    /// with `Blocked`, one that is running ends with it, so is `resume`, and whatever is added or restored stays paused. It does not pause
    /// what is running, and releasing resumes nothing: that is the caller's to decide.
    fn set_held(&self, held: bool);
    fn held(&self) -> bool;
    /// The torrents that were running when the app was closed and came back paused because the engine was started held.
    fn held_back(&self) -> Vec<TorrentId>;
}
