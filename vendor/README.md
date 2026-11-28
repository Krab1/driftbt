# vendor/

`librqbit/` is librqbit 9.0.1 exactly as published on crates.io, plus two patches (search for `DRIFT PATCH`):

- `TorrentStateLive::ratelimits()` is made public so Drift can change a running torrent's speed cap without
  restarting it (bandwidth priority, `core::bandwidth`).
- A torrent paused while its files are checked stays paused when the check ends (`torrent_state/mod.rs`). Upstream
  starts it the way it was started before the pause, so "Pause all" during the start-up checks let them seed.

Wired in with `[patch.crates-io]` in the root Cargo.toml.

Upgrading librqbit: copy the new release over `librqbit/`, re-apply the patches, bump the pin in
`crates/drift-core/Cargo.toml`. Drop a patch when upstream does the same thing.
