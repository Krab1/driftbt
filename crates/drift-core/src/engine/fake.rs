//! In-memory engine for tests of `core` logic. Progress only moves when a test calls `advance`.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{EngineError, OpenFile, Result, TorrentEngine};
use crate::model::*;

#[derive(Default)]
pub struct FakeEngine {
    inner: Mutex<Inner>,
    /// Test hook: while set, `add` waits (a magnet nobody has answered yet).
    hold_adds: std::sync::atomic::AtomicBool,
    /// Test hook: `add` fails with this text.
    fail_adds: Mutex<Option<String>>,
    fail_moves: Mutex<Option<String>>,
    #[cfg(test)]
    pub(crate) reject_network: std::sync::atomic::AtomicBool,
    /// Test hook: this many adds end in `Timeout` first.
    time_out_adds: std::sync::atomic::AtomicUsize,
    /// Test hook: while set, `relocate` waits (a long copy).
    hold_moves: std::sync::atomic::AtomicBool,
    held: std::sync::atomic::AtomicBool,
    held_back: Mutex<Vec<TorrentId>>,
    /// Test hook: while set, `resume` fails (the engine is restarting).
    fail_resumes: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Inner {
    torrents: BTreeMap<TorrentId, Entry>,
    limits: Limits,
    network: NetworkConfig,
    rechecks: Vec<TorrentId>,
    moves: Vec<TorrentId>,
    torrent_limits: BTreeMap<TorrentId, Limits>,
    live_limits: BTreeMap<TorrentId, Limits>,
}

struct Entry {
    stats: TorrentStats,
    files: Vec<FileDetails>,
    output_dir: Option<std::path::PathBuf>,
}

const FAKE_TOTAL: u64 = 1000;

impl FakeEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test helper: make `add` wait until released, like a magnet whose details have not arrived.
    pub fn hold_adds(&self, hold: bool) {
        self.hold_adds.store(hold, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn fail_resumes(&self, fail: bool) {
        self.fail_resumes.store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test helper: what an engine started held looks like, with `running` the torrents that ran when it was closed.
    pub fn start_held(&self, running: &[TorrentId]) {
        self.set_held(true);
        for id in running {
            self.force_state(id, TorrentState::Paused);
        }
        *self.held_back.lock().unwrap() = running.to_vec();
    }

    /// Test helper: make `add` fail (or work again with `None`).
    pub fn fail_adds(&self, why: Option<&str>) {
        *self.fail_adds.lock().unwrap() = why.map(str::to_string);
    }

    /// Test helper: every move fails with `why`.
    pub fn fail_moves(&self, why: Option<&str>) {
        *self.fail_moves.lock().unwrap() = why.map(str::to_string);
    }

    /// Test helper: the next `n` adds find nobody who can send the details.
    pub fn time_out_adds(&self, n: usize) {
        self.time_out_adds.store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test helper: what a restarted engine looks like, with no per-torrent limits in force.
    pub fn forget_torrent_limits(&self) {
        self.inner.lock().unwrap().torrent_limits.clear();
    }

    /// Test helper: the limits last set for a torrent.
    pub fn torrent_limits(&self, id: &TorrentId) -> Limits {
        self.inner.lock().unwrap().torrent_limits.get(id).copied().unwrap_or_default()
    }

    /// Test helper: the running cap last set for a torrent with `set_live_limits`.
    pub fn live_limits(&self, id: &TorrentId) -> Limits {
        self.inner.lock().unwrap().live_limits.get(id).copied().unwrap_or_default()
    }

    /// Test helper: the torrents `recheck` was called for, in order.
    pub fn rechecked(&self) -> Vec<TorrentId> {
        self.inner.lock().unwrap().rechecks.clone()
    }

    /// Test helper: make `relocate` wait until released, like a copy to another drive.
    pub fn hold_moves(&self, hold: bool) {
        self.hold_moves.store(hold, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test helper: the torrents `relocate` was called for, in order.
    pub fn moves_started(&self) -> Vec<TorrentId> {
        self.inner.lock().unwrap().moves.clone()
    }

    /// Test helper: add `bytes` of progress to a torrent that is downloading.
    pub fn advance(&self, id: &TorrentId, bytes: u64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(e) = g.torrents.get_mut(id) {
            if e.stats.state == TorrentState::Downloading {
                e.stats.received_data |= bytes > 0;
                e.stats.progress_bytes = (e.stats.progress_bytes + bytes).min(e.stats.total_bytes);
                if e.stats.progress_bytes == e.stats.total_bytes {
                    e.stats.state = TorrentState::Seeding;
                }
            }
        }
    }

    /// Test helper: put a torrent in any state, e.g. being checked.
    pub fn force_state(&self, id: &TorrentId, to: TorrentState) {
        self.set_state(id, |_| true, to).expect("known torrent");
    }

    /// Test helper: give a torrent a name, files and the folder they are in.
    pub fn set_content(&self, id: &TorrentId, name: &str, files: &[&str], folder: &std::path::Path) {
        let mut g = self.inner.lock().unwrap();
        let e = g.torrents.get_mut(id).expect("known torrent");
        e.stats.name = name.to_string();
        e.files = files.iter().enumerate().map(|(index, p)| FileDetails { index, path: p.to_string(), size: 1, progress_bytes: 1, selected: true }).collect();
        e.output_dir = Some(folder.to_path_buf());
    }

    /// Test helper: the data on disk is now `bytes` (files deleted or damaged while the app was closed).
    pub fn set_progress(&self, id: &TorrentId, bytes: u64) {
        if let Some(e) = self.inner.lock().unwrap().torrents.get_mut(id) {
            e.stats.progress_bytes = bytes.min(e.stats.total_bytes);
        }
    }

    /// Test helper: pretend `bytes` have been uploaded for this torrent.
    pub fn set_uploaded(&self, id: &TorrentId, bytes: u64) {
        if let Some(e) = self.inner.lock().unwrap().torrents.get_mut(id) {
            e.stats.uploaded_bytes = bytes;
        }
    }

    /// Test helper: the save folder this torrent was added with.
    pub fn output_dir(&self, id: &TorrentId) -> Option<std::path::PathBuf> {
        self.inner.lock().unwrap().torrents.get(id).and_then(|e| e.output_dir.clone())
    }

    /// Test helper: the last networking settings applied.
    pub fn network(&self) -> NetworkConfig {
        self.inner.lock().unwrap().network.clone()
    }

    pub fn limits(&self) -> Limits {
        self.inner.lock().unwrap().limits
    }

    /// `n` varied fake torrents for UI development (`DRIFT_FAKE=n`). Deterministic.
    pub fn demo(n: usize) -> Self {
        let e = Self::new();
        {
            let mut g = e.inner.lock().unwrap();
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut next = || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            };
            const NAMES: [&str; 8] = ["ubuntu-26.04-desktop-amd64.iso", "debian-13-netinst.iso", "archlinux-2026.10.01-x86_64.iso", "fedora-workstation-43.iso", "mint-22-cinnamon.iso", "opensuse-tumbleweed-dvd.iso", "alpine-standard-3.22.iso", "nixos-minimal-26.05.iso"];
            for i in 0..n {
                let id = TorrentId(format!("{:040x}", next() as u128 * 0x1_0000_0001 + i as u128));
                let total = (50 + next() % 6000) * 1_048_576;
                let roll = next() % 10;
                let (state, progress) = match roll {
                    0..=3 => (TorrentState::Downloading, next() % total),
                    4..=7 => (TorrentState::Seeding, total),
                    8 => (TorrentState::Paused, next() % total),
                    _ => (TorrentState::Error, next() % total),
                };
                let down = if state == TorrentState::Downloading { 200_000 + next() % 15_000_000 } else { 0 };
                let stats = TorrentStats {
                    id: id.clone(),
                    name: format!("{} ({})", NAMES[(next() % 8) as usize], i + 1),
                    state,
                    error: (state == TorrentState::Error).then(|| "No space left on the download drive.".to_string()),
                    error_detail: (state == TorrentState::Error).then(|| "write failed: There is not enough space on the disk. (os error 112)".to_string()),
                    total_bytes: total,
                    progress_bytes: progress,
                    received_data: false,
                    uploaded_bytes: next() % total,
                    down_bps: down,
                    up_bps: if state == TorrentState::Seeding { next() % 3_000_000 } else { 0 },
                    peers_live: (next() % 60) as u32,
                    eta_secs: (down > 0).then(|| (total - progress) / down),
                    tracker: Some("tracker.example.org".into()),
                };
                let files = demo_files(total, progress, next());
                g.torrents.insert(id, Entry { stats, files, output_dir: None });
            }
        }
        e
    }

    /// Advance every downloading demo torrent by one second of its own speed.
    pub fn step(&self) {
        let mut g = self.inner.lock().unwrap();
        for e in g.torrents.values_mut() {
            let s = &mut e.stats;
            if s.state == TorrentState::Downloading {
                s.received_data |= s.down_bps > 0;
                s.progress_bytes = (s.progress_bytes + s.down_bps).min(s.total_bytes);
                if s.progress_bytes == s.total_bytes {
                    s.state = TorrentState::Seeding;
                    s.down_bps = 0;
                    s.eta_secs = None;
                } else {
                    s.eta_secs = (s.total_bytes - s.progress_bytes).checked_div(s.down_bps);
                }
            }
        }
    }

    fn set_state(&self, id: &TorrentId, from: impl Fn(TorrentState) -> bool, to: TorrentState) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        let e = g.torrents.get_mut(id).ok_or(EngineError::NotFound)?;
        if from(e.stats.state) {
            e.stats.state = to;
        }
        Ok(())
    }
}

/// A small nested file list so the UI's file tree has something to show.
fn demo_files(total: u64, progress: u64, seed: u64) -> Vec<FileDetails> {
    const PATHS: [&str; 6] = ["README.txt", "images/boot.img", "images/live/filesystem.squashfs", "images/live/initrd", "docs/manual.pdf", "docs/licenses/GPL-3.txt"];
    let n = 3 + (seed % 4) as usize;
    let weights: Vec<u64> = (0..n).map(|i| 1 + (seed >> (i * 5)) % 40).collect();
    let sum: u64 = weights.iter().sum();
    weights
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let size = total * w / sum;
            FileDetails { index: i, path: PATHS[i].to_string(), size, progress_bytes: progress * w / sum, selected: true }
        })
        .collect()
}

/// Accepts `magnet:?xt=urn:btih:<40 hex>` or a bare 40-char hex hash.
fn parse_hash(s: &str) -> Option<String> {
    let h = s.split("btih:").nth(1).unwrap_or(s);
    let h: String = h.chars().take(40).collect();
    (h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_lowercase())
}

/// The text with the hash in it, and whether finding the torrent takes the network. An address ends in `btih:<hash>` (what
/// is found there); a .torrent file is just that text.
fn source_text(s: &AddSource) -> (String, bool) {
    match s {
        AddSource::Magnet(m) | AddSource::Url(m) => (m.clone(), true),
        AddSource::FileBytes(b) => (String::from_utf8_lossy(b).into_owned(), false),
    }
}

#[async_trait]
impl TorrentEngine for FakeEngine {
    async fn add(&self, req: AddRequest) -> Result<TorrentId> {
        while self.hold_adds.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        if let Some(why) = self.fail_adds.lock().unwrap().clone() {
            return Err(EngineError::Backend(why));
        }
        use std::sync::atomic::Ordering::SeqCst;
        if self.time_out_adds.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok() {
            return Err(EngineError::Timeout);
        }
        let (m, network) = source_text(&req.source);
        if network && self.held() {
            return Err(EngineError::Blocked);
        }
        let hash = parse_hash(&m).ok_or_else(|| EngineError::InvalidInput("bad magnet".into()))?;
        let id = TorrentId(hash.clone());
        let mut g = self.inner.lock().unwrap();
        g.torrents.entry(id.clone()).or_insert_with(|| Entry {
            stats: TorrentStats {
                id: id.clone(),
                name: format!("fake-{}", &hash[..8]),
                state: if req.paused || self.held() { TorrentState::Paused } else { TorrentState::Downloading },
                error: None,
                error_detail: None,
                total_bytes: FAKE_TOTAL,
                progress_bytes: 0,
                received_data: false,
                uploaded_bytes: 0,
                down_bps: 0,
                up_bps: 0,
                peers_live: 0,
                eta_secs: None,
                tracker: Some("tracker.example.org".into()),
            },
            files: vec![FileDetails { index: 0, path: "file.bin".into(), size: FAKE_TOTAL, progress_bytes: 0, selected: true }],
            output_dir: req.output_dir.clone(),
        });
        Ok(id)
    }

    /// Deterministic bytes (`byte[i] = i*7 + file`), only for files up to 16 MiB.
    async fn open_file(&self, id: &TorrentId, file: usize) -> Result<OpenFile> {
        let g = self.inner.lock().unwrap();
        let e = g.torrents.get(id).ok_or(EngineError::NotFound)?;
        let size = e.files.get(file).ok_or(EngineError::NotFound)?.size;
        if size > 16 << 20 {
            return Err(EngineError::InvalidInput("fake files over 16 MiB cannot be opened".into()));
        }
        let bytes: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(7) as u8).wrapping_add(file as u8)).collect();
        Ok(OpenFile { len: size, reader: Box::new(std::io::Cursor::new(bytes)) })
    }

