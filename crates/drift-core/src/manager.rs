//! Orchestrates the engine with everything it doesn't know about: the download queue, categories and
//! tags, and seeding goals. The app talks to the manager, never to the engine directly.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::engine::{EngineError, Result, TorrentEngine};
use crate::guard::{self, Adapter, Guard, Verdict};
use crate::library::{Library, MetaStore, PendingAdd, TorrentMeta};
use crate::bandwidth;
use crate::model::{AddRequest, AddSource, Limits, Priority, TorrentId, TorrentState, TorrentStats, TorrentView};
use crate::queue::{self, Move};
use crate::rules::{self, Goal};
use crate::settings::Settings;

pub type SharedSettings = Arc<Mutex<Settings>>;

/// Metadata is saved at once when it changes shape, and at most this often for the seeding clock.
const SAVE_EVERY_SECS: u64 = 30;
const SEED_GOAL_NOTE: &str = "Seeding goal reached";
const MOVE_FAILED_NOTE: &str = "Couldn't move the files. They are still in their old folder.";
const MOVE_OFF_LIMITS_NOTE: &str = "Couldn't move the files: Drift doesn't save into its own folders or the Windows startup folder. They are still in their old folder.";
const FILES_MISSING_NOTE: &str = "Files missing. Resume to download them again, or remove the torrent";

/// The data on disk is clearly less than the last run left: all of it gone, or over 2% lost (a few pieces a crash
/// didn't flush are not "missing").
fn data_lost(seen: u64, now: u64) -> bool {
    seen > 0 && (now == 0 || now.saturating_mul(100) < seen.saturating_mul(98))
}
use crate::settings::MAX_LIMIT_KIB;

fn kib_limits(down_kib: u32, up_kib: u32) -> Limits {
    let bps = |kib: u32| (kib > 0).then(|| kib.min(MAX_LIMIT_KIB) * 1024);
    Limits { down_bps: bps(down_kib), up_bps: bps(up_kib) }
}

/// Local time as (weekday 0 = Monday, minutes after midnight); injectable so schedules can be tested.
pub type Clock = Arc<dyn Fn() -> (u8, u16) + Send + Sync>;

fn local_clock() -> (u8, u16) {
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    (now.weekday().num_days_from_monday() as u8, (now.hour() * 60 + now.minute()) as u16)
}

/// Which speed limits are in force and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LimitsStatus {
    pub scheduled: bool,
    pub down_bps: Option<u32>,
    pub up_bps: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuardStatus {
    pub state: Verdict,
    /// Torrents the guard is holding.
    pub paused: usize,
}

struct State {
    lib: Library,
    applied_limits: Option<Limits>,
    /// Torrents the last tick left waiting for a slot.
    queued: HashSet<TorrentId>,
    last_save: Instant,
    dirty: bool,
    /// Downloads seen running. A new seed can also prove a transfer between polls via received_data.
    was_incomplete: HashSet<TorrentId>,
    /// Finished torrents waiting to be moved to the `move_on_complete` folder.
    pending_moves: Vec<TorrentId>,
    /// Short messages shown next to a torrent while it is being moved, or after a move failed.
    move_notes: std::collections::HashMap<TorrentId, String>,
    /// Torrents that just finished, waiting for the post-processing plugins (see `background::postprocess`).
    finished: Vec<TorrentId>,
    /// Adds running in the background: shown in the list at once, then replaced by the real torrent.
    adding: HashMap<TorrentId, Adding>,
    /// Torrents whose data was compared with the last run (once, after the engine's own check of the files).
    audited: HashSet<TorrentId>,
    /// Torrents whose own speed limit the engine refused, so that is logged once and not every tick.
    limit_failed: HashSet<TorrentId>,
    /// Caps the bandwidth planner gave each running torrent last round (bytes/s), download and upload.
    shares: (HashMap<TorrentId, bandwidth::Share>, HashMap<TorrentId, bandwidth::Share>),
}

/// What a waiting address is called: its site. The rest of the address can have the key of a search source in it.
fn address_name(u: &str) -> String {
    reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| "?".into())
}

/// Between two tries to fetch a magnet's details.
const LOOKUP_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);
/// Each try is twice as long as the one before, up to this: one slow peer gets to finish, and trackers aren't asked
/// every minute.
const LONGEST_LOOKUP: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// An address is one download: a search source's link can take minutes, and asking for it twice can count twice.
const ADDRESS_LOOKUP: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const SLOW_LOOKUP_NOTE: &str = "Nobody has sent this torrent's details yet. Still looking…";

/// A torrent that is being added in the background, waiting for its details.
struct Adding {
    name: String,
    /// Plain-language reason it failed; the row stays so it can be retried or removed.
    error: Option<String>,
    error_detail: Option<String>,
    /// A whole try went by with nobody sending its details; it keeps trying, and the row says so.
    slow: bool,
    /// The user paused it while it was still waiting: it is paused as soon as it exists.
    paused: bool,
    /// Wakes the background task to try again after a failure.
    retry: Arc<tokio::sync::Notify>,
    /// Ends with the id the torrent really got.
    task: Option<tokio::task::JoinHandle<Option<TorrentId>>>,
}

/// The info-hash (40 hex digits) of a magnet link or a bare hash; `None` for anything else, base32 hashes included.
fn magnet_hash(s: &str) -> Option<String> {
    let s = s.trim().to_ascii_lowercase();
    let hex = |h: &str| {
        if h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(h.to_string())
        } else {
            base32_to_hex(h)
        }
    };
    if let Some(h) = hex(&s) {
        return Some(h);
    }
    let query = s.strip_prefix("magnet:?")?;
    query.split('&').find_map(|kv| kv.strip_prefix("xt=urn:btih:")).and_then(hex)
}

/// The 40-digit hex form of a 32-letter base32 info-hash (the other way magnet links write it).
fn base32_to_hex(h: &str) -> Option<String> {
    if h.len() != 32 {
        return None;
    }
    let (mut bits, mut nbits, mut out) = (0u32, 0u32, String::with_capacity(40));
    for c in h.bytes() {
        let v = match c {
            b'a'..=b'z' => c - b'a',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | u32::from(v);
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push_str(&format!("{:02x}", (bits >> nbits) & 0xff));
        }
    }
    (out.len() == 40).then_some(out)
}

/// The `dn=` name of a magnet link, if it has one.
fn magnet_name(s: &str) -> Option<String> {
    let query = s.trim().strip_prefix("magnet:?")?;
    let raw = query.split('&').find_map(|kv| kv.strip_prefix("dn="))?;
    let mut bytes = Vec::with_capacity(raw.len());
    let b = raw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => bytes.push(b' '),
            b'%' if i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => {
                bytes.push(u8::from_str_radix(&raw[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 2;
            }
            c => bytes.push(c),
        }
        i += 1;
    }
    let name = String::from_utf8_lossy(&bytes).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// What a post-processing plugin is told about a finished torrent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finished {
    pub id: TorrentId,
    pub name: String,
    /// The folder the torrent is saved in; `files` are relative to it.
    pub save_path: String,
    pub files: Vec<FinishedFile>,
    pub category: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FinishedFile {
    pub path: String,
    pub size: u64,
}

pub struct Manager {
    engine: Arc<dyn TorrentEngine>,
    store: Arc<dyn MetaStore>,
    settings: SharedSettings,
    clock: Clock,
    guard: Mutex<Guard>,
    state: Mutex<State>,
    /// Held by the one task that works through `pending_moves`.
    mover: tokio::sync::Mutex<()>,
}

/// While a torrent is checked, its progress counts verified bytes: all of them is not yet a finished download.
fn complete(t: &TorrentStats) -> bool {
    t.state != TorrentState::Checking && t.total_bytes > 0 && t.progress_bytes >= t.total_bytes
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub const MAX_TAGS: usize = 12;
pub const MAX_TAG_LEN: usize = 32;

fn clean_tags(tags: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_TAG_LEN).collect();
        if !t.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&t) || o.to_lowercase() == t.to_lowercase()) {
            out.push(t);
        }
    }
    out.truncate(MAX_TAGS);
    out
}

fn next_position(lib: &Library) -> u64 {
    lib.values().map(|m| m.position).max().map_or(1, |p| p + 1)
}

/// A torrent's bookkeeping, started (last in the queue) if it has none yet.
fn meta_mut<'a>(lib: &'a mut Library, id: &TorrentId) -> &'a mut TorrentMeta {
    let position = next_position(lib);
    lib.entry(id.clone()).or_insert_with(|| TorrentMeta { position, added_at: now_secs(), ..Default::default() })
}

impl Manager {
    pub fn new(engine: Arc<dyn TorrentEngine>, store: Arc<dyn MetaStore>, settings: SharedSettings) -> Self {
        Self::with_clock(engine, store, settings, Arc::new(local_clock))
    }

    pub fn with_clock(engine: Arc<dyn TorrentEngine>, store: Arc<dyn MetaStore>, settings: SharedSettings, clock: Clock) -> Self {
        let lib = store.load();
        // Told apart from "nothing ran yet": the engine may have been started held, and torrents the guard paused in an
        // earlier run are still its own to resume. The first check decides.
        let mut lib = lib;
        let held_back = engine.held_back();
        for id in &held_back {
            // As if the guard had paused them: the engine did it in its place.
            let m = meta_mut(&mut lib, id);
            (m.guard_paused, m.user_paused) = (true, true);
        }
        if !held_back.is_empty() {
            if let Err(e) = store.save(&lib) {
                eprintln!("library save failed: {e}");
            }
        }
        let guard = Guard::carried_over(engine.held(), lib.iter().filter(|(_, m)| m.guard_paused).map(|(id, _)| id.clone()).collect());
        let state = State { lib, applied_limits: None, queued: HashSet::new(), last_save: Instant::now(), dirty: false, was_incomplete: HashSet::new(), pending_moves: Vec::new(), move_notes: Default::default(), finished: Vec::new(), adding: HashMap::new(), audited: HashSet::new(), limit_failed: HashSet::new(), shares: Default::default() };
        Self { engine, store, settings, clock, guard: Mutex::new(guard), state: Mutex::new(state), mover: Default::default() }
    }

    fn guard_tripped(&self) -> bool {
        self.guard.lock().unwrap().tripped()
    }

    /// Speed limits for the current local time (a schedule slot wins over the global limits).
    pub fn limits_status(&self) -> LimitsStatus {
        let (weekday, minute) = (self.clock)();
        let (l, scheduled) = self.settings.lock().unwrap().limits_at(weekday, minute);
        LimitsStatus { scheduled, down_bps: l.down_bps, up_bps: l.up_bps }
    }

    /// Pushes the limits for right now to the engine when they differ from what it has.
    pub async fn sync_limits(&self) -> Result<()> {
        let (weekday, minute) = (self.clock)();
        let (want, _) = self.settings.lock().unwrap().limits_at(weekday, minute);
        if self.state.lock().unwrap().applied_limits == Some(want) {
            return Ok(());
        }
        self.engine.set_limits(want).await?;
        self.state.lock().unwrap().applied_limits = Some(want);
        Ok(())
    }

    /// Torrents doing network work right now, or that would if nothing held them: waiting in the queue, or restored paused
    /// because the engine was started held.
    async fn guarded_ids(&self) -> Result<Vec<TorrentId>> {
        let list = self.engine.list().await?;
        let st = self.state.lock().unwrap();
        let stopped = |id: &TorrentId| st.lib.get(id).is_some_and(|m| m.user_paused || m.goal_reached || m.files_missing);
        Ok(list
            .into_iter()
            .filter(|t| match t.state {
                TorrentState::Downloading | TorrentState::Seeding | TorrentState::Checking => true,
                TorrentState::Paused => !stopped(&t.id),
                _ => false,
            })
            .map(|t| t.id)
            .collect())
    }

    /// One VPN-guard check: pauses everything while the chosen adapter is missing, and (optionally)
    /// resumes exactly what it paused when the adapter returns.
    pub async fn guard_check(&self, adapters: &[Adapter]) -> Result<GuardStatus> {
        let cfg = self.settings.lock().unwrap().vpn_guard.clone();
        let v = guard::verdict(&cfg, adapters);
        let hold = v == Verdict::Unprotected;
        // First of all: from here on nothing new starts, and lookups end.
        self.engine.set_held(hold);
        let running = if hold { self.guarded_ids().await? } else { Vec::new() };
        let action = self.guard.lock().unwrap().step(v, cfg.auto_resume, &running);
        if !action.pause.is_empty() {
            // Written down, so they run again even if the app is closed before the VPN is back.
            let mut st = self.state.lock().unwrap();
            for id in &action.pause {
                meta_mut(&mut st.lib, id).guard_paused = true;
            }
            self.save(&mut st);
        }
        let _ = self.stop_many(&action.pause).await;
        if !hold {
            self.let_go(cfg.auto_resume).await?;
        }
        Ok(GuardStatus { state: v, paused: self.guard.lock().unwrap().paused_count() })
    }

