# Architecture

## Goals
Fast, light, native-feeling. Reuse a mature engine; spend our effort on UX, queueing, and polish.

## Layers

```
┌───────────────────────── Tauri process ─────────────────────────┐
│  Svelte UI (WebView2)                                           │
│    src/lib/api  ── typed invoke + event wrapper (only IPC door) │
│    src/lib/stores ── view state, derived filters/sorts          │
│    src/components ── presentational Svelte                      │
│            ▲ IPC (commands down, snapshots up)                  │
│  ──────────┼─────────────────────────────────────────────────  │
│  src-tauri/src                                                  │
│    main.rs        composition root: builds & wires everything   │
│    commands.rs    thin IPC handlers → core services             │
│    core/          domain logic, NO I/O libs, NO librqbit        │
│      queue.rs       max-active scheduling, priorities           │
│      rules.rs       seed ratio/time goals, move-on-complete     │
│      bandwidth.rs   priority: split the overall limit by weight │
│      model.rs       Torrent, Snapshot, AddRequest, Limits…      │
│    engine/                                                      │
│      mod.rs         trait TorrentEngine  (contract, owned by core)
│      rqbit.rs       adapter over librqbit (ONLY file using it)  │
│      fake.rs        in-memory engine for tests                  │
│    store/         trait SettingsStore + JSON file impl          │
│    platform/      tray, notifications, magnet/.torrent handler, │
│                   single-instance, autostart                    │
└─────────────────────────────────────────────────────────────────┘
```

## Workspace split (headless support)

Headless mode needs the engine and logic to run without a window, so the Rust code is a Cargo workspace. Paths above under `src-tauri/src/{core,engine,store,search}` live in `crates/drift-core/src/`.

```
crates/drift-core    core/, engine/, store/, search/   (no Tauri, no UI)
crates/drift-server  headless binary: HTTP API + watch folder (depends on drift-core)
src-tauri            Tauri app: commands.rs, platform/  (depends on drift-core)
```
Both binaries are composition roots: each builds the engine, store, and search registry and wires `core`. `drift-core` must never depend on `tauri`, `axum`, or `webview`.

## IP filter

Network settings changes and IP list refreshes share the network update lock so an older refresh cannot restore a previous proxy. Ordinary patches need only the settings commit lock. A network patch is reapplied to the latest settings after fetching lists so an unrelated patch made during the download survives.

`core::netctl` tracks the source of each IP list and caches copies under `<data>/ipfilter/{lists,lists-next}`. It stages the merged ranges in the inactive file of the pair `active.txt` and `active-next.txt`. The engine reads that path through `set_network` when it starts a session (D-29). Only after the engine accepts the candidate does an atomic write of `state.json` select the active files and counts. An unreadable cache aborts the refresh. A previous copy can cover a failed fetch from the same source. A replacement source must supply its own data.

Lists are untrusted input, and some are served over plain HTTP, so:
- strict parsing, bad lines skipped and counted, never executed or interpolated anywhere;
- download and decompressed size caps; zip entries read by name from a whitelist (`ipfilter.dat`, `*.txt`, `*.p2p`), no path extraction to disk;
- sanity limits: empty list or one covering more than 25% of IPv4 space is rejected and the last good list stays (a hostile or broken list must not silently cut you off from the swarm);
- HTTPS preferred and warned about when absent; no redirects to other schemes.

Honest expectation: IP lists reduce contact with some known-bad ranges but are not privacy protection (that is a VPN/bind-interface job) and old eMule-era lists can also block legitimate peers. The UI says so in one line next to the toggle.

## Search (extension point)

Search sources are providers behind a consumer-owned contract, registered in the composition root. Adding a source = adding a file and one registry line.

```rust
#[async_trait]
pub trait SearchProvider: Send + Sync {
    fn id(&self) -> &str;                 // stable key, e.g. "torznab:<name>", "archive-org"
    fn name(&self) -> &str;               // shown in UI
    async fn search(&self, q: &SearchQuery) -> Result<Vec<SearchResult>, ProviderError>;
}
// SearchResult { title, magnet|torrent_url, info_hash?, size?, seeders?, leechers?, published?, category?, provider_id }
```

