//! Plain data shared by the engine contract, core logic and (via serde) the UI.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Stable torrent identity: the lowercase hex info-hash. Known as soon as a magnet is parsed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TorrentId(pub String);

#[derive(Debug, Clone)]
pub enum AddSource {
    /// `magnet:` link or a bare 40-char info-hash.
    Magnet(String),
    /// `.torrent` file contents.
    FileBytes(Vec<u8>),
    /// http(s) URL of a `.torrent` file.
    Url(String),
}

#[derive(Debug, Clone)]
pub struct AddRequest {
    pub source: AddSource,
    /// Overrides the engine's default download folder.
    pub output_dir: Option<PathBuf>,
    /// File indices to download; `None` means all.
    pub only_files: Option<Vec<usize>>,
    pub paused: bool,
    /// Extra peers to try immediately (also used by loopback tests).
    pub peers: Vec<SocketAddr>,
    /// A single-file torrent goes in a folder named after it instead of straight into the save folder.
    pub folder_for_single: bool,
    /// How long fetching the details may take before `add` ends in `Timeout`.
    pub patience: Duration,
}

impl AddRequest {
    pub fn new(source: AddSource) -> Self {
        Self { source, output_dir: None, only_files: None, paused: false, peers: Vec::new(), folder_for_single: false, patience: Duration::from_secs(60) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentState {
    /// Fetching metadata or checking existing files.
    Checking,
    Downloading,
    Seeding,
    Paused,
    /// Waiting for a free download slot. Set by the manager; engines never report it.
    Queued,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentStats {
    /// Raw engine text behind `error`, for a "More details" button.
    #[serde(default)]
    pub error_detail: Option<String>,
    pub id: TorrentId,
    pub name: String,
    pub state: TorrentState,
    pub error: Option<String>,
    pub total_bytes: u64,
    pub progress_bytes: u64,
    /// At least one piece was received and verified in this live session, even between polls.
    #[serde(skip)]
    pub received_data: bool,
    pub uploaded_bytes: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    pub peers_live: u32,
    pub eta_secs: Option<u64>,
    /// Host of the first tracker, for per-tracker totals. `None` for trackerless torrents.
    #[serde(default)]
    pub tracker: Option<String>,
}

/// What the UI shows for one torrent: engine stats plus the manager's own bookkeeping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentView {
    #[serde(flatten)]
    pub stats: TorrentStats,
    pub category: Option<String>,
    pub tags: Vec<String>,
    /// Place in the download queue (1 = first); `None` once complete.
    pub queue_pos: Option<u32>,
    /// Short reason shown next to the name, e.g. "Seeding goal reached".
    pub note: Option<String>,
    /// Unix seconds. `None` for torrents Drift didn't see being added.
    pub added_at: Option<u64>,
    /// Unix seconds. `None` while incomplete, and for torrents that finished before Drift tracked it.
    pub finished_at: Option<u64>,
    /// This torrent's own speed limits in KiB/s; 0 = none. The overall limit still applies on top.
    pub limit_down_kib: u32,
    pub limit_up_kib: u32,
    pub priority: Priority,
    /// This torrent's own seeding goal; `None` = the default one applies.
    pub goal: Option<crate::rules::Goal>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileDetails {
    pub index: usize,
    pub path: String,
    pub size: u64,
    pub progress_bytes: u64,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub addr: String,
    pub client: Option<String>,
    /// "tcp", "utp" or "socks".
    pub transport: String,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    /// Two-letter country code when the address is in the built-in database.
    pub country: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentDetails {
    pub stats: TorrentStats,
    /// Empty until metadata is known (magnets).
    pub files: Vec<FileDetails>,
    /// Connected peers, in a fixed (address) order so rows don't jump between refreshes. Empty while paused.
    pub peers: Vec<PeerInfo>,
    pub trackers: Vec<String>,
    /// Folder the torrent is saved in.
    pub save_path: String,
}

/// Which of a torrent's two long lists the asker shows. The details of the open torrent are sent again and again, and
/// a torrent can have tens of thousands of files, so the list nobody is looking at is left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailPart {
    /// Files and peers both (what a plain `GET .../details` gives).
    #[default]
    All,
    /// Neither list.
    Summary,
    Files,
    Peers,
}

impl TorrentDetails {
    pub fn only(mut self, part: DetailPart) -> Self {
        if !matches!(part, DetailPart::All | DetailPart::Files) {
            self.files = Vec::new();
        }
        if !matches!(part, DetailPart::All | DetailPart::Peers) {
            self.peers = Vec::new();
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewFile {
    pub index: usize,
    pub path: String,
    pub size: u64,
}

/// What a torrent contains, read without starting it (for the Add dialog).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentPreview {
    pub id: TorrentId,
    pub name: String,
    pub total_bytes: u64,
    pub files: Vec<PreviewFile>,
}

/// Engine networking. Changing any of it restarts the engine session (torrents resume from saved state).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// Fixed incoming port; `None` picks a random one at each start.
    pub listen_port: Option<u16>,
    pub upnp: bool,
    pub dht: bool,
    /// `socks5://[user:pass@]host:port`. When set, outgoing connections use it, and DHT and incoming
    /// connections are turned off so your real address isn't exposed around the proxy.
    pub proxy: Option<String>,
    /// Normalised IP filter list to load (see `ipfilter`).
    pub blocklist_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkStatus {
    /// The port the engine is actually listening on, if it is listening.
    pub listen_port: Option<u16>,
}

/// How big a share of the overall speed limit a torrent gets when torrents compete for it (see `bandwidth`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

/// Bytes per second; `None` means unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub down_bps: Option<u32>,
    pub up_bps: Option<u32>,
}
