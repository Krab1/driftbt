//! Turns settings into engine networking, and keeps the IP filter lists fresh.
//!
//! Lists are downloaded and validated here (see `ipfilter_source`), merged into one normalised file, and
//! handed to the engine, which can only load a list when its session starts. So a changed list means a
//! session restart, which the engine does while keeping its torrents.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::engine::{Result as EngineResult, TorrentEngine};
use crate::ipfilter::{self, Ranges};
use crate::ipfilter_source::{self, Caps};
use crate::jsonfile;
use crate::model::NetworkConfig;
use crate::settings::{IpFilterSettings, IpList, Settings};

/// Downloaded lists older than this are fetched again.
const REFRESH_AFTER_SECS: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListState {
    pub ranges: usize,
    /// Unix seconds of the last successful load.
    pub updated_at: u64,
    /// Plain-language reason the last attempt failed; the previous good copy stays in use.
    pub error: Option<String>,
    /// The list came over plain http.
    pub insecure: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct StateFile {
    alternate: bool,
    list_slots: BTreeMap<String, bool>,
    sources: BTreeMap<String, u64>,
    lists: BTreeMap<String, ListState>,
    active_hash: Option<u64>,
    /// Ranges in the merged list, so showing the number doesn't take reading the whole list. Missing in an older file.
    active_ranges: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FilterStatus {
    pub enabled: bool,
    /// Merged ranges currently handed to the engine.
    pub active_ranges: usize,
    pub lists: BTreeMap<String, ListState>,
}

pub struct IpFilterService {
    dir: PathBuf,
    state: Mutex<StateFile>,
}

/// Ids become file names, so only a safe alphabet is allowed.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

fn is_url(source: &str) -> bool {
    let l = source.trim_start().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

impl IpFilterService {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let state = std::fs::read(dir.join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(jsonfile::strip_bom(&b)).ok())
            .unwrap_or_default();
        Self { dir, state: Mutex::new(state) }
    }

    fn list_path(&self, id: &str, alternate: bool) -> PathBuf {
        self.dir.join(if alternate { "lists-next" } else { "lists" }).join(format!("{id}.txt"))
    }

    fn active_path(&self, alternate: bool) -> PathBuf {
        self.dir.join(if alternate { "active-next.txt" } else { "active.txt" })
    }

    fn published(&self, st: &StateFile) -> Option<PathBuf> {
        let path = self.active_path(st.alternate);
        // A legacy installation may have active.txt but no saved count.
        (st.active_ranges != Some(0) && path.exists()).then_some(path)
    }

    pub fn active_file(&self, cfg: &IpFilterSettings) -> Option<PathBuf> {
        if !cfg.enabled {
            return None;
        }
        self.published(&self.state.lock().unwrap())
    }

    pub fn status(&self, cfg: &IpFilterSettings) -> FilterStatus {
        let st = self.state.lock().unwrap();
        let active_ranges = if cfg.enabled {
            self.published(&st).map_or(0, |path| st.active_ranges.unwrap_or_else(|| {
                std::fs::read_to_string(path).map(|t| ipfilter::parse(&t).ranges.len()).unwrap_or(0)
            }))
        } else {
            0
        };
        FilterStatus { enabled: cfg.enabled, active_ranges, lists: st.lists.clone() }
    }

    /// Write only to an inactive slot. Until state.json is committed, even a session
    /// rebuilt after a failed port bind still reads the last accepted generation.
    async fn load_one(&self, st: &mut StateFile, list: &IpList, force: bool, now: u64) -> std::io::Result<Ranges> {
        let id = &list.id;
        let source = list.source.trim();
        let key = fnv(source);
        let same = st.sources.get(id) == Some(&key);
        let old = st.lists.get(id).cloned().unwrap_or_default();
        let slot = st.list_slots.get(id).copied().unwrap_or(false);
        let path = self.list_path(id, slot);
        let cached = if same && old.updated_at > 0 {
            match std::fs::read_to_string(&path) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        if !force && is_url(source) && now.saturating_sub(old.updated_at) < REFRESH_AFTER_SECS {
            if let Some(text) = &cached {
                return Ok(ipfilter_source::validate(text).map_err(std::io::Error::other)?.ranges);
            }
        }
        let result = if is_url(source) {
            ipfilter_source::fetch(source, Caps::default()).await.map(|f| (f.parsed, f.insecure))
        } else {
            ipfilter_source::from_file(Path::new(source), Caps::default()).map(|p| (p, false))
        };
        match result {
            Ok((parsed, insecure)) => {
                let text = parsed.ranges.to_list_text();
                if cached.as_ref() != Some(&text) {
                    let next = if path.exists() { !slot } else { slot };
                    jsonfile::write_atomic(&self.list_path(id, next), text.as_bytes())?;
                    st.list_slots.insert(id.clone(), next);
                }
                st.sources.insert(id.clone(), key);
                st.lists.insert(id.clone(), ListState { ranges: parsed.ranges.len(), updated_at: now, error: None, insecure });
                Ok(parsed.ranges)
            }
            Err(e) => {
                if let Some(text) = cached {
                    let ranges = ipfilter_source::validate(&text).map_err(std::io::Error::other)?.ranges;
                    st.lists.insert(id.clone(), ListState { error: Some(e.to_string()), ..old });
                    return Ok(ranges);
                }
                // A missing known-good cache is not a request to drop its ranges.
                if old.updated_at > 0 && (same || !st.sources.contains_key(id)) {
                    return Err(std::io::Error::other(e));
                }
                st.lists.insert(id.clone(), ListState { error: Some(e.to_string()), ..Default::default() });
                st.sources.insert(id.clone(), key);
                Ok(Ranges::default())
            }
        }
    }

    async fn prepare(&self, cfg: &IpFilterSettings, force: bool, now: u64) -> std::io::Result<Candidate> {
        let mut st = self.state.lock().unwrap().clone();
        let mut all = Ranges::default();
        for list in cfg.lists.iter().filter(|l| cfg.enabled && l.enabled && safe_id(&l.id)) {
            let ranges = self.load_one(&mut st, list, force, now).await?;
            all = all.union(&ranges);
        }
        let active_file = if all.is_empty() {
            st.active_hash = None;
            None
        } else {
            let text = all.to_list_text();
            let path = self.active_path(st.alternate);
            if !std::fs::read(&path).is_ok_and(|b| b == text.as_bytes()) {
                // Always switch slots, including on first use. Otherwise a rejected
                // first candidate would look like a legacy active.txt on restart.
                st.alternate = !st.alternate;
                jsonfile::write_atomic(&self.active_path(st.alternate), text.as_bytes())?;
            }
            st.active_hash = Some(fnv(&text));
            Some(self.active_path(st.alternate))
        };
        st.active_ranges = Some(all.len());
        let gone: Vec<_> = st.lists.keys().filter(|id| !cfg.lists.iter().any(|l| &l.id == *id)).cloned().collect();
        for id in &gone {
            st.lists.remove(id);
            st.sources.remove(id);
            st.list_slots.remove(id);
        }
        Ok(Candidate { state: st, active_file, gone })
    }

    fn commit(&self, candidate: Candidate) -> std::io::Result<Refreshed> {
        let Candidate { state, active_file, gone } = candidate;
        let mut st = self.state.lock().unwrap();
        let changed = state.active_hash != st.active_hash;
        jsonfile::write_atomic(&self.dir.join("state.json"), &serde_json::to_vec_pretty(&state).map_err(std::io::Error::other)?)?;
        *st = state;
        for id in gone.iter().filter(|id| safe_id(id)) {
            for slot in [false, true] {
                let _ = std::fs::remove_file(self.list_path(id, slot));
            }
        }
        Ok(Refreshed { active_file, changed })
    }

    #[cfg(test)]
    async fn refresh(&self, cfg: &IpFilterSettings, force: bool, now: u64) -> std::io::Result<Refreshed> {
        self.commit(self.prepare(cfg, force, now).await?)
    }
}

pub(crate) struct Candidate {
    state: StateFile,
    active_file: Option<PathBuf>,
    gone: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Refreshed {
    pub active_file: Option<PathBuf>,
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    /// Use what is on disk.
    No,
    /// Fetch lists that are older than a week.
    IfDue,
    /// Fetch everything now.
    Force,
}

pub fn network_config(s: &Settings, active_filter: Option<PathBuf>) -> NetworkConfig {
    NetworkConfig {
        listen_port: s.listen_port,
        upnp: s.upnp,
        dht: s.dht,
        proxy: s.proxy.clone().filter(|p| !p.trim().is_empty()),
        blocklist_file: active_filter,
    }
}

pub struct NetControl {
    engine: Arc<dyn TorrentEngine>,
    filter: IpFilterService,
    pub(crate) updates: tokio::sync::Mutex<()>,
}

impl NetControl {
    pub fn new(engine: Arc<dyn TorrentEngine>, filter_dir: impl Into<PathBuf>) -> Self {
        Self { engine, filter: IpFilterService::new(filter_dir), updates: Default::default() }
    }

    pub fn filter_status(&self, s: &Settings) -> FilterStatus {
        self.filter.status(&s.ip_filter)
    }

    pub(crate) async fn prepare(&self, s: &Settings, refresh: Refresh, now: u64) -> EngineResult<Option<Candidate>> {
        if !s.ip_filter.enabled || refresh == Refresh::No {
            return Ok(None);
        }
        self.filter.prepare(&s.ip_filter, refresh == Refresh::Force, now).await
            .map(Some).map_err(filter_error)
    }

    pub(crate) async fn activate(&self, s: &Settings, candidate: Option<Candidate>) -> EngineResult<FilterStatus> {
        let previous = self.filter.active_file(&s.ip_filter);
        let active = candidate.as_ref().map_or_else(|| previous.clone(), |c| c.active_file.clone());
        self.engine.set_network(network_config(s, active)).await?;
        if let Some(c) = candidate {
            if let Err(e) = self.filter.commit(c) {
                self.engine.set_network(network_config(s, previous)).await?;
                return Err(filter_error(e));
            }
        }
        Ok(self.filter.status(&s.ip_filter))
    }

    pub(crate) async fn apply(&self, s: &Settings, refresh: Refresh, now: u64) -> EngineResult<FilterStatus> {
        let candidate = self.prepare(s, refresh, now).await?;
        self.activate(s, candidate).await
    }
}

fn filter_error(e: std::io::Error) -> crate::engine::EngineError {
    crate::engine::EngineError::Backend(format!("couldn't publish the IP filter: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fake::FakeEngine;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("drift-netctl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn list(id: &str, source: &Path) -> IpList {
        IpList { id: id.into(), name: id.into(), source: source.display().to_string(), enabled: true }
    }

    fn cfg(lists: Vec<IpList>) -> IpFilterSettings {
        IpFilterSettings { enabled: true, lists }
    }

    #[tokio::test]
    async fn merges_enabled_lists_into_one_normalised_file() {
        let d = dir("merge");
        std::fs::write(d.join("a.dat"), "001.002.003.000 - 001.002.003.255 , 000 , A\n").unwrap();
        std::fs::write(d.join("b.txt"), "Bee:5.5.5.0-5.5.5.255\n").unwrap();
        let svc = IpFilterService::new(d.join("f"));
        let c = cfg(vec![list("a", &d.join("a.dat")), list("b", &d.join("b.txt"))]);
        let r = svc.refresh(&c, false, 1000).await.unwrap();
        let file = r.active_file.expect("active file");
        assert!(r.changed);
        let merged = ipfilter::parse(&std::fs::read_to_string(&file).unwrap()).ranges;
        assert!(merged.contains("1.2.3.9".parse().unwrap()) && merged.contains("5.5.5.5".parse().unwrap()));
        assert_eq!(svc.status(&c).active_ranges, 2);
        // The state file of an older Drift has no count.
        std::fs::copy(&file, d.join("f/active.txt")).unwrap();
        std::fs::remove_file(d.join("f/state.json")).unwrap();
        assert_eq!(IpFilterService::new(d.join("f")).status(&c).active_ranges, 2);

        // unchanged lists: same file, nothing for the engine to reload
        assert!(!svc.refresh(&c, false, 2000).await.unwrap().changed);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_failing_list_keeps_its_last_good_copy_and_reports_why() {
        let d = dir("fail");
        let src = d.join("a.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        let svc = IpFilterService::new(d.join("f"));
        let c = cfg(vec![list("a", &src)]);
        assert!(svc.refresh(&c, false, 10).await.unwrap().active_file.is_some());

        std::fs::write(&src, "garbage only\n").unwrap();
        let r = svc.refresh(&c, true, 20).await.unwrap();
        assert!(r.active_file.is_some(), "the previous good copy is still in use");
        assert!(!r.changed);
        let st = svc.status(&c);
        assert!(st.lists["a"].error.as_deref().unwrap().contains("no usable entries"), "{:?}", st.lists["a"]);
        assert_eq!(st.lists["a"].ranges, 1, "the good copy's size is still reported");

        std::fs::remove_file(&src).unwrap();
        assert!(svc.refresh(&c, true, 30).await.unwrap().active_file.is_some(), "a missing file doesn't drop the filter either");
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn disabled_filter_or_nothing_usable_means_no_file_and_unsafe_ids_are_ignored() {
        let d = dir("off");
        let src = d.join("a.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        let svc = IpFilterService::new(d.join("f"));
        let mut c = cfg(vec![list("a", &src), list("../escape", &src)]);
        assert!(svc.refresh(&c, false, 1).await.unwrap().active_file.is_some());
        assert!(!d.join("escape.txt").exists() && !d.join("f").join("escape.txt").exists());

        c.enabled = false;
        let r = svc.refresh(&c, false, 2).await.unwrap();
        assert_eq!(r, Refreshed { active_file: None, changed: true });
        assert!(svc.active_file(&c).is_none());

        c.enabled = true;
        c.lists[0].enabled = false;
        assert!(svc.refresh(&c, false, 3).await.unwrap().active_file.is_none(), "no enabled lists, nothing to filter");
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn reusing_an_id_for_a_different_source_never_uses_the_old_ranges() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let d = dir("new-source");
        let src = d.join("a.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        let engine = Arc::new(FakeEngine::new());
        let net = NetControl::new(engine.clone(), d.join("f"));
        let mut s = Settings { ip_filter: cfg(vec![list("a", &src)]), ..Default::default() };
        net.apply(&s, Refresh::Force, 1).await.unwrap();
        s.ip_filter.enabled = false;
        s.ip_filter.lists.clear();
        net.apply(&s, Refresh::IfDue, 2).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}/list", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n1.2.3.0/24\n").await.unwrap();
        });
        s.ip_filter = cfg(vec![IpList { id: "a".into(), name: "a".into(), source, enabled: true }]);
        net.apply(&s, Refresh::IfDue, 3).await.unwrap();
        let text = std::fs::read_to_string(engine.network().blocklist_file.unwrap()).unwrap();
        assert!(text.contains("1.2.3.0") && !text.contains("9.9.9.0"));
        server.await.unwrap();
        s.ip_filter.lists[0].source = d.join("missing.txt").display().to_string();
        let status = net.apply(&s, Refresh::IfDue, 4).await.unwrap();
        assert_eq!(status.active_ranges, 0);
        assert!(status.lists["a"].error.is_some());
        assert!(engine.network().blocklist_file.is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn removed_lists_lose_their_cache() {
        let d = dir("gc");
        let src = d.join("a.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        let svc = IpFilterService::new(d.join("f"));
        svc.refresh(&cfg(vec![list("a", &src)]), false, 1).await.unwrap();
        assert!(d.join("f/lists/a.txt").exists());
        svc.refresh(&cfg(vec![]), false, 2).await.unwrap();
        assert!(!d.join("f/lists/a.txt").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn state_survives_a_restart_so_an_unchanged_list_is_not_reloaded() {
        let d = dir("persist");
        let src = d.join("a.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        let c = cfg(vec![list("a", &src)]);
        let first = IpFilterService::new(d.join("f"));
        assert!(first.refresh(&c, false, 1).await.unwrap().changed);
        let second = IpFilterService::new(d.join("f"));
        assert!(!second.refresh(&c, false, 2).await.unwrap().changed);
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn locked_cache_never_publishes_a_partial_or_empty_filter() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = dir("locked-cache");
        let src = d.join("a.txt");
        let other = d.join("b.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        std::fs::write(&other, "1.2.3.0/24\n").unwrap();
        let engine = Arc::new(FakeEngine::new());
        let net = NetControl::new(engine.clone(), d.join("f"));
        let mut s = Settings { ip_filter: cfg(vec![list("a", &src)]), ..Default::default() };
        for count in 1..=2 {
            if count == 2 {
                s.ip_filter.lists.push(list("b", &other));
            }
            net.apply(&s, Refresh::Force, 1).await.unwrap();
            let file = engine.network().blocklist_file.unwrap();
            let original = std::fs::read(&file).unwrap();
            let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(d.join("f/lists/a.txt")).unwrap();
            assert!(net.apply(&s, Refresh::Force, 2).await.is_err());
            assert_eq!(net.filter_status(&s).active_ranges, count);
            assert_eq!(std::fs::read(&file).unwrap(), original);
            drop(lock);
            assert_eq!(net.apply(&s, Refresh::Force, 3).await.unwrap().active_ranges, count);
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn rejected_network_change_preserves_previous_ranges_status_and_cache() {
        let d = dir("network-rollback");
        let src = d.join("a.txt");
        let other = d.join("b.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        std::fs::write(&other, "1.2.3.0/24\n").unwrap();
        let engine = Arc::new(FakeEngine::new());
        let net = NetControl::new(engine.clone(), d.join("f"));
        let s = Settings { ip_filter: cfg(vec![list("a", &src)]), ..Default::default() };
        engine.reject_network.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(net.apply(&s, Refresh::Force, 1).await.is_err());
        assert_eq!(IpFilterService::new(d.join("f")).active_file(&s.ip_filter), None);
        engine.reject_network.store(false, std::sync::atomic::Ordering::Relaxed);
        let before = net.apply(&s, Refresh::Force, 1).await.unwrap();
        let file = engine.network().blocklist_file.unwrap();
        let original = std::fs::read(&file).unwrap();
        let proposed = Settings { ip_filter: cfg(vec![list("b", &other)]), listen_port: Some(8888), ..Default::default() };
        engine.reject_network.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(net.apply(&proposed, Refresh::IfDue, 2).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), original);
        assert_eq!(net.filter_status(&s), before);
        assert!(d.join("f/lists/a.txt").exists());
        let restart = IpFilterService::new(d.join("f"));
        assert_eq!(restart.status(&s.ip_filter), before);
        assert_eq!(restart.active_file(&s.ip_filter), Some(file));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_failed_merge_is_retried_even_with_the_same_ranges() {
        let d = dir("retry-merge");
        let src = d.join("source.txt");
        let engine = Arc::new(FakeEngine::new());
        let net = NetControl::new(engine.clone(), d.join("f"));
        let s = Settings { ip_filter: cfg(vec![list("a", &src)]), ..Default::default() };
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        net.apply(&s, Refresh::Force, 1).await.unwrap();
        let file = engine.network().blocklist_file.unwrap();
        // Refuse the atomic write without depending on the platform's file sharing rules.
        let tmp = d.join("f/active.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        std::fs::write(&src, "9.9.9.0/24\n1.2.3.0/24\n").unwrap();
        assert!(net.apply(&s, Refresh::Force, 2).await.is_err());
        assert_eq!(net.filter_status(&s).active_ranges, 1);
        assert!(!std::fs::read_to_string(&file).unwrap().contains("1.2.3.0"));
        std::fs::remove_dir(tmp).unwrap();
        assert_eq!(net.apply(&s, Refresh::Force, 3).await.unwrap().active_ranges, 2);
        assert!(std::fs::read_to_string(engine.network().blocklist_file.unwrap()).unwrap().contains("1.2.3.0"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn apply_hands_the_engine_the_port_proxy_and_filter_file() {
        let d = dir("apply");
        let src = d.join("a.txt");
        std::fs::write(&src, "9.9.9.0/24\n").unwrap();
        let engine = Arc::new(FakeEngine::new());
        let nc = NetControl::new(engine.clone(), d.join("f"));
        let mut s = Settings { listen_port: Some(6881), upnp: true, dht: false, proxy: Some("socks5://127.0.0.1:1080".into()), ..Settings::default() };
        s.ip_filter = cfg(vec![list("a", &src)]);
        let st = nc.apply(&s, Refresh::Force, 5).await.unwrap();
        let n = engine.network();
        assert_eq!((n.listen_port, n.upnp, n.dht), (Some(6881), true, false));
        assert_eq!(n.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
        assert_eq!(n.blocklist_file, Some(d.join("f").join("active-next.txt")));
        assert_eq!(st.active_ranges, 1);

        s.ip_filter.enabled = false;
        s.proxy = Some("   ".into());
        nc.apply(&s, Refresh::No, 6).await.unwrap();
        let n = engine.network();
        assert_eq!((n.blocklist_file, n.proxy), (None, None), "blank proxy and a disabled filter are dropped");
        let _ = std::fs::remove_dir_all(d);
    }
}