    async fn list(&self) -> Result<Vec<TorrentStats>> {
        Ok(self.inner.lock().unwrap().torrents.values().map(|e| e.stats.clone()).collect())
    }

    async fn details(&self, id: &TorrentId) -> Result<TorrentDetails> {
        let g = self.inner.lock().unwrap();
        let e = g.torrents.get(id).ok_or(EngineError::NotFound)?;
        let peers = (0..e.stats.peers_live.min(30))
            .map(|i| PeerInfo {
                addr: format!("203.0.113.{}:{}", i + 1, 51000 + i),
                client: Some(["qBittorrent 5.1", "Transmission 4.0", "rqbit 9.0"][(i % 3) as usize].to_string()),
                transport: if i % 4 == 0 { "utp" } else { "tcp" }.to_string(),
                downloaded_bytes: e.stats.progress_bytes / (u64::from(i) + 2),
                uploaded_bytes: e.stats.uploaded_bytes / (u64::from(i) + 3),
                country: Some(["US", "NL", "DE", "BR", "JP"][(i % 5) as usize].to_string()),
            })
            .collect();
        Ok(TorrentDetails {
            stats: e.stats.clone(),
            files: e.files.clone(),
            peers,
            trackers: vec!["https://tracker.example.org/announce".into(), "udp://open.example.net:1337/announce".into()],
            save_path: e.output_dir.as_ref().map_or_else(|| "C:\\Fake\\Downloads".into(), |p| p.to_string_lossy().into_owned()),
        })
    }