`core::search::Aggregator` fans out to all enabled providers in parallel with a per-provider timeout (default 6 s), reports per-provider status (ok / failed / timed out) alongside results, de-duplicates by info-hash (merging seeder counts and source badges), and ranks by seeders. One provider failing never fails the search. No result caching beyond the current query.

Search sources shipped with Drift (no scrapers for third-party indexes are bundled — see D-8) are **bundled plugins**, built from `crates/drift-search-plugin` (one small program, started with the source's name):
- `torznab` — any Torznab/Newznab-style endpoint the user configures (Jackett, Prowlarr, and similar), as a list of indexers in the plugin's settings form. Each indexer's API key is a secret of its row, kept in the plugin secrets file, not in the settings JSON. Results carry the indexer's name as their badge.
- `archive_org` — Internet Archive advanced search, torrents of public items.

The app itself has no built-in provider any more: `core::plugins` wraps every enabled search plugin as a `SearchProvider` (`ExternalSearchProvider`), and the aggregator can't tell them from any other source. See `docs/PLUGINS.md` and `docs/PLUGIN_PROTOCOL.md`.

Simulator plugins (kind `simulator`): `core::simulator::run` (spawned in the composition roots) sends `torrents_updated` to each enabled one; `Service::simulator_states` / `set_simulation` back the torrent context menu (IPC `simulator_states`, `set_simulation`; HTTP `GET /simulators`, `PUT /simulators/{id}/{hash}`). Core never interprets what a simulator does.

## Headless server (`drift-server`)

`drift-server --data-dir <folder> [--bind addr] [--ui-dir folder]` runs the same engine, queue, rules, filters, guard, watch folder and search with no UI (full guide: `docs/HEADLESS.md`). axum binds to `127.0.0.1:8793` by default; **every** route except `GET /api/health` needs `Authorization: Bearer <token>` (token created on first start, kept in `server.json`). Routes live under `/api` and mirror the IPC commands; `GET /api/events` is a server-sent-event stream (`snapshot`, `completed`, `guard`, `watch`), which ends when the server is asked to stop (`Shared::stopping`). Same JSON models as the IPC; errors are `{code, message}`. Shared logic is in `drift-core::{background, service}`, the HTTP layer only translates. `drift.lock` in the data folder keeps the app and the server from sharing one folder. The web UI is the desktop frontend with `src/lib/api/http.ts` as its transport, chosen when `/api/health` answers.

## Playlist

`core::playlist` builds an `.m3u8` for multi-file torrents: keep audio/video files, natural-sort by path (so `E2` precedes `E10`), relative paths, UTF-8. Written next to the data on completion (setting, default on) and on demand from the context menu ("Copy playlist" / "Create playlist"). Pure function over the file list, unit-tested.

Dependencies point one way: `commands → core → (engine trait, store trait)`; `rqbit.rs`, `store/json.rs`, `platform/*` implement or sit beside them. `core` imports nothing from Tauri or librqbit.

## Folders that are off limits
`core::off_limits::OffLimits` (built once in each composition root) knows the folders no torrent may be saved in: the data folder except `downloads` in it and the save folders that were set in it when the program started (never the data folder itself, nor `plugins`, `session` and `ipfilter`), the plugins that come with the program, and the Startup folders of this user and of everybody. `Service` refuses them as a move target or a folder setting (`invalid_input`), and the engine refuses any add or move of which a single file would land there. Folders are compared by real name and by volume and file number, so links, other spellings and a share of the same disk don't get past it. Any other folder that was already set stays set, but torrents are refused there; a refused move says so on the torrent.

## Contract: `TorrentEngine` (owned by `core`)

```rust
#[async_trait]
pub trait TorrentEngine: Send + Sync {
    async fn add(&self, req: AddRequest) -> Result<TorrentId>;     // magnet | file bytes | url; files already there: D-86
    async fn list(&self) -> Vec<TorrentStats>;                      // cheap, called by the tick
    async fn inspect(&self, source: AddSource) -> Result<TorrentPreview>; // name and files, nothing started; a .torrent address is fetched through the proxy, at most 32 MB
    async fn open_file(&self, id: &TorrentId, file: usize) -> Result<OpenFile>; // to read while it downloads; `core::stream` serves it to a player
    async fn details(&self, id: TorrentId) -> Result<TorrentDetails>; // files, peers, trackers
    async fn pause(&self, id: TorrentId) -> Result<()>;
    async fn resume(&self, id: TorrentId) -> Result<()>;
    async fn relocate(&self, id: TorrentId, dest: &Path) -> Result<()>;   // move files, re-add there, check; rolls back on failure; journalled (see Persistence)
    async fn recheck(&self, id: TorrentId) -> Result<()>;   // hash the files on disk again, keep good pieces; stays paused if paused; never leaves the list
    async fn remove(&self, id: TorrentId, delete_files: bool) -> Result<()>;
    async fn set_files(&self, id: TorrentId, selected: Vec<FileIdx>, confirmation: Option<FileDeletion>) -> Result<()>;
    async fn set_limits(&self, l: Limits) -> Result<()>;            // down/up bytes/s, 0 = unlimited
    async fn set_torrent_limits(&self, id: &TorrentId, l: Limits) -> Result<()>; // one torrent, at once and without a restart; the overall limit still applies, the slower wins
    async fn set_live_limits(&self, id: &TorrentId, l: Limits) -> Result<()>;    // running torrent only, no restart; back to set_torrent_limits' cap when it restarts (bandwidth priority)
    async fn set_network(&self, n: NetworkConfig) -> Result<()>;    // port, UPnP, proxy, DHT on/off, IP list file; a change restarts the session
    async fn network_status(&self) -> Result<NetworkStatus>;        // the port it listens on
    fn set_held(&self, held: bool);                                 // VPN guard: no lookups, no resume, adds and restores stay paused
    fn held(&self) -> bool;
    fn held_back(&self) -> Vec<TorrentId>;                          // were running, came back paused by a held start
}
```

**As built (M0):** `crates/drift-core/src/engine/mod.rs` is authoritative; ids are `&TorrentId` (lowercase info-hash hex) and every method returns `Result<_, EngineError>`. `add` is idempotent (re-adding a managed torrent returns its id, even by bare magnet). ETA is derived in the adapter from speed because librqbit's own is private.

**Adding is deferred (D-61).** The front ends call `Manager::add_later` (via `Service::add`), which returns the torrent id at once; the engine's `add` runs in a background task owned by the manager. A waiting torrent is a library entry carrying `pending` (magnet or address, chosen files, paused) plus an in-memory row, and the manager shows it in the list as "Fetching torrent info…" until the engine lists the real one. `resume_pending` picks up saved ones at start-up (desktop and headless). The bytes of a file are not saved, so an add of one that was cut off is forgotten there. The address of a waiting torrent stays in `library.json` (a private file), because it is needed to try again and can hold the key of a search source; the list and errors show only its site. Setting the category, tags, goal, priority or limits of a torrent that isn't in the list is `not_found`. `pause`/`resume`/`remove` try the engine first and fall back to the waiting row; `resume` on a failed row retries. `add` of a magnet ending in `Timeout` (nobody sent the details within `AddRequest::patience`) is not a failure: the task asks again until it is answered, and the row carries a note (D-81). For IPC/HTTP `set_files`, ordinary changes send `selected`. Deletion also requires `delete_unchecked: true` and `confirmation: { expected, confirmed }` on `PUT /torrents/{id}/files` (camelCase arguments for Tauri). The engine compares the current selection against `expected` under the session lock. Only explicitly confirmed, newly unchecked indices may be deleted. A stale or missing confirmation returns `selection_changed` (HTTP 409) before changing the selection. A pause or resume while waiting also updates the saved pending record.

**Deletion.** The engine checks current selections, other torrents and moves under the session write lock. Removal leaves unselected paths alone, including files previously kept on purpose. It detaches the torrent before deleting individual files. If a shared, uncertain or locked file remains, the library still drops the torrent and the API reports `files_left` (HTTP 409) with paths in `detail`. The caller can show which files need attention. A failure before detaching the torrent leaves its library entry intact.

**Moves.** Shared paths stop a move. The journal lists only selected payloads and the internal shared-piece store for transfer. Skipped paths must be free at the destination and may contain unrelated files at the original location, including when a move rolls back.

**Seeding and playback.** Each torrent keeps fractional seed time across scheduling rounds and excludes pauses. The default Play command chooses the largest selected media file. An explicit file choice takes precedence.

**Fast completions.** An internal `received_data` flag records verified peer data during the live session. It stays out of IPC and HTTP. This lets the manager, desktop and server recognize a transfer that starts and finishes between polls without treating a restored seed or a disk check alone as a new download. The desktop also sends new completion events to the armed finish watcher so a fast transfer counts toward the usual quiet period and cancellable countdown. Playlist entries use the selected media files. All metadata paths remain reserved when choosing a playlist name.

Rules: no librqbit types in signatures. Errors are our `EngineError` enum. Anything librqbit can't do (queueing, scheduling, ratio goals) lives in `core`, driven through this trait (pause/resume).

## Contract: `SettingsStore`
`load() -> io::Result<Settings>`, `save(&Settings)`. No file yet gives the defaults; a file that is there but can't be read (locked for over a second, or damaged) is an error whose text is written for the user, because the proxy and the VPN guard are in it: the app shows it in a system message box, the server prints it, and both end before the torrent engine starts. The file is left where it is, so the next start doesn't take it for a first run. JSON in the app config dir, versioned with a `schema` field and forward-only migrations. Per-torrent app metadata (category, tags, priority, goals) is in the same store keyed by info-hash.

## IPC (frontend ↔ backend)

**Commands (invoke):** `add_torrent`, `pause`, `resume`, `pause_torrents` / `resume_torrents` (a list of ids in one call, for "Pause all" and "Resume all": one library save and one scheduling round however many torrents; HTTP `POST /torrents/pause|resume` with `{ ids }`; every torrent is tried and the first failure is returned), `watch_details` (`id`, `part`), `remove`, `set_files`, `set_limits`, `get_details`, `get_settings`, `patch_settings` (`patch`: only the changed top-level fields, each replaced as a whole, null is a value; an unknown one or a wrong value refuses all of it; answers with the settings as stored. `Service` makes one change at a time on top of the one before, so clients don't undo each other; two that change the same field at once still end with the later one. HTTP `PATCH /settings` with the fields as body; `PUT /settings` replaces everything and is only for scripts), `set_native_text` (tray menu and notice words in the chosen language; desktop only), `when_done_status` / `set_when_done` (`nothing` | `quit` | `shutdown`) / `when_done_now` (close Drift or shut the PC down once every download has finished, after a 60 s countdown the user can cancel; desktop only, `src-tauri/src/when_done.rs` over the pure `core::when_done`; events `when_done` and `when_done_failed`), `open_path`, `stream_url`. All return `Result<T, ApiError{code,message}>`; the UI shows `message` through `td()` (see docs/I18N.md), so a message with an entry in the language file appears in that language and any other stays as written.

**Events (push):**
- `snapshot` — whole list of `TorrentView` (`model.rs`: the engine's `TorrentStats` plus category, tags, queue place, note, limits, priority and `goal`, the torrent's own seeding goal or null for the default), 1 Hz while the window is visible. While it is hidden or minimised the round still runs (every 5 s, for the queue, goals and completion notices) but nothing is sent; the page asks for the list itself when it is shown again.
- `details` — for the selected torrent only, 2 Hz while the panel is open. `watch_details` says which of the two long lists the open tab shows (`part`: `files`, `peers` or `summary` for neither) and the other arrives empty (`TorrentDetails::only`); over HTTP it is `GET /torrents/{id}/details?part=…`, and without `part` both lists are sent. The engine contract is unchanged: the trimming happens after `details()`.
- `toast` — completion, errors, "added".

The backend owns a single tick task (`core::ticker`) that polls the engine, runs `queue`/`rules`, and emits. The UI never polls. The list is virtualised; sorting/filtering is client-side over the snapshot.

## Persistence & restart
librqbit session state persists to `<data>/session`. On start: load settings → build engine → rehydrate → queue re-evaluates. Crash must not lose the torrent list.

**A torrent is never lost by a move, a recheck or a limit change (D-82).** Limits and recheck never take the torrent out of the session. A move has to (its folder changes), so `rqbit.rs` writes `<data>/session/moves/<hash>.json` first: the .torrent, paused state, chosen files, limits, both folders, the files, the files that were not made yet, and `moved` (false: the old folder counts; true: every file is whole in the new one). If something has taken the place of a file that was not made yet, the move is undone; should it turn up only after that, the torrent is not added back until it is gone, because it would be written over (an empty file is nobody's, and may be what a failed add left). The folder the torrent leaves is deleted if it was made for it and is empty. The journal is deleted only when the torrent is back in the session and no original of a copy is left; one that is in use (a player) is marked `only_spares` and tried again every minute, also after a restart, and is then deleted only if its bytes still equal the copy's. The journal keeps such originals through another move (`older`) and through removing the torrent without its files; removing it with its files is refused until they can go, and adding any torrent that has a file in the place of one makes it that torrent's file (written down before the add, taken back if the add fails); while a move that isn't over has that file, such an add is refused. The other way round nothing is checked: moving a torrent takes its files along even if another torrent in the list uses them too. A copy (another drive) is called `<name>.drift-part` until it is whole, and originals of copies are deleted only after `moved` is on disk; both the copy and the journal are flushed to the disk before the rename that gives them their name, and the name after it. Undoing deletes a file in the new folder only if its bytes equal the original's, so it never deletes somebody else's file or the only whole one; a file that is in neither folder keeps the journal while the drive or share of either folder is away; with both there the file is really gone, and the torrent comes back without it. A journal is only acted on if its name, its hash and the embedded .torrent agree and it lists nothing but plain relative paths of that torrent, outside `<data>/session`; no torrent can be saved in or moved to that folder either. Adding a torrent that is being moved is refused. Every session start (app start, network change) first puts the files of each journal on the side that counts (`fsmove::settle`: only renames and deletes at that point; putting a file back on another drive is a copy, for later), then makes sure the torrent is in the session at that folder. What is left (a file or the list is locked, or a file has to be compared or copied) is done while Drift runs: `list()` starts it on a blocking thread and does the rest on a later tick, and while files are not done waits ten times as long as a try took before the next; until it works the torrent is not in the list. A journal that makes no sense is logged and left alone. Files are moved on a blocking thread, one torrent at a time; adding, removing, rechecking and network changes go on meanwhile, and all of these wait while a network change replaces the session (D-84). The HTTP server carries every request through even if the browser goes away.

**Known limits of the above.** A disk mounted in a folder (an NTFS mount point, or any disk on Linux) looks like an empty folder when it is away, so a file on it that a move still needs counts as gone, and the torrent comes back and fetches it again; drive letters and shares are recognised. A journal is a plain file: a program that already runs as the same user could forge one that passes the checks and have Drift rename or delete files that carry the names of that torrent's files. It could do so by itself just as well, so journals are not signed.

## Performance budgets
Cold start < 1 s (measured 303 ms) · memory incl. WebView2 <= 130 MB private (measured 119 MB; the original 80 MB target is not reachable with WebView2) · UI stays 60 fps with 1,000 torrents (measured) · UI cost per snapshot < 4 ms at 1,000 torrents (measured 1.2 ms p50). See docs/PERF.md.

## Testing
- `core/*`: unit tests with `engine::fake`.
- `engine/rqbit.rs`: one integration test that adds a tiny local test torrent over loopback (no internet).
- Frontend: Vitest for stores/formatters; one Playwright smoke per milestone against the built app.

## Security / privacy defaults
No telemetry. Drift asks GitHub once a day whether there is a new version (D-41): on by default, switched off in Settings, sent directly and not through the proxy; installing one always waits for a click. The proxy password is in `settings.json` (a private file), and clients see `***` in its place, over IPC and HTTP: sent back for the same user, host and port it means the stored one, for any other it is refused, so nobody with the API token can have it sent elsewhere. The web UI is served with a content security policy, `nosniff` and no referrer. Local HTTP stream URL binds to 127.0.0.1 with a random token. No remote web UI unless the user enables it (post-v1, auth required). Never log magnet contents at info level. Files with secrets are readable only by the account Drift runs as (`core::private_file`, used by every `write_atomic`).

## Known risks (verify early — M0 spikes)
1. **MSE/PE encryption** is not listed in librqbit's README. Some peers refuse plain connections. Spike: measure peer counts on a popular ISO vs a reference client. If poor, options: upstream contribution, or accept it.
2. **uTP** lives in a separate crate (`librqbit-utp`). Check if it is enabled by default and stable.
3. **API churn:** pin an exact `librqbit` version; the adapter is the only blast radius.
4. **Windows file I/O:** long paths, Defender scanning slows hash checks. Spike on a 6 GB ISO.
