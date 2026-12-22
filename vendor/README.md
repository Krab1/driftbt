# vendor/

`librqbit/` is librqbit 9.1.0 exactly as published on crates.io, plus these patches (search for `DRIFT PATCH`):

- `TorrentStateLive::ratelimits()` is made public so Drift can change a running torrent's speed cap without
  restarting it (bandwidth priority, `core::bandwidth`).
- `ManagedTorrent::ratelimits()` / `set_ratelimits()` (`torrent_state/mod.rs`): a torrent's own limits can be changed.
  Upstream fixes them when the torrent is added, so a change meant deleting it and adding it again.
- `Session::recheck()` (`session.rs`, with `prepare_recheck` in `torrent_state/mod.rs`): checks all files again while the
  torrent stays in the session and in `session.json`. Upstream has no recheck, only delete and add. A check
  that ends only counts if it is still the current one.
- `allow_overwrite` becomes true once a torrent is added (`torrent_state/mod.rs`, `session.rs`, `storage/filesystem/fs.rs`):
  starting it again, after an error or for a recheck, is not refused because its own files exist (seen off Windows,
  where Drift uses the filesystem storage as it is).
- A torrent that can't be written to `session.json` (`add_torrent_internal` in `session.rs`): a restored one is kept, as it
  is in the file already; a new one is also taken out of the store, which would otherwise save it twice after a retry.
- A torrent paused while its files are checked stays paused when the check ends (`torrent_state/mod.rs`). Upstream
  starts it the way it was started before the pause, so "Pause all" during the start-up checks let them seed.
- A torrent that is resumed while its files are being checked gets peers when the check ends (`torrent_state/mod.rs`). Upstream
  drops them with the second start, so one that was paused when the check began ran without any until it was paused again.
- `SessionOptions::disable_udp_trackers` (`session.rs`): only http(s) trackers are used. Drift sets it with a proxy, where
  UDP would go around the proxy; upstream's `disable_trackers` drops the http(s) ones too, which do use the proxy.
- `session.json` and a new torrent's `.torrent` file are flushed to the disk (`session_persistence/json.rs`), the list before
  it is renamed over the old one: after a power cut upstream can leave an empty list, which stops the next start.
- `SessionOptions::on_restore` (`session.rs`): Drift is asked about every saved torrent before it is added back, to restore it
  paused while the VPN guard holds everything, or when its folder was chosen by its own name (`led_astray`). Upstream starts what was running before anybody can say otherwise.
- A restored torrent is not written to the store again, only its run state if that changed (`session.rs`,
  `SerializedTorrent::is_paused`): two flushed files per torrent at every start, and a `.torrent` file open to a power cut.
- `sha1()` (`lib.rs`) is public: Drift checks files that are there already before a torrent may use them
  (`core::existing`), without a second SHA-1 library.

Wired in with `[patch.crates-io]` in the root Cargo.toml.

Upgrading librqbit: copy the new release over `librqbit/`, re-apply the patches, bump the pin in
`crates/drift-core/Cargo.toml`. Drop a patch when upstream does the same thing.
