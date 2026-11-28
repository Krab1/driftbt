# vendor/

`librqbit/` is librqbit 9.0.1 exactly as published on crates.io, plus one patch (search for `DRIFT PATCH`):
`TorrentStateLive::ratelimits()` is made public so Drift can change a running torrent's speed cap without
restarting it (bandwidth priority, `core::bandwidth`). Wired in with `[patch.crates-io]` in the root Cargo.toml.

Upgrading librqbit: copy the new release over `librqbit/`, re-apply the patch, bump the pin in
`crates/drift-core/Cargo.toml`. Drop this folder when upstream exposes the same thing.