    /// Resumes what the guard paused (or leaves it to the user). A torrent that can't be resumed yet, because its files are
    /// being moved or the engine is restarting, keeps its mark for the next check.
    async fn let_go(&self, auto_resume: bool) -> Result<()> {
        let marked: Vec<TorrentId> = self.state.lock().unwrap().lib.iter().filter(|(_, m)| m.guard_paused).map(|(id, _)| id.clone()).collect();
        if marked.is_empty() {
            return Ok(());
        }
        let states: HashMap<TorrentId, TorrentState> = self.engine.list().await?.into_iter().map(|t| (t.id, t.state)).collect();
        let paused: Vec<TorrentId> = marked.iter().filter(|id| states.get(id) == Some(&TorrentState::Paused)).cloned().collect();
        // Running or failed ones aren't waiting for the guard any more.
        let settled: Vec<&TorrentId> = marked.iter().filter(|id| !auto_resume || states.get(id).is_some_and(|s| *s != TorrentState::Paused)).collect();
        if !settled.is_empty() {
            let mut st = self.state.lock().unwrap();
            for id in settled {
                if let Some(m) = st.lib.get_mut(id) {
                    m.guard_paused = false;
                    m.user_paused &= !auto_resume;
                }
            }
            self.save(&mut st);
        }
        if auto_resume {
            let _ = self.resume_many(&paused).await;
        }
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    fn save(&self, st: &mut State) {
        // A failed save only costs bookkeeping; the torrents themselves are safe in the engine. `tick` tries it again.
        let saved = self.store.save(&st.lib);
        st.dirty = saved.is_err();
        if let Err(e) = saved {
            eprintln!("library save failed: {e}");
        }
        st.last_save = Instant::now();
    }

    /// What the last run left is no longer the measure: the user chose (picked other files, rechecked, or said
    /// "download again"), so the next start compares with what is there by then.
    fn forget_seen(&self, id: &TorrentId) {
        let mut st = self.state.lock().unwrap();
        st.audited.insert(id.clone());
        if let Some(m) = st.lib.get_mut(id) {
            m.progress_seen = 0;
        }
        self.save(&mut st);
    }

    /// Lets torrents run: clears a pause by the user and a "Files missing" hold. One save for all of them.
    fn release(&self, ids: &[&TorrentId]) {
        let mut st = self.state.lock().unwrap();
        for id in ids {
            let m = meta_mut(&mut st.lib, id);
            if m.files_missing {
                m.progress_seen = 0;
            }
            (m.user_paused, m.files_missing, m.guard_paused) = (false, false, false);
        }
        self.save(&mut st);
    }

    /// Changes what is kept about a torrent that is in the list. An unknown id is refused, not given an entry of its own.
    fn with_meta(&self, id: &TorrentId, f: impl FnOnce(&mut TorrentMeta)) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        f(st.lib.get_mut(id).ok_or(EngineError::NotFound)?);
        self.save(&mut st);
        Ok(())
    }

    /// Adds a torrent. The save folder comes from the category if it has one, else the request, else
    /// the default download folder. When every download slot is busy the torrent starts paused and waits.
    pub async fn add(&self, mut req: AddRequest, category: Option<String>, tags: Vec<String>) -> Result<TorrentId> {
        let s = self.settings();
        let category_dir = category
            .as_ref()
            .and_then(|c| s.categories.iter().find(|x| &x.name == c))
            .and_then(|c| c.save_path.clone());
        req.output_dir = category_dir.or(req.output_dir).or(s.download_dir.clone());
        req.folder_for_single = s.folder_for_single_files;

        if self.guard_tripped() {
            req.paused = true;
        }
        let max = s.max_active_downloads as usize;
        if max > 0 {
            let busy = self
                .engine
                .list()
                .await?
                .iter()
                .filter(|t| !complete(t) && matches!(t.state, TorrentState::Downloading | TorrentState::Checking))
                .count();
            if busy >= max {
                req.paused = true;
            }
        }

        let asked_paused = req.paused;
        let id = self.engine.add(req).await?;
        // The guard may have tripped while the details were on their way: the check above is long out of date.
        if !asked_paused && self.guard_tripped() {
            let _ = self.engine.pause(&id).await;
        }
        let mut st = self.state.lock().unwrap();
        if !st.lib.contains_key(&id) {
            let position = next_position(&st.lib);
            st.lib.insert(id.clone(), TorrentMeta { category, tags, position, added_at: now_secs(), ..Default::default() });
            self.save(&mut st);
        }
        Ok(id)
    }