    async fn inspect(&self, source: AddSource) -> Result<TorrentPreview> {
        let (m, network) = source_text(&source);
        if network && self.held() {
            return Err(EngineError::Blocked);
        }
        let hash = parse_hash(&m).ok_or_else(|| EngineError::InvalidInput("bad magnet".into()))?;
        Ok(TorrentPreview {
            id: TorrentId(hash.clone()),
            name: format!("fake-{}", &hash[..8]),
            total_bytes: FAKE_TOTAL,
            files: vec![PreviewFile { index: 0, path: "file.bin".into(), size: FAKE_TOTAL }],
        })
    }

    async fn pause(&self, id: &TorrentId) -> Result<()> {
        // Like the real engine: pausing something that is already paused is an error.
        if self.inner.lock().unwrap().torrents.get(id).is_some_and(|e| e.stats.state == TorrentState::Paused) {
            return Err(EngineError::Backend("torrent is already paused".into()));
        }
        self.set_state(id, |s| matches!(s, TorrentState::Downloading | TorrentState::Seeding), TorrentState::Paused)
    }

    async fn resume(&self, id: &TorrentId) -> Result<()> {
        if self.fail_resumes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(EngineError::Backend("the engine is restarting".into()));
        }
        if self.held() {
            return Err(EngineError::Blocked);
        }
        let mut g = self.inner.lock().unwrap();
        let e = g.torrents.get_mut(id).ok_or(EngineError::NotFound)?;
        // Like the real engine: resuming something that is already running is an error, so callers must check.
        if e.stats.state != TorrentState::Paused {
            return Err(EngineError::Backend("torrent is not paused".into()));
        }
        e.stats.state = if e.stats.progress_bytes == e.stats.total_bytes { TorrentState::Seeding } else { TorrentState::Downloading };
        Ok(())
    }

    async fn remove(&self, id: &TorrentId, _delete_files: bool) -> Result<()> {
        self.inner.lock().unwrap().torrents.remove(id).map(|_| ()).ok_or(EngineError::NotFound)
    }

    async fn recheck(&self, id: &TorrentId) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if !g.torrents.contains_key(id) {
            return Err(EngineError::NotFound);
        }
        g.rechecks.push(id.clone());
        Ok(())
    }

    async fn relocate(&self, id: &TorrentId, dest: &std::path::Path) -> Result<()> {
        self.inner.lock().unwrap().moves.push(id.clone());
        if let Some(why) = self.fail_moves.lock().unwrap().clone() {
            return Err(EngineError::Backend(why));
        }
        while self.hold_moves.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let mut g = self.inner.lock().unwrap();
        g.torrents.get_mut(id).ok_or(EngineError::NotFound)?.output_dir = Some(dest.to_path_buf());
        Ok(())
    }

    async fn set_files(&self, id: &TorrentId, selected: Vec<usize>, confirmation: Option<super::FileDeletion>) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        let e = g.torrents.get_mut(id).ok_or(EngineError::NotFound)?;
        let repair = confirmation.is_some();
        if let Some(c) = confirmation {
            c.validate(e.files.iter().filter(|f| f.selected).map(|f| f.index), &selected.iter().copied().collect())?;
        }
        for f in &mut e.files {
            f.selected = selected.contains(&f.index);
        }
        if repair {
            g.rechecks.push(id.clone());
        }
        Ok(())
    }

    async fn set_torrent_limits(&self, id: &TorrentId, limits: Limits) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if !g.torrents.contains_key(id) {
            return Err(EngineError::NotFound);
        }
        g.torrent_limits.insert(id.clone(), limits);
        Ok(())
    }

    async fn set_live_limits(&self, id: &TorrentId, limits: Limits) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if !g.torrents.contains_key(id) {
            return Err(EngineError::NotFound);
        }
        g.live_limits.insert(id.clone(), limits);
        Ok(())
    }

    async fn set_limits(&self, limits: Limits) -> Result<()> {
        self.inner.lock().unwrap().limits = limits;
        Ok(())
    }

    async fn set_network(&self, cfg: NetworkConfig) -> Result<()> {
        #[cfg(test)]
        if self.reject_network.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(EngineError::Backend("port in use".into()));
        }
        self.inner.lock().unwrap().network = cfg;
        Ok(())
    }

    async fn network_status(&self) -> Result<NetworkStatus> {
        let n = self.inner.lock().unwrap().network.clone();
        Ok(NetworkStatus { listen_port: n.proxy.is_none().then(|| n.listen_port.unwrap_or(51413)) })
    }

    fn set_held(&self, held: bool) {
        self.held.store(held, std::sync::atomic::Ordering::SeqCst);
    }

    fn held_back(&self) -> Vec<TorrentId> {
        self.held_back.lock().unwrap().clone()
    }

    fn held(&self) -> bool {
        self.held.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn magnet() -> AddRequest {
        AddRequest::new(AddSource::Magnet(format!("magnet:?xt=urn:btih:{}", HASH.to_uppercase())))
    }

    #[tokio::test]
    async fn add_is_idempotent_and_id_is_lowercase_hash() {
        let e = FakeEngine::new();
        let a = e.add(magnet()).await.unwrap();
        let b = e.add(magnet()).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(a.0, HASH);
        assert_eq!(e.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn lifecycle_download_pause_resume_seed_remove() {
        let e = FakeEngine::new();
        let id = e.add(magnet()).await.unwrap();
        e.advance(&id, 400);
        e.pause(&id).await.unwrap();
        e.advance(&id, 400); // ignored while paused
        assert_eq!(e.details(&id).await.unwrap().stats.progress_bytes, 400);
        e.resume(&id).await.unwrap();
        e.advance(&id, 10_000);
        assert_eq!(e.details(&id).await.unwrap().stats.state, TorrentState::Seeding);
        e.remove(&id, false).await.unwrap();
        assert!(matches!(e.details(&id).await, Err(EngineError::NotFound)));
    }

    #[tokio::test]
    async fn rejects_garbage_and_applies_limits_and_files() {
        let e = FakeEngine::new();
        assert!(matches!(
            e.add(AddRequest::new(AddSource::Magnet("nope".into()))).await,
            Err(EngineError::InvalidInput(_))
        ));
        let id = e.add(magnet()).await.unwrap();
        e.set_files(&id, vec![], None).await.unwrap();
        assert!(!e.details(&id).await.unwrap().files[0].selected);
        let l = Limits { down_bps: Some(1), up_bps: None };
        e.set_limits(l).await.unwrap();
        assert_eq!(e.limits(), l);
    }
}