    /// Adds a torrent without waiting for it: the torrent shows up in the list at once, and its details (name, files)
    /// are fetched in the background, after which it is added for real. A failure stays visible on its row.
    pub async fn add_later(self: &Arc<Self>, req: AddRequest, category: Option<String>, tags: Vec<String>) -> Result<TorrentId> {
        let (id, name, source) = match &req.source {
            AddSource::Magnet(m) => match magnet_hash(m) {
                Some(h) => (TorrentId(h.clone()), magnet_name(m).unwrap_or(h), Some(m.trim().to_string())),
                // A hash written another way: let the engine read it, and wait for it.
                None => {
                    let id = self.add(req, category, tags).await?;
                    return Ok(id);
                }
            },
            AddSource::Url(u) => {
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Err(EngineError::InvalidInput("not a web address".into()));
                }
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                u.hash(&mut h);
                (TorrentId(format!("address-{:016x}", h.finish())), address_name(u), Some(u.clone()))
            }
            // A file is read on the spot (nothing to wait for), so a bad file is refused right away.
            AddSource::FileBytes(_) => {
                let p = self.engine.inspect(req.source.clone()).await?;
                // Nothing to fetch again, so no source: the entry only says that this add never finished.
                (p.id, p.name, Some(String::new()))
            }
        };
        if self.state.lock().unwrap().adding.contains_key(&id) || self.engine.list().await?.iter().any(|t| t.id == id) {
            return Ok(id);
        }
        {
            let mut st = self.state.lock().unwrap();
            if st.adding.contains_key(&id) {
                return Ok(id);
            }
            if !st.lib.contains_key(&id) {
                let position = next_position(&st.lib);
                let pending = source.map(|source| PendingAdd { source, only_files: req.only_files.clone(), paused: req.paused });
                st.lib.insert(id.clone(), TorrentMeta { category: category.clone(), tags: tags.clone(), position, added_at: now_secs(), pending, ..Default::default() });
            }
            st.adding.insert(id.clone(), Adding { name, error: None, error_detail: None, slow: false, paused: req.paused, retry: Default::default(), task: None });
            self.save(&mut st);
        }
        self.spawn_add(id.clone(), req, category, tags);
        Ok(id)
    }

    fn spawn_add(self: &Arc<Self>, key: TorrentId, mut req: AddRequest, category: Option<String>, tags: Vec<String>) {
        if matches!(req.source, AddSource::Url(_)) {
            req.patience = ADDRESS_LOOKUP;
        }
        let me = self.clone();
        let k = key.clone();
        let retry = self.state.lock().unwrap().adding.get(&key).map(|a| a.retry.clone()).unwrap_or_default();
        let task = tokio::spawn(async move {
            let (real, known) = loop {
                // ponytail: a torrent another add brings in during this lookup counts as new; the engine would have to say.
                let before: HashSet<TorrentId> = {
                    let st = me.state.lock().unwrap();
                    if let Some(a) = st.adding.get(&k) {
                        req.paused = a.paused;
                    }
                    st.lib.keys().cloned().collect()
                };
                match me.add(req.clone(), category.clone(), tags.clone()).await {
                    Ok(real) => {
                        let known = real != k && before.contains(&real);
                        break (real, known);
                    }
                    // Not a failure: a rare magnet can take hours to be answered, so it is asked for afresh until it is.
                    Err(EngineError::Timeout) if matches!(req.source, AddSource::Magnet(_)) => {
                        req.patience = (req.patience * 2).min(LONGEST_LOOKUP);
                        if let Some(a) = me.state.lock().unwrap().adding.get_mut(&k) {
                            a.slow = true;
                        }
                        tokio::time::sleep(LOOKUP_PAUSE).await;
                    }
                    // The VPN guard holds: nobody is asked until the VPN is back.
                    Err(EngineError::Blocked) => tokio::time::sleep(LOOKUP_PAUSE).await,
                    Err(e) => {
                        let e = crate::errors::ApiError::from(e);
                        if let Some(a) = me.state.lock().unwrap().adding.get_mut(&k) {
                            a.error = Some(e.message);
                            a.error_detail = e.detail;
                        }
                        // The row says it failed; Resume on it (the Retry button) wakes this up again.
                        retry.notified().await;
                        if let Some(a) = me.state.lock().unwrap().adding.get_mut(&k) {
                            a.error = None;
                            a.error_detail = None;
                            a.slow = false;
                        }
                    }
                }
            };
            // The state lock is not held across the pause below.
            let pause_now = {
                let mut st = me.state.lock().unwrap();
                let paused = st.adding.remove(&k).is_some_and(|a| a.paused);
                if real != k {
                    // An address got a temporary id: what was set on that row (category, tags, goal) moves to the real one.
                    // A torrent that was in the list already keeps its own.
                    if let Some(mut m) = st.lib.remove(&k).filter(|_| !known) {
                        m.pending = None;
                        st.lib.insert(real.clone(), m);
                    }
                } else if let Some(m) = st.lib.get_mut(&k) {
                    m.pending = None;
                }
                me.save(&mut st);
                (paused && !known).then(|| real.clone())
            };
            if let Some(real) = pause_now {
                let _ = me.pause(&real).await;
            }
            // Cancelling a duplicate address must never remove the pre-existing torrent.
            (!known).then_some(real)
        });
        if let Some(a) = self.state.lock().unwrap().adding.get_mut(&key) {
            a.task = Some(task);
        }
    }

    /// Picks up adds that were still waiting for their details when the app last closed.
    pub async fn resume_pending(self: &Arc<Self>) {
        let listed = self.engine.list().await;
        let sure = listed.is_ok();
        let engine_ids: HashSet<TorrentId> = listed.unwrap_or_default().into_iter().map(|t| t.id).collect();
        let jobs: Vec<(TorrentId, PendingAdd, Option<String>, Vec<String>)> = {
            let mut st = self.state.lock().unwrap();
            let mut jobs = Vec::new();
            // A file whose add was cut off can't be read again, so what was kept about it goes.
            let entries = st.lib.len();
            st.lib.retain(|id, m| !sure || engine_ids.contains(id) || m.pending.as_ref().is_none_or(|p| !p.source.is_empty()));
            let mut changed = st.lib.len() != entries;
            for (id, m) in st.lib.iter_mut() {
                let Some(p) = m.pending.clone().filter(|p| engine_ids.contains(id) || !p.source.is_empty()) else { continue };
                if engine_ids.contains(id) {
                    m.pending = None;
                    changed = true;
                } else {
                    jobs.push((id.clone(), p, m.category.clone(), m.tags.clone()));
                }
            }
            if changed {
                self.save(&mut st);
            }
            jobs
        };
        for (id, p, category, tags) in jobs {
            self.restart_add(id, p, category, tags);
        }
    }

    fn restart_add(self: &Arc<Self>, id: TorrentId, p: PendingAdd, category: Option<String>, tags: Vec<String>) {
        let source = if p.source.starts_with("http://") || p.source.starts_with("https://") { AddSource::Url(p.source.clone()) } else { AddSource::Magnet(p.source.clone()) };
        let name = magnet_name(&p.source).unwrap_or_else(|| if matches!(source, AddSource::Url(_)) { address_name(&p.source) } else { id.0.clone() });
        let mut req = AddRequest::new(source);
        req.only_files = p.only_files;
        req.paused = p.paused;
        let p_paused = p.paused;
        self.state.lock().unwrap().adding.insert(id.clone(), Adding { name, error: None, error_detail: None, slow: false, paused: p_paused, retry: Default::default(), task: None });
        self.spawn_add(id, req, category, tags);
    }

    pub async fn pause(&self, id: &TorrentId) -> Result<()> {
        self.pause_many(std::slice::from_ref(id)).await
    }

    /// Pauses several torrents with one save, however many there are ("Pause all", the VPN guard). Every torrent is
    /// tried; the first failure is what comes back.
    pub async fn pause_many(&self, ids: &[TorrentId]) -> Result<()> {
        {
            // The user's word: the guard doesn't resume these.
            let mut st = self.state.lock().unwrap();
            for id in ids {
                if let Some(m) = st.lib.get_mut(id) {
                    m.guard_paused = false;
                    if m.files_missing {
                        // Nor does finding its files again (see `tick`).
                        m.progress_seen = 0;
                    }
                }
            }
        }
        self.stop_many(ids).await
    }

    /// Keep the pending job and its restart record in step. The caller saves once per batch.
    fn set_waiting_paused(&self, id: &TorrentId, paused: bool) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(a) = st.adding.get_mut(id) else { return false };
        a.paused = paused;
        if !paused && a.error.is_some() {
            a.retry.notify_one();
        }
        if let Some(p) = st.lib.get_mut(id).and_then(|m| m.pending.as_mut()) {
            p.paused = paused;
        }
        true
    }

    async fn stop_many(&self, ids: &[TorrentId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let states: HashMap<TorrentId, TorrentState> = self.engine.list().await?.into_iter().map(|t| (t.id, t.state)).collect();
        let (mut paused, mut failed) = (Vec::new(), None);
        // Already stopped in the engine (waiting in the queue, say), which refuses to pause it twice: the mark below is all it
        // needs to stay stopped when a slot frees up. The others stop together: each one saves the engine's list, and the
        // last must not keep its connections until all the saves before it are on the disk.
        let stops = ids.iter().map(|id| {
            let stopped = states.get(id) == Some(&TorrentState::Paused);
            async move { (id, if stopped { Ok(()) } else { self.engine.pause(id).await }) }
        });
        let mut waiting = false;
        for (id, r) in futures_util::future::join_all(stops).await {
            match r {
                Ok(()) => paused.push(id),
                Err(EngineError::NotFound) => {
                    // Still waiting for its details: it is paused as soon as it exists.
                    if self.set_waiting_paused(id, true) {
                        waiting = true;
                    } else {
                        failed.get_or_insert(EngineError::NotFound);
                    }
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        if waiting || !paused.is_empty() {
            let mut st = self.state.lock().unwrap();
            for id in paused {
                st.queued.remove(id);
                let meta = meta_mut(&mut st.lib, id);
                meta.user_paused = true;
                meta.last_seed_tick = None;
            }
            self.save(&mut st);
        }
        failed.map_or(Ok(()), Err)
    }

    pub async fn resume(&self, id: &TorrentId) -> Result<()> {
        self.resume_many(std::slice::from_ref(id)).await
    }

    /// Resumes several torrents with one save and one scheduling round, however many there are ("Resume all", the VPN
    /// guard). Every torrent is tried; the first failure is what comes back.
    pub async fn resume_many(&self, ids: &[TorrentId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let list = self.engine.list().await?;
        let in_engine: HashMap<&TorrentId, &TorrentStats> = list.iter().map(|t| (&t.id, t)).collect();
        let limited = self.settings.lock().unwrap().max_active_downloads > 0;
        let (mut released, mut failed) = (Vec::new(), None);
        let mut waiting = false;
        for id in ids {
            let Some(t) = in_engine.get(id) else {
                // Still waiting for its details (or failed to get them): nothing to start yet, but a failed one is
                // tried again.
                if self.set_waiting_paused(id, false) {
                    waiting = true;
                } else {
                    failed.get_or_insert(EngineError::NotFound);
                }
                continue;
            };
            // The guard's own resume goes through here too, after it has cleared its tripped flag.
            if self.guard_tripped() {
                failed.get_or_insert(EngineError::Blocked);
                continue;
            }
            // Several downloads with a limit on how many run: the round below starts the ones there is room for.
            // Starting each of them here first would wake hundreds of torrents only to queue them again a moment later.
            let left_to_the_queue = limited && ids.len() > 1 && !complete(t) && t.state == TorrentState::Paused;
            if !left_to_the_queue {
                if let Err(e) = self.engine.resume(id).await {
                    failed.get_or_insert(e);
                    continue;
                }
            }
            released.push(id);
        }
        if !released.is_empty() {
            self.release(&released);
            // If every slot is busy this immediately pushes the lowest-priority torrent back into the queue.
            self.tick().await?;
        } else if waiting {
            self.save(&mut self.state.lock().unwrap());
        }
        failed.map_or(Ok(()), Err)
    }

    /// Moves a torrent's files to `dest` (see `TorrentEngine::relocate`). Refused while the VPN guard holds traffic,
    /// because the torrent is re-added at the new place and would reconnect.
    pub async fn relocate(&self, id: &TorrentId, dest: &std::path::Path) -> Result<()> {
        if self.guard_tripped() {
            return Err(EngineError::Blocked);
        }
        self.state.lock().unwrap().move_notes.insert(id.clone(), "Moving files…".into());
        let r = match std::fs::create_dir_all(dest) {
            Ok(()) => self.engine.relocate(id, dest).await,
            Err(e) => Err(EngineError::Backend(e.to_string())),
        };
        {
            let mut st = self.state.lock().unwrap();
            match &r {
                Ok(()) => drop(st.move_notes.remove(id)),
                Err(e) => {
                    eprintln!("move failed: {e}");
                    let off_limits = matches!(e, EngineError::Backend(raw) if raw.contains(crate::engine::OWN_FOLDER));
                    st.move_notes.insert(id.clone(), if off_limits { MOVE_OFF_LIMITS_NOTE } else { MOVE_FAILED_NOTE }.into());
                }
            }
        }
        r?;
        self.tick().await.map(|_| ())
    }

    /// The torrents that finished since the last call.
    pub fn take_finished(&self) -> Vec<TorrentId> {
        std::mem::take(&mut self.state.lock().unwrap().finished)
    }

    /// Whether the built-in "move when finished" is still waiting for, or busy with, this torrent.
    pub fn is_moving(&self, id: &TorrentId) -> bool {
        let st = self.state.lock().unwrap();
        // A failed move leaves its note on the torrent, so only the "in progress" note counts.
        st.pending_moves.contains(id) || st.move_notes.get(id).is_some_and(|n| n.starts_with("Moving"))
    }

    /// What post-processing plugins are told when `id` has finished.
    pub async fn finished_info(&self, id: &TorrentId) -> Result<Finished> {
        let d = self.engine.details(id).await?;
        let st = self.state.lock().unwrap();
        let meta = st.lib.get(id);
        Ok(Finished {
            id: id.clone(),
            name: d.stats.name,
            save_path: d.save_path,
            files: d.files.into_iter().map(|f| FinishedFile { path: f.path, size: f.size }).collect(),
            category: meta.and_then(|m| m.category.clone()),
            tags: meta.map(|m| m.tags.clone()).unwrap_or_default(),
        })
    }

    /// Trackers and save folder of one torrent (simulator plugins are told both).
    pub async fn details(&self, id: &TorrentId) -> Result<crate::model::TorrentDetails> {
        self.engine.details(id).await
    }

    /// Work that must finish before Drift may close or the PC shut down, besides downloads: the VPN guard holding
    /// torrents paused (they resume when the connection is back) and moves to the "move when finished" folder.
    pub fn holds_off_finish(&self) -> bool {
        if self.guard_tripped() {
            return true;
        }
        let st = self.state.lock().unwrap();
        !st.pending_moves.is_empty() || st.move_notes.values().any(|n| n.starts_with("Moving"))
    }

    pub fn has_pending_moves(&self) -> bool {
        !self.state.lock().unwrap().pending_moves.is_empty()
    }

    /// Moves the torrents that just finished to the `move_on_complete` folder, one after another. Does nothing while an
    /// earlier call is still at it: that one also takes what was added since.
    pub async fn run_pending_moves(&self) {
        let Ok(_only_mover) = self.mover.try_lock() else { return };
        // A torrent stays in `pending_moves` until its own move starts (`relocate` marks it at once, with no await in
        // between), so `is_moving` is true for the whole batch.
        loop {
            let Some(dest) = self.settings().move_on_complete else {
                self.state.lock().unwrap().pending_moves.clear();
                return;
            };
            let id = {
                // Marked as moving as it leaves the pending list, so there is no moment when it looks idle.
                let mut st = self.state.lock().unwrap();
                let Some(id) = st.pending_moves.first().cloned() else { return };
                st.move_notes.insert(id.clone(), "Moving files…".into());
                st.pending_moves.retain(|p| p != &id);
                id
            };
            // A failure is already shown on the torrent. With the VPN guard holding, it waits its turn again.
            if let Err(EngineError::Blocked) = self.relocate(&id, &dest).await {
                let mut st = self.state.lock().unwrap();
                st.move_notes.remove(&id);
                st.pending_moves.insert(0, id);
                return;
            }
        }
    }

    /// Verifies the downloaded data again (see `TorrentEngine::recheck`). Refused while the VPN guard holds
    /// traffic, because a torrent that was running starts again after the check.
    pub async fn recheck(&self, id: &TorrentId) -> Result<()> {
        if self.guard_tripped() {
            return Err(EngineError::Blocked);
        }
        self.engine.recheck(id).await?;
        // Checking the files again is you looking at them: whatever it finds is shown as it is.
        self.forget_seen(id);
        self.with_meta(id, |m| m.files_missing = false)?;
        // So is what a failed move left on it.
        self.state.lock().unwrap().move_notes.retain(|t, n| t != id || n.starts_with("Moving"));
        self.tick().await.map(|_| ())
    }

    /// Makes sure a torrent is running and, if it is still downloading, first in line: what "Play" needs.
    pub async fn prioritize(&self, id: &TorrentId) -> Result<()> {
        if self.guard_tripped() {
            return Err(EngineError::Blocked);
        }
        let list = self.engine.list().await?;
        let t = list.iter().find(|t| &t.id == id).ok_or(crate::engine::EngineError::NotFound)?;
        let incomplete = !complete(t);
        // Resuming a torrent that is already running is an error in the engine, so only wake paused ones.
        if t.state == TorrentState::Paused {
            self.engine.resume(id).await?;
        }
        self.release(&[id]);
        if incomplete {
            self.move_in_queue(id, Move::Top).await
        } else {
            self.tick().await.map(|_| ())
        }
    }

    pub async fn remove(&self, id: &TorrentId, delete_files: bool) -> Result<()> {
        let adding = self.state.lock().unwrap().adding.remove(id);
        let mut target = id.clone();
        let pending = adding.is_some();
        if let Some(task) = adding.and_then(|a| a.task) {
            task.abort();
            if let Ok(Some(real)) = task.await {
                target = real;
            }
        }
        let result = match self.engine.remove(&target, delete_files).await {
            Err(EngineError::NotFound) if pending => Ok(()),
            Err(e) if !matches!(e, EngineError::FilesLeft(_)) => return Err(e),
            result => result,
        };
        // A partial deletion has already removed the session entry.
        let mut st = self.state.lock().unwrap();
        for key in std::iter::once(id).chain((&target != id).then_some(&target)) {
            st.lib.remove(key);
            st.queued.remove(key);
            st.audited.remove(key);
            st.move_notes.remove(key);
            st.was_incomplete.remove(key);
            st.finished.retain(|t| t != key);
            st.pending_moves.retain(|t| t != key);
        }
        self.save(&mut st);
        result
    }

    pub fn set_category(&self, id: &TorrentId, category: Option<String>) -> Result<()> {
        self.with_meta(id, |m| m.category = category)
    }

    /// Only the engine can check file ownership while the torrent and its folder are stable.
    pub async fn set_files(&self, id: &TorrentId, selected: Vec<usize>, confirmation: Option<crate::engine::FileDeletion>) -> Result<()> {
        let delete_unchecked = confirmation.is_some();
        if delete_unchecked && self.guard_tripped() {
            return Err(EngineError::Blocked);
        }
        self.engine.set_files(id, selected, confirmation).await?;
        self.forget_seen(id);
        if delete_unchecked {
            self.tick().await?;
        }
        Ok(())
    }

    /// Tags are trimmed, de-duplicated ignoring case, and limited in number and length.
    pub fn set_tags(&self, id: &TorrentId, tags: Vec<String>) -> Result<()> {
        let tags = clean_tags(tags);
        self.with_meta(id, |m| m.tags = tags)
    }

    /// Replaces this torrent's seeding goal (`None` = use the default) and re-arms it.
    pub fn set_goal(&self, id: &TorrentId, goal: Option<Goal>) -> Result<()> {
        self.with_meta(id, |m| {
            m.goal = goal;
            m.goal_reached = false;
        })
    }

    /// This torrent's own speed limits in KiB/s (0 = none), on top of the overall ones. In force at
    /// once; `tick` sets them again after anything that makes the engine forget (a restart).
    pub async fn set_torrent_limits(&self, id: &TorrentId, down_kib: u32, up_kib: u32) -> Result<()> {
        let (down, up) = (down_kib.min(MAX_LIMIT_KIB), up_kib.min(MAX_LIMIT_KIB));
        // The stored value goes first, so a tick running meanwhile asks the engine for the new limits, not the old.
        let before = self.state.lock().unwrap().lib.get(id).map(|m| (m.limit_down_kib, m.limit_up_kib));
        self.with_meta(id, |m| {
            m.limit_down_kib = down;
            m.limit_up_kib = up;
        })?;
        if let Err(e) = self.engine.set_torrent_limits(id, kib_limits(down, up)).await {
            let (d, u) = before.unwrap_or((0, 0));
            let _ = self.with_meta(id, |m| {
                m.limit_down_kib = d;
                m.limit_up_kib = u;
            });
            return Err(e);
        }
        Ok(())
    }

    /// Moves a downloading/queued torrent within the queue and applies the new order straight away.
    pub async fn move_in_queue(&self, id: &TorrentId, mv: Move) -> Result<()> {
        let list = self.engine.list().await?;
        {
            let mut st = self.state.lock().unwrap();
            let mut order: Vec<&TorrentStats> = list.iter().filter(|t| !complete(t)).collect();
            order.sort_by_key(|t| (st.lib.get(&t.id).map_or(u64::MAX, |m| m.position), t.id.clone()));
            let ids: Vec<TorrentId> = order.iter().map(|t| t.id.clone()).collect();
            for (n, tid) in queue::moved(&ids, id, mv).into_iter().enumerate() {
                if let Some(m) = st.lib.get_mut(&tid) {
                    m.position = n as u64 + 1;
                }
            }
            self.save(&mut st);
        }
        self.tick().await.map(|_| ())
    }

    /// The list the UI shows: engine stats plus categories, tags, queue positions and notes. No side effects.
    pub async fn snapshot(&self) -> Result<Vec<TorrentView>> {
        let list = self.engine.list().await?;
        let st = self.state.lock().unwrap();
        Ok(Self::views(list, &st, &HashSet::new(), &HashSet::new()))
    }

    fn views(list: Vec<TorrentStats>, st: &State, resumed: &HashSet<TorrentId>, goal_paused: &HashSet<TorrentId>) -> Vec<TorrentView> {
        // Queue positions by place in `list`, so the list itself is handed on below instead of copied torrent by torrent.
        let mut incomplete: Vec<(u64, &TorrentId, usize)> =
            list.iter().enumerate().filter(|(_, t)| !complete(t)).map(|(i, t)| (st.lib.get(&t.id).map_or(u64::MAX, |m| m.position), &t.id, i)).collect();
        incomplete.sort();
        let mut rank: Vec<Option<u32>> = vec![None; list.len()];
        for (n, (_, _, i)) in incomplete.iter().enumerate() {
            rank[*i] = Some(n as u32 + 1);
        }

        let waiting: Vec<TorrentView> = st.adding.iter().filter(|(id, _)| !list.iter().any(|t| &t.id == *id)).map(|(id, a)| {
            let meta = st.lib.get(id);
            let failed = a.error.is_some();
            TorrentView {
                stats: TorrentStats {
                    error_detail: a.error_detail.clone(),
                    id: id.clone(),
                    name: a.name.clone(),
                    state: if failed {
                        TorrentState::Error
                    } else if a.paused {
                        TorrentState::Paused
                    } else {
                        TorrentState::Checking
                    },
                    error: a.error.clone(),
                    total_bytes: 0,
                    progress_bytes: 0,
                    received_data: false,
                    uploaded_bytes: 0,
                    down_bps: 0,
                    up_bps: 0,
                    peers_live: 0,
                    eta_secs: None,
                    tracker: None,
                },
                category: meta.and_then(|m| m.category.clone()),
                tags: meta.map(|m| m.tags.clone()).unwrap_or_default(),
                queue_pos: None,
                note: (a.slow && !failed && !a.paused).then(|| SLOW_LOOKUP_NOTE.to_string()),
                added_at: meta.map(|m| m.added_at).filter(|&a| a > 0),
                finished_at: None,
                limit_down_kib: 0,
                limit_up_kib: 0,
                priority: meta.map(|m| m.priority).unwrap_or_default(),
                goal: meta.and_then(|m| m.goal),
            }
        }).collect();

        list.into_iter()
            .zip(rank)
            .map(|(mut stats, queue_pos)| {
                let meta = st.lib.get(&stats.id);
                let engine_state = stats.state;
                let mut note = None;
                if st.queued.contains(&stats.id) && matches!(engine_state, TorrentState::Paused | TorrentState::Downloading | TorrentState::Checking) {
                    stats.state = TorrentState::Queued;
                    stats.down_bps = 0;
                    stats.eta_secs = None;
                } else if resumed.contains(&stats.id) && engine_state == TorrentState::Paused {
                    stats.state = TorrentState::Downloading;
                }
                if goal_paused.contains(&stats.id) {
                    stats.state = TorrentState::Paused;
                }
                let moving = st.move_notes.get(&stats.id).cloned();
                if meta.is_some_and(|m| m.files_missing) {
                    stats.state = TorrentState::Paused;
                    stats.down_bps = 0;
                    stats.eta_secs = None;
                    note = Some(FILES_MISSING_NOTE.to_string());
                }
                if meta.is_some_and(|m| m.goal_reached) && stats.state == TorrentState::Paused && !meta.is_some_and(|m| m.user_paused) {
                    note = Some(SEED_GOAL_NOTE.to_string());
                }
                TorrentView {
                    queue_pos,
                    category: meta.and_then(|m| m.category.clone()),
                    tags: meta.map(|m| m.tags.clone()).unwrap_or_default(),
                    note: moving.or(note),
                    added_at: meta.map(|m| m.added_at).filter(|&a| a > 0),
                    finished_at: meta.and_then(|m| m.finished_at),
                    limit_down_kib: meta.map_or(0, |m| m.limit_down_kib),
                    limit_up_kib: meta.map_or(0, |m| m.limit_up_kib),
                    priority: meta.map(|m| m.priority).unwrap_or_default(),
                    goal: meta.and_then(|m| m.goal),
                    stats,
                }
            })
            .chain(waiting)
            .collect()
    }

    /// Its share of the overall speed limit when torrents compete for it; takes effect on the next tick.
    pub fn set_priority(&self, id: &TorrentId, priority: Priority) -> Result<()> {
        self.with_meta(id, |m| m.priority = priority)
    }

    /// Splits the overall limits between running torrents by priority (see `bandwidth`) and sets each running torrent's
    /// cap without restarting it. A torrent the planner leaves out gets its own limit back (or none).
    async fn share_bandwidth(&self, list: &[TorrentStats]) {
        let wanted: Vec<(TorrentId, Limits)> = {
            let mut st = self.state.lock().unwrap();
            let global = st.applied_limits.unwrap_or_default();
            let flow = |t: &TorrentStats, speed: u64, own_kib: fn(&TorrentMeta) -> u32| {
                let m = st.lib.get(&t.id);
                bandwidth::Flow {
                    id: t.id.clone(),
                    priority: m.map(|m| m.priority).unwrap_or_default(),
                    speed,
                    ceiling: m.map(own_kib).filter(|&k| k > 0).map(|k| k.min(MAX_LIMIT_KIB) * 1024),
                }
            };
            let running = |t: &&TorrentStats| matches!(t.state, TorrentState::Downloading | TorrentState::Seeding);
            let down: Vec<_> = list.iter().filter(running).filter(|t| t.state == TorrentState::Downloading && !st.queued.contains(&t.id)).map(|t| flow(t, t.down_bps, |m| m.limit_down_kib)).collect();
            let up: Vec<_> = list.iter().filter(running).map(|t| flow(t, t.up_bps, |m| m.limit_up_kib)).collect();
            let shares = (bandwidth::plan(global.down_bps, &down, &st.shares.0), bandwidth::plan(global.up_bps, &up, &st.shares.1));
            let wanted = list
                .iter()
                .filter(running)
                .map(|t| {
                    let own = st.lib.get(&t.id).map_or_else(Limits::default, |m| kib_limits(m.limit_down_kib, m.limit_up_kib));
                    (t.id.clone(), Limits { down_bps: shares.0.get(&t.id).map(|s| s.cap).or(own.down_bps), up_bps: shares.1.get(&t.id).map(|s| s.cap).or(own.up_bps) })
                })
                .collect();
            st.shares = shares;
            wanted
        };
        // A no-op for torrents whose running cap is already this; a failure is retried next tick.
        for (id, limits) in wanted {
            let _ = self.engine.set_live_limits(&id, limits).await;
        }
    }

    /// One scheduling round: track seeding time, stop torrents whose goal is reached, fill free download
    /// slots, and return the list to show. Called by the ticker, and after any action that changes the plan.
    pub async fn tick(&self) -> Result<Vec<TorrentView>> {
        self.tick_with_clock(Instant::now).await
    }

    async fn tick_with_clock(&self, clock: impl FnOnce() -> Instant) -> Result<Vec<TorrentView>> {
        // A failed limit update must not stop the scheduler; it is retried next tick.
        let _ = self.sync_limits().await;
        let list = self.engine.list().await?;
        // Only what a round needs: the whole settings (plugins, a theme pack...) would be copied every second otherwise.
        let (min_seed, move_on_complete, default_goal, max_active) = {
            let s = self.settings.lock().unwrap();
            (u64::from(s.min_seed_minutes) * 60, s.move_on_complete.is_some(), s.default_goal, s.max_active_downloads as usize)
        };

        let held = self.guard_tripped();
        let (plan, goal_stopped) = {
            let mut st = self.state.lock().unwrap();
            let now = clock();

            let mut structural = false;
            let mut goal_stopped = HashSet::new();
            let mut lost = HashSet::new();
            let mut found = Vec::new();
            let mut items = Vec::with_capacity(list.len());
            for t in &list {
                if !st.lib.contains_key(&t.id) {
                    // A torrent we've never seen that is already paused was paused by its owner (unless the VPN guard holds
                    // everything); keep it that way.
                    let position = next_position(&st.lib);
                    let finished_at = (complete(t) && !t.received_data).then(now_secs);
                    let meta = TorrentMeta { position, added_at: now_secs(), user_paused: t.state == TorrentState::Paused && !held, finished_at, ..Default::default() };
                    st.lib.insert(t.id.clone(), meta);
                    structural = true;
                }
                if t.state == TorrentState::Downloading && !complete(t) {
                    st.was_incomplete.insert(t.id.clone());
                } else if t.state == TorrentState::Checking {
                    st.was_incomplete.remove(&t.id);
                } else if complete(t) && (st.was_incomplete.remove(&t.id) || t.received_data) {
                    let m = st.lib.get_mut(&t.id).expect("inserted above");
                    if m.finished_at.is_none() {
                        m.finished_at = Some(now_secs());
                        structural = true;
                        st.finished.push(t.id.clone());
                        if move_on_complete {
                            st.pending_moves.push(t.id.clone());
                        }
                    }
                }
                // Once per run, when the engine has checked the files and the torrent is running: compare what is on
                // disk with what the last run left. Anything clearly lost is held paused, not fetched again.
                let running = matches!(t.state, TorrentState::Downloading | TorrentState::Seeding);
                if running && t.total_bytes > 0 && st.audited.insert(t.id.clone()) {
                    let m = st.lib.get_mut(&t.id).expect("inserted above");
                    if data_lost(m.progress_seen, t.progress_bytes) {
                        m.files_missing = true;
                        m.user_paused = true;
                        lost.insert(t.id.clone());
                        structural = true;
                    }
                }
                // Held because its files couldn't be read (another program had them), and a later check found them all.
                if !held && t.state == TorrentState::Paused {
                    let m = st.lib.get_mut(&t.id).expect("inserted above");
                    if m.files_missing && m.progress_seen > 0 && !data_lost(m.progress_seen, t.progress_bytes) {
                        (m.files_missing, m.user_paused) = (false, false);
                        structural = true;
                        // The queue below starts the ones that still have something to download.
                        if complete(t) {
                            found.push(t.id.clone());
                        }
                    }
                }
                let audited = st.audited.contains(&t.id);
                let m = st.lib.get_mut(&t.id).expect("inserted above");
                if running && audited && !m.files_missing && m.progress_seen != t.progress_bytes {
                    // The first bytes, and any drop (files unticked, a recheck), are saved at once: a close within the
                    // next 30 s must not leave an old, larger number to be held against.
                    structural |= m.progress_seen == 0 || t.progress_bytes < m.progress_seen;
                    m.progress_seen = t.progress_bytes;
                    st.dirty = true;
                }
                let m = st.lib.get_mut(&t.id).expect("inserted above");
                if t.state != TorrentState::Seeding {
                    m.last_seed_tick = None;
                } else {
                    if let Some(last) = m.last_seed_tick.replace(now) {
                        let elapsed = now.saturating_duration_since(last).min(std::time::Duration::from_secs(10));
                        m.seed_fraction += elapsed;
                        let whole = m.seed_fraction.as_secs();
                        m.seed_secs += whole;
                        m.seed_fraction -= std::time::Duration::from_secs(whole);
                        st.dirty |= whole != 0;
                    }
                    let m = st.lib.get_mut(&t.id).expect("present");
                    let goal = rules::effective(m.goal, default_goal);
                    if !m.goal_reached && !goal.is_empty() && rules::reached(goal, t.uploaded_bytes, t.total_bytes, m.seed_secs, min_seed) {
                        m.goal_reached = true;
                        m.last_seed_tick = None;
                        goal_stopped.insert(t.id.clone());
                        structural = true;
                    }
                }
                let m = &st.lib[&t.id];
                items.push(queue::Item {
                    id: t.id.clone(),
                    position: m.position,
                    user_paused: m.user_paused,
                    engine_state: t.state,
                    complete: complete(t),
                    goal_stopped: false,
                });
            }
            let mut plan = queue::plan(&items, max_active);
            plan.resume.append(&mut found);
            st.queued = plan.queued.clone();
            if structural || (st.dirty && st.last_save.elapsed().as_secs() >= SAVE_EVERY_SECS) {
                self.save(&mut st);
            }
            (plan, goal_stopped.union(&lost).cloned().collect::<HashSet<_>>())
        };

        // The engine forgets per-torrent limits when it restarts; setting the same ones again is a no-op.
        let limited: Vec<(TorrentId, Limits)> = {
            let st = self.state.lock().unwrap();
            list.iter()
                .filter_map(|t| st.lib.get(&t.id).filter(|m| m.limit_down_kib > 0 || m.limit_up_kib > 0).map(|m| (t.id.clone(), kib_limits(m.limit_down_kib, m.limit_up_kib))))
                .collect()
        };
        for (id, limits) in limited {
            match self.engine.set_torrent_limits(&id, limits).await {
                Ok(()) => drop(self.state.lock().unwrap().limit_failed.remove(&id)),
                // Tried again every tick, said once.
                Err(e) => {
                    if self.state.lock().unwrap().limit_failed.insert(id.clone()) {
                        eprintln!("couldn't set the speed limit of {}: {e}", id.0);
                    }
                }
            }
        }
        self.share_bandwidth(&list).await;

        for id in goal_stopped.iter().chain(plan.pause.iter()) {
            let _ = self.engine.pause(id).await;
        }
        let held = self.guard_tripped();
        if !held {
            for id in &plan.resume {
                let _ = self.engine.resume(id).await;
            }
        }

        let st = self.state.lock().unwrap();
        let resumed: HashSet<TorrentId> = if held { HashSet::new() } else { plan.resume.into_iter().collect() };
        Ok(Self::views(list, &st, &resumed, &goal_stopped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::fake::FakeEngine;
    use crate::library::MemoryMetaStore;
    use crate::model::AddSource;
    use crate::settings::Category;

    fn mag(n: u32) -> AddRequest {
        AddRequest::new(AddSource::Magnet(format!("{n:040x}")))
    }

    fn id(n: u32) -> TorrentId {
        TorrentId(format!("{n:040x}"))
    }

    fn setup(max: u32) -> (Arc<FakeEngine>, Manager, SharedSettings) {
        let engine = Arc::new(FakeEngine::new());
        let settings = Arc::new(Mutex::new(Settings { max_active_downloads: max, download_dir: Some("D:/dl".into()), ..Settings::default() }));
        let m = Manager::new(engine.clone(), Arc::new(MemoryMetaStore::default()), settings.clone());
        (engine, m, settings)
    }

    fn states(v: &[TorrentView]) -> Vec<(u32, TorrentState)> {
        let mut x: Vec<_> = v.iter().map(|t| (u32::from_str_radix(&t.stats.id.0, 16).unwrap(), t.stats.state)).collect();
        x.sort_by_key(|(n, _)| *n);
        x
    }

    async fn until<F: Fn() -> bool>(what: &str, f: F) {
        for _ in 0..400 {
            if f() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn a_torrent_being_checked_has_not_finished() {
        let (engine, m, settings) = setup(0);
        settings.lock().unwrap().move_on_complete = Some("D:/done".into());
        let a = m.add(mag(1), None, vec![]).await.unwrap();
        let total = engine.list().await.unwrap()[0].total_bytes;
        // A check starts from nothing, so the torrent has been seen incomplete by now.
        m.tick().await.unwrap();
        engine.force_state(&a, TorrentState::Checking);
        engine.set_progress(&a, total);
        let v = m.tick().await.unwrap();
        assert!(m.take_finished().is_empty() && !m.has_pending_moves(), "a check counts verified bytes, not a finished download");
        assert_eq!(v[0].finished_at, None);

        engine.force_state(&a, TorrentState::Downloading);
        engine.set_progress(&a, total / 2);
        m.tick().await.unwrap();
        engine.force_state(&a, TorrentState::Seeding);
        engine.set_progress(&a, total);
        m.tick().await.unwrap();
        m.tick().await.unwrap();
        assert_eq!(m.take_finished(), [a]);
        assert!(m.has_pending_moves());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_is_in_the_list_at_once_and_becomes_the_real_torrent_when_its_details_arrive() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.hold_adds(true);
        let mut req = mag(7);
        req.source = AddSource::Magnet(format!("magnet:?xt=urn:btih:{:040x}&dn=My+Linux%20ISO", 7));
        let t0 = std::time::Instant::now();
        let got = m.add_later(req, Some("Linux".into()), vec!["iso".into()]).await.unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(1), "returns without waiting for the details");
        assert_eq!(got, id(7));

        let v = m.snapshot().await.unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].stats.name, "My Linux ISO");
        assert_eq!(v[0].stats.state, TorrentState::Checking);
        assert_eq!(v[0].stats.total_bytes, 0, "no size yet, so the list says it is fetching info");
        assert_eq!((v[0].category.as_deref(), v[0].tags.clone()), (Some("Linux"), vec!["iso".to_string()]));

        engine.hold_adds(false);
        let mm = m.clone();
        until("the real torrent", move || mm.state.lock().unwrap().adding.is_empty()).await;
        let v = m.snapshot().await.unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].stats.name, "fake-00000000", "the engine's own name replaces the temporary one");
        assert_eq!(v[0].category.as_deref(), Some("Linux"));
        assert!(m.state.lock().unwrap().lib[&id(7)].pending.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_background_add_stays_in_the_list_as_an_error_and_can_be_removed() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.fail_adds(Some("disk full"));
        m.add_later(mag(8), None, vec![]).await.unwrap();
        let mm = m.clone();
        until("the failure", move || mm.state.lock().unwrap().adding.values().any(|a| a.error.is_some())).await;
        let v = m.snapshot().await.unwrap();
        assert_eq!(v[0].stats.state, TorrentState::Error);
        assert!(v[0].stats.error.is_some());
        m.remove(&id(8), false).await.unwrap();
        assert!(m.snapshot().await.unwrap().is_empty());
        assert!(!m.state.lock().unwrap().lib.contains_key(&id(8)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pausing_a_torrent_that_is_still_waiting_for_details_pauses_it_when_it_arrives() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.hold_adds(true);
        m.add_later(mag(6), None, vec![]).await.unwrap();
        m.pause(&id(6)).await.unwrap();
        assert_eq!(m.snapshot().await.unwrap()[0].stats.state, TorrentState::Paused);
        engine.hold_adds(false);
        let mm = m.clone();
        until("the real torrent", move || mm.state.lock().unwrap().adding.is_empty()).await;
        let mm = m.clone();
        for _ in 0..200 {
            if mm.snapshot().await.unwrap().first().is_some_and(|t| t.stats.state == TorrentState::Paused && t.stats.total_bytes > 0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let v = m.snapshot().await.unwrap();
        assert_eq!((v[0].stats.state, v[0].stats.total_bytes > 0), (TorrentState::Paused, true));
        m.resume(&id(6)).await.unwrap();
        assert_ne!(m.tick().await.unwrap()[0].stats.state, TorrentState::Paused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_nobody_answers_keeps_being_asked_for_and_says_so() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.time_out_adds(1);
        m.add_later(mag(4), None, vec![]).await.unwrap();
        let mm = m.clone();
        until("the first try to end", move || mm.state.lock().unwrap().adding.values().any(|a| a.slow)).await;
        let v = m.snapshot().await.unwrap();
        // Still unfinished work, not an error: "when downloads finish" must not take it for done.
        assert_eq!((v[0].stats.state, v[0].stats.error.as_deref(), v[0].note.as_deref()), (TorrentState::Checking, None, Some(SLOW_LOOKUP_NOTE)));
        let mm = m.clone();
        until("the second try", move || mm.state.lock().unwrap().adding.is_empty()).await;
        assert!(m.snapshot().await.unwrap()[0].stats.total_bytes > 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_address_that_does_not_answer_is_an_error_not_asked_for_over_and_over() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.time_out_adds(1);
        m.add_later(AddRequest::new(AddSource::Url("https://example.invalid/a.torrent".into())), None, vec![]).await.unwrap();
        let mm = m.clone();
        until("the failure", move || mm.state.lock().unwrap().adding.values().any(|a| a.error.is_some())).await;
        let v = m.snapshot().await.unwrap();
        assert_eq!((v[0].stats.state, v[0].note.as_deref()), (TorrentState::Error, None));
    }

    /// An address whose torrent is only known once it is fetched.
    fn address(n: u32) -> AddRequest {
        AddRequest::new(AddSource::Url(format!("https://example.org/btih:{n:040x}")))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_address_of_a_torrent_in_the_list_changes_nothing_about_it() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        m.add(mag(3), Some("Linux".into()), vec!["iso".into()]).await.unwrap();
        m.set_goal(&id(3), Some(Goal { ratio: Some(3.0), ..Default::default() })).unwrap();
        let mut again = address(3);
        again.paused = true;
        let temporary = m.add_later(again, Some("Other".into()), vec![]).await.unwrap();
        let mm = m.clone();
        until("the address to be read", move || mm.state.lock().unwrap().adding.is_empty()).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        {
            let st = m.state.lock().unwrap();
            let meta = &st.lib[&id(3)];
            assert_eq!((meta.category.as_deref(), meta.tags.clone(), meta.goal.is_some(), meta.user_paused), (Some("Linux"), vec!["iso".to_string()], true, false));
            assert!(!st.lib.contains_key(&temporary));
        }
        assert_eq!(engine.list().await.unwrap()[0].state, TorrentState::Downloading, "nor is it paused");

        // A new torrent still takes over what was set on its temporary row.
        engine.hold_adds(true);
        let temporary = m.add_later(address(5), Some("Docs".into()), vec![]).await.unwrap();
        m.set_tags(&temporary, vec!["late".into()]).unwrap();
        engine.hold_adds(false);
        let mm = m.clone();
        until("the second address", move || mm.state.lock().unwrap().adding.is_empty()).await;
        let st = m.state.lock().unwrap();
        assert_eq!((st.lib[&id(5)].category.as_deref(), st.lib[&id(5)].tags.clone()), (Some("Docs"), vec!["late".to_string()]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_a_magnet_between_tries_ends_it() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.time_out_adds(1);
        m.add_later(mag(4), None, vec![]).await.unwrap();
        let mm = m.clone();
        until("the first try to end", move || mm.state.lock().unwrap().adding.values().any(|a| a.slow)).await;
        m.remove(&id(4), false).await.unwrap();
        tokio::time::sleep(LOOKUP_PAUSE + std::time::Duration::from_millis(300)).await;
        assert!(m.snapshot().await.unwrap().is_empty() && engine.list().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_on_a_failed_add_tries_again_and_the_torrent_then_appears() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.fail_adds(Some("no route"));
        m.add_later(mag(4), Some("Docs".into()), vec![]).await.unwrap();
        let mm = m.clone();
        until("the failure", move || mm.state.lock().unwrap().adding.values().any(|a| a.error.is_some())).await;
        engine.fail_adds(None);
        m.resume(&id(4)).await.unwrap(); // the Retry button
        let mm = m.clone();
        until("the retry to finish", move || mm.state.lock().unwrap().adding.is_empty()).await;
        let v = m.snapshot().await.unwrap();
        assert_eq!((v.len(), v[0].stats.name.as_str(), v[0].category.as_deref()), (1, "fake-00000000", Some("Docs")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pause_and_resume_reach_a_running_torrent_even_if_an_add_for_it_is_still_marked_waiting() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        m.add(mag(3), None, vec![]).await.unwrap();
        // A second add of the same torrent by another route is still waiting (its row is in `adding`).
        m.state.lock().unwrap().adding.insert(id(3), Adding { name: "x".into(), error: None, error_detail: None, slow: false, paused: false, retry: Default::default(), task: None });
        m.pause(&id(3)).await.unwrap();
        assert_eq!(engine.details(&id(3)).await.unwrap().stats.state, TorrentState::Paused, "the guard's pause reaches the engine");
        m.resume(&id(3)).await.unwrap();
        assert_eq!(engine.details(&id(3)).await.unwrap().stats.state, TorrentState::Downloading);
    }

    #[test]
    fn magnet_hashes_in_either_spelling_give_the_same_id() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        // base32 of the same 20 bytes
        let b32 = "aerukz4jvpg66ajdivtytk6n54asgrlh";
        assert_eq!(magnet_hash(&format!("magnet:?xt=urn:btih:{}&dn=x", hex.to_uppercase())).as_deref(), Some(hex));
        assert_eq!(magnet_hash(&format!("magnet:?dn=x&xt=urn:btih:{b32}")).as_deref(), Some(hex));
        assert_eq!(magnet_hash("magnet:?xt=urn:btih:nonsense"), None);
        assert_eq!(magnet_name("magnet:?xt=urn:btih:aa&dn=My+Linux%20ISO%zz").as_deref(), Some("My Linux ISO%zz"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_a_torrent_still_waiting_for_its_details_stops_the_add() {
        let (engine, m, _) = setup(0);
        let m = Arc::new(m);
        engine.hold_adds(true);
        m.add_later(mag(9), None, vec![]).await.unwrap();
        m.remove(&id(9), false).await.unwrap();
        engine.hold_adds(false);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(m.snapshot().await.unwrap().is_empty(), "nothing comes back");
        assert!(m.state.lock().unwrap().lib.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_add_that_was_waiting_when_the_app_closed_carries_on_at_the_next_start() {
        let engine = Arc::new(FakeEngine::new());
        let settings = Arc::new(Mutex::new(Settings { download_dir: Some("D:/dl".into()), ..Settings::default() }));
        let store = Arc::new(MemoryMetaStore::default());
        // What the first run left in the library: an add that never got its details.
        let mut lib = Library::new();
        lib.insert(id(5), TorrentMeta { category: Some("Linux".into()), position: 1, pending: Some(PendingAdd { source: format!("{:040x}", 5), only_files: Some(vec![0]), paused: false }), ..Default::default() });
        store.save(&lib).unwrap();

        let second = Arc::new(Manager::new(engine.clone(), store, settings));
        assert_eq!(second.snapshot().await.unwrap().len(), 0, "nothing is shown until the manager picks it up");
        second.resume_pending().await;
        assert_eq!(second.snapshot().await.unwrap().len(), 1);
        let mm = second.clone();
        until("the add to finish", move || mm.state.lock().unwrap().adding.is_empty()).await;
        let v = second.snapshot().await.unwrap();
        assert_eq!((v.len(), v[0].category.as_deref()), (1, Some("Linux")));
    }

    #[tokio::test]
    async fn a_bad_link_is_refused_at_once_instead_of_becoming_a_row_that_fails() {
        let (_, m, _) = setup(0);
        let m = Arc::new(m);
        let r = m.add_later(AddRequest::new(AddSource::Magnet("not a magnet".into())), None, vec![]).await;
        assert!(r.is_err());
        let r = m.add_later(AddRequest::new(AddSource::Url("ftp://x/y.torrent".into())), None, vec![]).await;
        assert!(r.is_err());
        assert!(m.snapshot().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_max_active_download_and_a_finished_one_frees_its_slot() {
        use TorrentState::*;
        let (engine, m, _) = setup(2);
        for n in 1..=4 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(1, Downloading), (2, Downloading), (3, Queued), (4, Queued)]);
        let pos: Vec<_> = v.iter().map(|t| t.queue_pos.unwrap()).collect();
        assert_eq!(pos, [1, 2, 3, 4]);

        engine.advance(&id(1), 10_000); // torrent 1 finishes and starts seeding
        m.tick().await.unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(1, Seeding), (2, Downloading), (3, Downloading), (4, Queued)]);
        assert_eq!(v.iter().find(|t| t.stats.id == id(1)).unwrap().queue_pos, None, "finished torrents leave the queue");
    }

    #[tokio::test]
    async fn pending_pause_and_resume_survive_a_restart() {
        let (engine, _, settings) = setup(0);
        let store = Arc::new(MemoryMetaStore::default());
        let first = Arc::new(Manager::new(engine.clone(), store.clone(), settings.clone()));
        engine.hold_adds(true);
        let a = first.add_later(mag(1), None, vec![]).await.unwrap();
        let b = first.add_later(mag(2), None, vec![]).await.unwrap();
        first.pause_many(&[a.clone(), b.clone()]).await.unwrap();
        first.resume(&b).await.unwrap();
        let second = Arc::new(Manager::new(Arc::new(FakeEngine::new()), store, settings));
        second.resume_pending().await;
        until("the pending magnets", || second.state.lock().unwrap().adding.is_empty()).await;
        assert_eq!(states(&second.tick().await.unwrap()), [(1, TorrentState::Paused), (2, TorrentState::Downloading)]);
        first.remove(&a, false).await.unwrap();
        first.remove(&b, false).await.unwrap();
    }

    #[tokio::test]
    async fn a_fast_download_finishes_once_but_a_restored_seed_and_a_recheck_do_not() {
        let (engine, m, settings) = setup(0);
        let dest = std::env::temp_dir().join(format!("drift-fast-done-{}", std::process::id()));
        settings.lock().unwrap().move_on_complete = Some(dest.clone());
        let fast = m.add(mag(1), None, vec![]).await.unwrap();
        engine.advance(&fast, 1000);
        let restored = engine.add(mag(2)).await.unwrap();
        engine.set_progress(&restored, 1000);
        engine.force_state(&restored, TorrentState::Seeding);
        let checked = m.add(mag(3), None, vec![]).await.unwrap();
        engine.force_state(&checked, TorrentState::Checking);
        let first = m.tick().await.unwrap();
        assert!(first[0].finished_at.is_some());
        assert_eq!(crate::events::completions([], first.iter().map(|v| &v.stats)).len(), 1);
        engine.set_progress(&checked, 1000);
        engine.force_state(&checked, TorrentState::Seeding);
        let next = m.tick().await.unwrap();
        assert!(crate::events::completions(first.iter().map(|v| &v.stats), next.iter().map(|v| &v.stats)).is_empty());
        assert_eq!(m.take_finished(), std::slice::from_ref(&fast));
        m.run_pending_moves().await;
        assert_eq!(engine.moves_started(), [fast]);
        let _ = std::fs::remove_dir_all(dest);
    }

    #[tokio::test]
    async fn finish_time_is_stamped_once_when_a_torrent_is_seen_completing() {
        let (engine, m, _) = setup(0);
        m.add(mag(1), None, vec![]).await.unwrap();
        let v = m.tick().await.unwrap();
        assert!(v[0].added_at.is_some() && v[0].finished_at.is_none());
        engine.advance(&id(1), 10_000);
        let first = m.tick().await.unwrap()[0].finished_at;
        assert!(first.is_some());
        assert_eq!(m.tick().await.unwrap()[0].finished_at, first, "stays put on later ticks");
    }

    #[test]
    fn tags_are_cleaned() {
        let raw = vec![" iso ".into(), "ISO".into(), "".into(), "two  words".into(), "x".repeat(100)];
        let c = clean_tags(raw);
        assert_eq!(c[..2], ["iso".to_string(), "two words".to_string()]);
        assert_eq!(c[2].len(), MAX_TAG_LEN);
        assert_eq!(clean_tags((0..50).map(|i| format!("t{i}")).collect()).len(), MAX_TAGS);
    }

    #[tokio::test]
    async fn recheck_goes_to_the_engine_and_keeps_the_torrent_in_the_library() {
        let (engine, m, _) = setup(0);
        m.add(mag(1), None, vec![]).await.unwrap();
        m.set_category(&id(1), Some("Linux".into())).unwrap();
        m.recheck(&id(1)).await.unwrap();
        assert_eq!(engine.rechecked(), [id(1)]);
        assert_eq!(m.snapshot().await.unwrap()[0].category.as_deref(), Some("Linux"));
        assert!(matches!(m.recheck(&id(9)).await, Err(EngineError::NotFound)));
    }

    #[tokio::test]
    async fn priority_splits_the_overall_limit_and_falls_back_to_the_torrents_own_limit() {
        let (engine, m, settings) = setup(0);
        m.add(mag(1), None, vec![]).await.unwrap();
        m.add(mag(2), None, vec![]).await.unwrap();
        m.set_torrent_limits(&id(2), 0, 50).await.unwrap();
        {
            let mut s = settings.lock().unwrap();
            s.limits_enabled = true;
            s.down_limit_kib = 1000;
        }

        // All Normal: the overall limit alone shares it; each torrent keeps just its own limit.
        m.tick().await.unwrap();
        assert_eq!(engine.live_limits(&id(1)), Limits::default());
        assert_eq!(engine.live_limits(&id(2)), Limits { down_bps: None, up_bps: Some(50 * 1024) });

        m.set_priority(&id(1), Priority::High).unwrap();
        m.set_priority(&id(2), Priority::Low).unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!((v[0].priority, v[1].priority), (Priority::High, Priority::Low));
        assert_eq!(engine.live_limits(&id(1)).down_bps, Some(800 * 1024));
        assert_eq!(engine.live_limits(&id(2)), Limits { down_bps: Some(200 * 1024), up_bps: Some(50 * 1024) }, "own upload limit still holds");

        // Without an overall limit there is nothing to share.
        settings.lock().unwrap().down_limit_kib = 0;
        m.tick().await.unwrap();
        assert_eq!(engine.live_limits(&id(1)), Limits::default());
    }

    #[tokio::test]
    async fn a_torrent_keeps_its_own_speed_limits_and_gets_them_back_after_an_engine_restart() {
        let (engine, m, _) = setup(0);
        m.add(mag(1), None, vec![]).await.unwrap();
        m.add(mag(2), None, vec![]).await.unwrap();
        m.set_torrent_limits(&id(1), 500, 0).await.unwrap();
        let v = m.snapshot().await.unwrap();
        assert_eq!((v[0].limit_down_kib, v[0].limit_up_kib), (500, 0));
        assert_eq!((v[1].limit_down_kib, v[1].limit_up_kib), (0, 0), "other torrents are not touched");
        assert_eq!(engine.torrent_limits(&id(1)), Limits { down_bps: Some(500 * 1024), up_bps: None });

        // The engine forgets them when its session is rebuilt; the next tick puts them back, only for the torrent that has some.
        engine.forget_torrent_limits();
        m.tick().await.unwrap();
        assert_eq!(engine.torrent_limits(&id(1)), Limits { down_bps: Some(500 * 1024), up_bps: None });
        assert_eq!(engine.torrent_limits(&id(2)), Limits::default());

        // Huge values are held to what the engine can take; zero on both takes the limits away.
        m.set_torrent_limits(&id(1), u32::MAX, 10).await.unwrap();
        assert_eq!(m.snapshot().await.unwrap()[0].limit_down_kib, MAX_LIMIT_KIB);
        m.set_torrent_limits(&id(1), 0, 0).await.unwrap();
        engine.forget_torrent_limits();
        m.tick().await.unwrap();
        assert_eq!(engine.torrent_limits(&id(1)), Limits::default());
        assert!(matches!(m.set_torrent_limits(&id(9), 100, 100).await, Err(EngineError::NotFound)));
    }

    #[tokio::test]
    async fn a_torrent_that_finishes_is_moved_to_the_completed_folder_once() {
        let dest = std::env::temp_dir().join(format!("drift-done-{}", std::process::id()));
        let (engine, m, settings) = setup(0);
        settings.lock().unwrap().move_on_complete = Some(dest.clone());
        m.add(mag(1), None, vec![]).await.unwrap();
        m.add(mag(2), None, vec![]).await.unwrap();
        m.tick().await.unwrap();
        assert!(!m.has_pending_moves(), "nothing to move while downloading");
        engine.advance(&id(1), 10_000);
        m.tick().await.unwrap();
        assert!(m.has_pending_moves());
        m.run_pending_moves().await;
        assert_eq!(engine.output_dir(&id(1)), Some(dest.clone()));
        assert_eq!(engine.output_dir(&id(2)), Some("D:/dl".into()), "unfinished torrents stay put");
        assert!(!m.has_pending_moves());
        m.tick().await.unwrap();
        assert!(!m.has_pending_moves(), "a finished torrent is moved once, not at every tick");
        std::fs::remove_dir_all(dest).ok();
    }

    /// The ticker asks for the waiting moves at every tick, also while one takes minutes.
    #[tokio::test]
    async fn finished_torrents_are_moved_one_after_another_and_each_once() {
        let dest = std::env::temp_dir().join(format!("drift-one-mover-{}", std::process::id()));
        let (engine, m, settings) = setup(0);
        let m = Arc::new(m);
        settings.lock().unwrap().move_on_complete = Some(dest.clone());
        for n in 1..=3 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        m.tick().await.unwrap();
        (1..=3).for_each(|n| engine.advance(&id(n), 10_000));
        m.tick().await.unwrap();
        engine.hold_moves(true);
        let movers: Vec<_> = (0..4).map(|_| tokio::spawn({ let m = m.clone(); async move { m.run_pending_moves().await } })).collect();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(engine.moves_started().len(), 1, "one at a time");
        assert!((1..=3).all(|n| m.is_moving(&id(n))), "the others are still waiting for theirs");
        engine.hold_moves(false);
        for t in movers {
            t.await.unwrap();
        }
        let mut moved = engine.moves_started();
        moved.sort();
        assert_eq!(moved, [id(1), id(2), id(3)]);
        assert!(!m.has_pending_moves());
        std::fs::remove_dir_all(dest).ok();
    }

    #[tokio::test]
    async fn a_user_paused_torrent_is_never_resumed_by_the_queue() {
        use TorrentState::*;
        let (_, m, _) = setup(2);
        for n in 1..=3 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        m.pause(&id(2)).await.unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(1, Downloading), (2, Paused), (3, Downloading)], "the paused torrent's slot goes to the next in line");
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(1, Downloading), (2, Paused), (3, Downloading)]);
    }

    #[tokio::test]
    async fn pausing_a_queued_torrent_keeps_it_out_of_a_slot_that_frees_up() {
        use TorrentState::*;
        let (engine, m, _) = setup(1);
        for n in 1..=2 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Downloading), (2, Queued)]);
        // The engine has it stopped already and refuses to pause it twice; the pause still counts.
        m.pause(&id(2)).await.unwrap();
        assert_eq!(states(&m.snapshot().await.unwrap()), [(1, Downloading), (2, Paused)], "shown as paused at once, not after the next round");
        engine.advance(&id(1), 10_000);
        m.tick().await.unwrap();
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Seeding), (2, Paused)]);
    }

    #[tokio::test]
    async fn pausing_and_resuming_many_at_once_ends_where_one_by_one_would() {
        use TorrentState::*;
        let (engine, m, _) = setup(2);
        m.add(mag(1), None, vec![]).await.unwrap();
        engine.advance(&id(1), 10_000); // one of them is seeding
        for n in 2..=5 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Seeding), (2, Downloading), (3, Downloading), (4, Queued), (5, Queued)]);
        let all: Vec<TorrentId> = (1..=5).map(id).collect();

        m.pause_many(&all).await.unwrap();
        assert!(states(&m.tick().await.unwrap()).iter().all(|(_, s)| *s == Paused), "queued ones included, and none takes a freed slot");

        m.resume_many(&all).await.unwrap();
        let v = m.snapshot().await.unwrap();
        assert_eq!(states(&v), [(1, Seeding), (2, Downloading), (3, Downloading), (4, Queued), (5, Queued)]);
        let running = engine.list().await.unwrap().iter().filter(|t| t.state == Downloading).count();
        assert_eq!(running, 2, "only the two with a slot run in the engine");

        // A torrent that isn't there fails, and the rest are still done.
        let mut some = vec![id(99)];
        some.extend(all.clone());
        assert!(matches!(m.pause_many(&some).await, Err(EngineError::NotFound)));
        assert!(states(&m.tick().await.unwrap()).iter().all(|(_, s)| *s == Paused));
        assert!(matches!(m.resume_many(&some).await, Err(EngineError::NotFound)));
        assert_eq!(states(&m.tick().await.unwrap())[0], (1, Seeding));
    }

    #[tokio::test]
    async fn a_torrent_first_seen_paused_stays_paused() {
        use TorrentState::*;
        let (engine, m, _) = setup(2);
        let mut req = mag(9);
        req.paused = true;
        engine.add(req).await.unwrap(); // added behind the manager's back, e.g. by an older version
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(9, Paused)]);
        assert_eq!(m.tick().await.unwrap()[0].stats.state, Paused);
    }

    #[tokio::test]
    async fn prioritize_wakes_a_waiting_torrent_and_is_harmless_on_a_running_one() {
        use TorrentState::*;
        let (_, m, _) = setup(1);
        for n in 1..=3 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        m.tick().await.unwrap();
        // already running: must not fail
        m.prioritize(&id(1)).await.unwrap();
        // a queued torrent jumps the queue and takes the slot
        m.prioritize(&id(3)).await.unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(1, Queued), (2, Queued), (3, Downloading)]);
        assert!(matches!(m.prioritize(&id(99)).await, Err(crate::engine::EngineError::NotFound)));
    }

    #[tokio::test]
    async fn moving_a_torrent_to_the_top_swaps_who_runs() {
        use TorrentState::*;
        let (_, m, _) = setup(1);
        for n in 1..=3 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        m.tick().await.unwrap();
        m.move_in_queue(&id(3), Move::Top).await.unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v), [(1, Queued), (2, Queued), (3, Downloading)]);
        assert_eq!(v.iter().find(|t| t.stats.id == id(3)).unwrap().queue_pos, Some(1));
    }

    #[tokio::test]
    async fn unlimited_slots_queue_nothing() {
        let (_, m, _) = setup(0);
        for n in 1..=6 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        assert!(m.tick().await.unwrap().iter().all(|t| t.stats.state == TorrentState::Downloading));
    }

    #[tokio::test]
    async fn the_ratio_goal_stops_seeding_once_and_respects_a_later_resume() {
        use TorrentState::*;
        let (engine, m, settings) = setup(3);
        settings.lock().unwrap().default_goal = Goal { ratio: Some(1.0), minutes: None };
        m.add(mag(1), None, vec![]).await.unwrap();
        engine.advance(&id(1), 10_000);
        m.tick().await.unwrap();
        assert_eq!(m.tick().await.unwrap()[0].stats.state, Seeding, "ratio 0 so far: keep seeding");

        engine.set_uploaded(&id(1), 1000); // fake torrents are 1000 bytes: ratio 1.0
        let v = m.tick().await.unwrap();
        assert_eq!(v[0].stats.state, Paused);
        assert_eq!(v[0].note.as_deref(), Some("Seeding goal reached"));

        m.resume(&id(1)).await.unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(v[0].stats.state, Seeding, "the goal fires once; the user's resume is respected");
        assert_eq!(v[0].note, None);

                assert_eq!(v[0].goal, None, "the default goal is not the torrent's own");

        m.set_goal(&id(1), Some(Goal { ratio: Some(1.0), minutes: None })).unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(v[0].stats.state, Paused, "a new goal re-arms it");
        assert_eq!(v[0].goal, Some(Goal { ratio: Some(1.0), minutes: None }), "and the goal dialog can show it");
    }

    #[tokio::test]
    async fn quarter_second_ticks_reach_the_time_goal_without_counting_pauses() {
        let (engine, m, settings) = setup(0);
        settings.lock().unwrap().default_goal = Goal { minutes: Some(1), ratio: None };
        let id = m.add(mag(1), None, vec![]).await.unwrap();
        engine.advance(&id, 10_000);
        let mut now = Instant::now();
        m.tick_with_clock(|| now).await.unwrap();
        for i in 1..=240 {
            if i == 4 {
                m.pause(&id).await.unwrap();
                now += std::time::Duration::from_secs(9);
                m.tick_with_clock(|| now).await.unwrap();
                engine.resume(&id).await.unwrap();
                m.tick_with_clock(|| now).await.unwrap();
            }
            now += std::time::Duration::from_millis(250);
            let row = m.tick_with_clock(|| now).await.unwrap().remove(0);
            assert_eq!(row.stats.state, if i < 240 { TorrentState::Seeding } else { TorrentState::Paused });
        }
        assert_eq!(m.state.lock().unwrap().lib[&id].seed_secs, 60);
        m.resume(&id).await.unwrap();
        assert_eq!(m.tick().await.unwrap()[0].stats.state, TorrentState::Seeding);
    }

    #[tokio::test]
    async fn the_minimum_seed_time_holds_back_the_goal() {
        let (engine, m, settings) = setup(3);
        {
            let mut s = settings.lock().unwrap();
            s.default_goal = Goal { ratio: Some(0.5), minutes: None };
            s.min_seed_minutes = 60;
        }
        m.add(mag(1), None, vec![]).await.unwrap();
        engine.advance(&id(1), 10_000);
        engine.set_uploaded(&id(1), 5000);
        m.tick().await.unwrap();
        assert_eq!(m.tick().await.unwrap()[0].stats.state, TorrentState::Seeding, "ratio 5.0 but under the 60 minute minimum");
    }

    #[tokio::test]
    async fn categories_tags_and_removal() {
        let (engine, m, settings) = setup(3);
        settings.lock().unwrap().categories = vec![Category { name: "Linux".into(), save_path: Some("E:/linux".into()) }];
        let a = m.add(mag(1), Some("Linux".into()), vec!["iso".into()]).await.unwrap();
        m.add(mag(2), None, vec![]).await.unwrap();
        let v = m.snapshot().await.unwrap();
        let one = v.iter().find(|t| t.stats.id == a).unwrap();
        assert_eq!((one.category.as_deref(), one.tags.clone()), (Some("Linux"), vec!["iso".to_string()]));
        assert_eq!(engine.output_dir(&a), Some("E:/linux".into()), "the category folder reaches the engine");
        assert_eq!(engine.output_dir(&id(2)), Some("D:/dl".into()), "no category: the default download folder");

        m.set_category(&a, None).unwrap();
        m.set_tags(&a, vec!["a".into(), "b".into()]).unwrap();
        let v = m.snapshot().await.unwrap();
        let one = v.iter().find(|t| t.stats.id == a).unwrap();
        assert_eq!((one.category.clone(), one.tags.len()), (None, 2));

        m.remove(&a, false).await.unwrap();
        assert_eq!(m.snapshot().await.unwrap().len(), 1);
    }


    fn clock_at(weekday: u8, minute: u16) -> (Clock, Arc<std::sync::atomic::AtomicU32>) {
        let cell = Arc::new(std::sync::atomic::AtomicU32::new(u32::from(weekday) * 10_000 + u32::from(minute)));
        let c = cell.clone();
        (Arc::new(move || { let v = c.load(std::sync::atomic::Ordering::Relaxed); ((v / 10_000) as u8, (v % 10_000) as u16) }), cell)
    }

    #[tokio::test]
    async fn a_schedule_slot_replaces_the_global_limits_and_hands_them_back_afterwards() {
        use crate::schedule::{Schedule, Slot, MON};
        let engine = Arc::new(FakeEngine::new());
        let settings = Arc::new(Mutex::new(Settings {
            limits_enabled: true,
            down_limit_kib: 5000,
            up_limit_kib: 0,
            schedule: Schedule { enabled: true, slots: vec![Slot { days: MON, from_min: 9 * 60, to_min: 17 * 60, down_kib: 100, up_kib: 50 }] },
            ..Settings::default()
        }));
        let (clock, now) = clock_at(0, 8 * 60);
        let m = Manager::with_clock(engine.clone(), Arc::new(MemoryMetaStore::default()), settings, clock);

        m.tick().await.unwrap();
        assert_eq!(engine.limits(), Limits { down_bps: Some(5000 * 1024), up_bps: None }, "before the slot: global limits");
        assert!(!m.limits_status().scheduled);

        now.store(10 * 60, std::sync::atomic::Ordering::Relaxed); // Monday 10:00
        m.tick().await.unwrap();
        assert_eq!(engine.limits(), Limits { down_bps: Some(100 * 1024), up_bps: Some(50 * 1024) });
        assert!(m.limits_status().scheduled);

        now.store(17 * 60, std::sync::atomic::Ordering::Relaxed); // slot ended
        m.tick().await.unwrap();
        assert_eq!(engine.limits(), Limits { down_bps: Some(5000 * 1024), up_bps: None });
    }

    fn vpn(name: &str, up: bool) -> Vec<Adapter> {
        vec![Adapter { name: name.into(), description: String::new(), up, has_ipv4: true }]
    }

    fn guarded(adapter: &str) -> (Arc<FakeEngine>, Manager) {
        let (engine, m, settings) = setup(5);
        settings.lock().unwrap().vpn_guard = guard::VpnGuard { enabled: true, adapter: Some(adapter.into()), auto_resume: true };
        (engine, m)
    }

    #[tokio::test]
    async fn the_vpn_guard_pauses_everything_holds_the_queue_and_resumes_only_its_own() {
        use TorrentState::*;
        let (engine, m) = guarded("proton");
        for n in 1..=3 {
            m.add(mag(n), None, vec![]).await.unwrap();
        }
        m.pause(&id(3)).await.unwrap(); // the user paused this one themselves

        let up = m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        assert_eq!((up.state, up.paused), (Verdict::Protected, 0));
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Downloading), (2, Downloading), (3, Paused)]);

        let down = m.guard_check(&vpn("ProtonVPN", false)).await.unwrap();
        assert_eq!((down.state, down.paused), (Verdict::Unprotected, 2));
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Paused), (2, Paused), (3, Paused)]);

        // while held: a new torrent starts paused, resume is refused, and the queue doesn't leak anything out
        assert!(matches!(m.add(mag(9), None, vec![]).await, Err(EngineError::Blocked)), "a magnet is not looked up");
        m.add(torrent_file(4), None, vec![]).await.unwrap();
        assert!(matches!(m.resume(&id(1)).await, Err(EngineError::Blocked)));
        assert!(matches!(m.prioritize(&id(1)).await, Err(EngineError::Blocked)));
        let v = m.tick().await.unwrap();
        assert!(v.iter().all(|t| t.stats.state != Downloading), "{:?}", states(&v));
        assert!(engine.list().await.unwrap().iter().all(|t| t.state != Downloading));

        // the adapter returns: the guard's own torrents resume, the user's paused one stays paused
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        let v = m.tick().await.unwrap();
        assert_eq!(states(&v)[..2], [(1, Downloading), (2, Downloading)]);
        assert_eq!(states(&v)[2], (3, Paused));
    }

    /// A .torrent file, for which nobody has to be asked.
    fn torrent_file(n: u32) -> AddRequest {
        AddRequest::new(AddSource::FileBytes(format!("{n:040x}").into_bytes()))
    }

    /// The app starts while the VPN is down, twice in a row; then the VPN comes back.
    #[tokio::test]
    async fn torrents_held_since_the_start_run_again_when_the_vpn_is_back() {
        use TorrentState::*;
        for auto_resume in [true, false] {
            let engine = Arc::new(FakeEngine::new());
            let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
            let start = || {
                let m = restarted(&engine, &store);
                m.settings.lock().unwrap().vpn_guard = guard::VpnGuard { enabled: true, adapter: Some("proton".into()), auto_resume };
                m
            };
            let m = start();
            for n in 1..=4 {
                m.add(mag(n), None, vec![]).await.unwrap();
            }
            engine.advance(&id(1), 1 << 30); // seeding
            engine.advance(&id(4), 1 << 30);
            m.tick().await.unwrap();
            m.pause(&id(3)).await.unwrap(); // by the user, like the finished one
            m.pause(&id(4)).await.unwrap();

            for _ in 0..2 {
                // What the engine does when it is started held.
                engine.set_held(true);
                for n in 1..=2 {
                    engine.force_state(&id(n), Paused);
                }
                let m = start();
                m.tick().await.unwrap();
                assert_eq!(engine.list().await.unwrap().iter().filter(|t| t.state != Paused).count(), 0, "nothing runs before the first check either");
                let s = m.guard_check(&vpn("ProtonVPN", false)).await.unwrap();
                assert_eq!((s.state, s.paused), (Verdict::Unprotected, 2));
            }
            let m = start();
            m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
            assert!(!engine.held());
            let v = states(&m.tick().await.unwrap());
            let want = if auto_resume { [(1, Seeding), (2, Downloading), (3, Paused), (4, Paused)] } else { [(1, Paused), (2, Paused), (3, Paused), (4, Paused)] };
            assert_eq!(v, want);
        }
    }

    #[tokio::test]
    async fn torrents_the_guard_paused_run_again_after_a_restart_with_the_vpn_up() {
        use TorrentState::*;
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let start = || {
            let m = restarted(&engine, &store);
            m.settings.lock().unwrap().vpn_guard = guard::VpnGuard { enabled: true, adapter: Some("proton".into()), auto_resume: true };
            m
        };
        let m = start();
        m.add(mag(1), None, vec![]).await.unwrap();
        m.guard_check(&vpn("ProtonVPN", false)).await.unwrap();
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Paused)]);
        engine.set_held(false); // a new engine, started with the VPN up
        let m = start();
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Downloading)]);
        // Said once: a pause by the user afterwards stays.
        m.pause(&id(1)).await.unwrap();
        let m = start();
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Paused)]);
    }

    /// The engine was started held, but the VPN is up by the time of the first check. Nothing says "paused" but the engine.
    #[tokio::test]
    async fn seeds_held_back_at_the_start_run_even_if_the_vpn_is_up_at_the_first_check() {
        use TorrentState::*;
        for auto_resume in [true, false] {
            let engine = Arc::new(FakeEngine::new());
            let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
            let m = restarted(&engine, &store);
            for n in 1..=3 {
                m.add(mag(n), None, vec![]).await.unwrap();
            }
            engine.advance(&id(1), 1 << 30);
            engine.advance(&id(3), 1 << 30);
            m.tick().await.unwrap();
            // Resumed by the user after its goal was reached.
            m.with_meta(&id(1), |m| m.goal_reached = true).unwrap();
            m.pause(&id(3)).await.unwrap();
            engine.start_held(&[id(1), id(2)]);
            let m = restarted(&engine, &store);
            m.settings.lock().unwrap().vpn_guard = guard::VpnGuard { enabled: true, adapter: Some("proton".into()), auto_resume };
            m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
            let want = if auto_resume { [(1, Seeding), (2, Downloading), (3, Paused)] } else { [(1, Paused), (2, Paused), (3, Paused)] };
            assert_eq!(states(&m.tick().await.unwrap()), want);
        }
    }

    #[tokio::test]
    async fn a_torrent_that_cant_be_resumed_when_the_vpn_returns_is_resumed_later() {
        use TorrentState::*;
        let (engine, m) = guarded("proton");
        for n in 1..=2 {
            m.add(mag(n), None, vec![]).await.unwrap();
            engine.advance(&id(n), 1 << 30);
        }
        m.tick().await.unwrap();
        m.guard_check(&vpn("ProtonVPN", false)).await.unwrap();
        engine.fail_resumes(true);
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        m.pause(&id(2)).await.unwrap(); // the user is faster
        engine.fail_resumes(false);
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        assert_eq!(states(&m.tick().await.unwrap()), [(1, Seeding), (2, Paused)]);
    }

    #[tokio::test]
    async fn a_move_to_a_folder_that_is_off_limits_says_why_it_failed() {
        let (engine, m) = guarded("proton");
        let a = m.add(mag(1), None, vec![]).await.unwrap();
        for (why, said) in [(crate::engine::OWN_FOLDER, "its own folders"), ("disk trouble", "Couldn't move the files. ")] {
            engine.fail_moves(Some(why));
            assert!(m.relocate(&a, &std::env::temp_dir()).await.is_err());
            let note = m.snapshot().await.unwrap()[0].note.clone().unwrap();
            assert!(note.contains(said) && note.ends_with("still in their old folder."), "{note}");
        }
    }

    #[tokio::test]
    async fn a_move_that_cannot_start_does_not_look_like_one_under_way() {
        let (engine, m) = guarded("proton");
        let file = std::env::temp_dir().join(format!("drift-not-a-folder-{}", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        m.settings.lock().unwrap().move_on_complete = Some(file.join("done"));
        let a = m.add(mag(1), None, vec![]).await.unwrap();
        m.tick().await.unwrap();
        engine.advance(&a, 1 << 30);
        m.tick().await.unwrap();
        // The guard holds: it waits.
        m.guard_check(&vpn("ProtonVPN", false)).await.unwrap();
        m.run_pending_moves().await;
        assert!(m.has_pending_moves() && m.is_moving(&a) && m.snapshot().await.unwrap()[0].note.is_none());
        // The folder can't be made: it failed, and says so.
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        m.run_pending_moves().await;
        assert!(!m.is_moving(&a) && !m.has_pending_moves());
        assert!(m.snapshot().await.unwrap()[0].note.as_deref().unwrap().starts_with("Couldn't move"));
        // Checking the files again is the end of that.
        m.recheck(&a).await.unwrap();
        assert!(m.snapshot().await.unwrap()[0].note.is_none());
        let _ = std::fs::remove_file(&file);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_magnet_added_while_held_is_fetched_when_the_vpn_is_back() {
        let (_, m) = guarded("proton");
        let m = Arc::new(m);
        m.guard_check(&vpn("ProtonVPN", false)).await.unwrap();
        m.add_later(mag(1), None, vec![]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let v = m.snapshot().await.unwrap();
        assert_eq!((v[0].stats.state, v[0].stats.error.clone()), (TorrentState::Checking, None), "it waits, it did not fail");
        m.guard_check(&vpn("ProtonVPN", true)).await.unwrap();
        let mm = m.clone();
        for _ in 0..100 {
            if mm.state.lock().unwrap().adding.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(states(&m.tick().await.unwrap()), [(1, TorrentState::Downloading)]);
    }

    #[tokio::test]
    async fn an_unchosen_adapter_counts_as_unprotected_and_off_is_hands_off() {
        let (_, m) = guarded("");
        m.add(mag(1), None, vec![]).await.unwrap();
        assert_eq!(m.guard_check(&[]).await.unwrap().state, Verdict::Unprotected);
        assert_eq!(m.tick().await.unwrap()[0].stats.state, TorrentState::Paused);

        let (_, m, _) = setup(5);
        m.add(mag(1), None, vec![]).await.unwrap();
        assert_eq!(m.guard_check(&[]).await.unwrap().state, Verdict::Off);
        assert_eq!(m.tick().await.unwrap()[0].stats.state, TorrentState::Downloading);
    }

    /// A manager that restarts over the same engine and library, as the app does.
    fn restarted(engine: &Arc<FakeEngine>, store: &Arc<dyn MetaStore>) -> Manager {
        Manager::new(engine.clone(), store.clone(), Arc::new(Mutex::new(Settings::default())))
    }

    #[tokio::test]
    async fn data_deleted_while_closed_is_held_paused_not_downloaded_again() {
        use TorrentState::*;
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let first = restarted(&engine, &store);
        let a = first.add(mag(1), None, vec![]).await.unwrap();
        first.tick().await.unwrap();
        engine.advance(&a, 1 << 30);
        let total = first.tick().await.unwrap()[0].stats.total_bytes;
        assert!(total > 0, "the fake torrent has a size");
        drop(first);

        // The files are deleted while the app is closed: the engine starts over from nothing.
        engine.set_progress(&a, 0);
        let second = restarted(&engine, &store);
        let v = second.tick().await.unwrap();
        assert_eq!(v[0].stats.state, Paused);
        assert!(v[0].note.as_deref().unwrap().starts_with("Files missing"));
        assert_eq!(engine.list().await.unwrap()[0].state, Paused, "the engine itself is stopped");
        assert_eq!(second.tick().await.unwrap()[0].stats.state, Paused, "and the queue leaves it alone");

        // Resume is the user's "download it again": it runs, and isn't held a second time.
        second.resume(&a).await.unwrap();
        let v = second.tick().await.unwrap();
        assert_eq!((v[0].stats.state, v[0].note.clone()), (Downloading, None));
    }

    #[tokio::test]
    async fn download_again_is_remembered_even_if_the_app_closes_soon_after() {
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let first = restarted(&engine, &store);
        let a = first.add(mag(1), None, vec![]).await.unwrap();
        first.tick().await.unwrap();
        engine.advance(&a, 1 << 30);
        let total = first.tick().await.unwrap()[0].stats.total_bytes;
        drop(first);

        engine.set_progress(&a, 0);
        let second = restarted(&engine, &store);
        assert!(second.tick().await.unwrap()[0].note.is_some());
        second.resume(&a).await.unwrap();
        engine.set_progress(&a, total / 33); // about 3% fetched, then the app closes without the 30 s save
        second.tick().await.unwrap();
        drop(second);

        let third = restarted(&engine, &store);
        assert!(third.tick().await.unwrap()[0].note.is_none(), "not held again for what it fetched itself");
    }

    #[tokio::test]
    async fn a_few_lost_pieces_and_brand_new_torrents_are_not_held() {
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let first = restarted(&engine, &store);
        let a = first.add(mag(1), None, vec![]).await.unwrap();
        first.tick().await.unwrap();
        engine.advance(&a, 1 << 30);
        let total = first.tick().await.unwrap()[0].stats.total_bytes;
        drop(first);

        // An unclean close that lost under 2%.
        engine.set_progress(&a, total - total / 100);
        let second = restarted(&engine, &store);
        assert!(second.tick().await.unwrap()[0].note.is_none());

        // A torrent added now has nothing to lose, even though its folder doesn't exist yet.
        let b = second.add(mag(2), None, vec![]).await.unwrap();
        let v = second.tick().await.unwrap();
        assert!(v.iter().find(|t| t.stats.id == b).unwrap().note.is_none());
    }

    /// A torrent whose files another program had open at the start: held as missing, then a later check finds them.
    #[tokio::test]
    async fn files_found_again_end_the_hold_unless_the_user_paused_it() {
        use TorrentState::*;
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let first = restarted(&engine, &store);
        let (a, b, c) = (first.add(mag(1), None, vec![]).await.unwrap(), first.add(mag(2), None, vec![]).await.unwrap(), first.add(mag(3), None, vec![]).await.unwrap());
        first.tick().await.unwrap();
        let total = engine.list().await.unwrap()[0].total_bytes;
        for (t, bytes) in [(&a, total / 2), (&b, total / 2), (&c, total)] {
            engine.advance(t, bytes);
        }
        first.tick().await.unwrap();
        drop(first);

        for t in [&a, &b, &c] {
            engine.set_progress(t, 0);
            engine.force_state(t, Downloading);
        }
        let second = restarted(&engine, &store);
        assert!(second.tick().await.unwrap().iter().all(|t| t.stats.state == Paused && t.note.is_some()));
        assert!(second.tick().await.unwrap().iter().all(|t| t.note.is_some()), "still gone, still held");
        second.pause(&b).await.unwrap();
        for (t, bytes) in [(&a, total / 2), (&b, total / 2), (&c, total)] {
            engine.set_progress(t, bytes);
        }
        second.tick().await.unwrap();
        let v = second.tick().await.unwrap();
        let of = |id: &TorrentId| v.iter().find(|t| &t.stats.id == id).unwrap();
        assert_eq!((of(&a).stats.state, of(&a).note.clone()), (Downloading, None));
        assert_eq!(of(&b).stats.state, Paused, "the user's pause stays");
        assert_ne!(of(&c).stats.state, Paused, "a finished one seeds again");
    }

    /// A store on a disk that is full for a while.
    #[derive(Default)]
    struct FullDisk(MemoryMetaStore, std::sync::atomic::AtomicBool);

    impl MetaStore for FullDisk {
        fn load(&self) -> Library {
            self.0.load()
        }
        fn save(&self, library: &Library) -> std::io::Result<()> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) { Err(std::io::ErrorKind::StorageFull.into()) } else { self.0.save(library) }
        }
    }

    #[tokio::test]
    async fn a_save_that_failed_is_tried_again() {
        let store = Arc::new(FullDisk::default());
        let m = Manager::new(Arc::new(FakeEngine::new()), store.clone(), Arc::new(Mutex::new(Settings::default())));
        let a = m.add(mag(1), None, vec![]).await.unwrap();
        m.tick().await.unwrap();
        store.1.store(true, std::sync::atomic::Ordering::SeqCst);
        m.set_category(&a, Some("Docs".into())).unwrap();
        store.1.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(store.load()[&a].category, None);
        m.state.lock().unwrap().last_save = Instant::now().checked_sub(std::time::Duration::from_secs(SAVE_EVERY_SECS)).expect("the PC has been on that long");
        m.tick().await.unwrap();
        assert_eq!(store.load()[&a].category.as_deref(), Some("Docs"));
    }

    #[tokio::test]
    async fn an_unknown_torrent_gets_no_entry() {
        let (_, m, _) = setup(0);
        let gone = |r: Result<()>| assert!(matches!(r, Err(EngineError::NotFound)));
        gone(m.set_category(&id(9), Some("x".into())));
        gone(m.set_tags(&id(9), vec!["x".into()]));
        gone(m.set_goal(&id(9), None));
        gone(m.set_priority(&id(9), Priority::High));
        gone(m.set_torrent_limits(&id(9), 1, 1).await);
        assert!(m.state.lock().unwrap().lib.is_empty());
    }

    /// The bytes of a file are not kept, so an add that was cut off leaves nothing behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_whose_add_was_cut_off_leaves_no_entry() {
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let first = Arc::new(restarted(&engine, &store));
        engine.hold_adds(true);
        let a = first.add_later(AddRequest::new(AddSource::FileBytes(format!("btih:{:040x}", 4).into_bytes())), Some("Docs".into()), vec![]).await.unwrap();
        assert!(store.load().contains_key(&a));
        let second = Arc::new(restarted(&engine, &store));
        second.resume_pending().await;
        assert!(store.load().is_empty() && second.snapshot().await.unwrap().is_empty());

        engine.hold_adds(false);
        let mm = first.clone();
        until("the add to finish", move || mm.state.lock().unwrap().adding.is_empty()).await;
        assert!(store.load().get(&a).is_some_and(|m| m.pending.is_none()), "one that did finish is kept");
        let third = Arc::new(restarted(&engine, &store));
        third.resume_pending().await;
        assert!(store.load().contains_key(&a));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_address_is_shown_by_its_site_not_with_the_key_in_it() {
        let engine = Arc::new(FakeEngine::new());
        engine.hold_adds(true);
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let first = Arc::new(restarted(&engine, &store));
        first.add_later(AddRequest::new(AddSource::Url("https://user:pw@indexer.example/dl/1.torrent?apikey=SECRET".into())), None, vec![]).await.unwrap();
        let second = Arc::new(restarted(&engine, &store));
        second.resume_pending().await;
        for m in [first, second] {
            assert_eq!(m.snapshot().await.unwrap()[0].stats.name, "indexer.example");
        }
    }

    #[test]
    fn what_counts_as_lost() {
        assert!(!data_lost(0, 0), "never had anything");
        assert!(data_lost(500, 0), "everything gone");
        assert!(data_lost(1000, 900), "a file or more gone");
        assert!(!data_lost(1000, 990), "a piece or two not flushed");
        assert!(!data_lost(1000, 1000));
    }

    #[tokio::test]
    async fn bookkeeping_survives_a_restart() {
        let engine = Arc::new(FakeEngine::new());
        let store: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::default());
        let settings = Arc::new(Mutex::new(Settings::default()));
        let first = Manager::new(engine.clone(), store.clone(), settings.clone());
        let a = first.add(mag(1), Some("Docs".into()), vec!["x".into()]).await.unwrap();
        first.pause(&a).await.unwrap();
        drop(first);

        let second = Manager::new(engine, store, settings);
        let v = second.tick().await.unwrap();
        assert_eq!(v[0].category.as_deref(), Some("Docs"));
        assert_eq!(v[0].stats.state, TorrentState::Paused, "still user-paused after the restart");
    }
}
