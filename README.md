<h1 align="center">Drift</h1>

<p align="center">
  <b>A fast, light BitTorrent client for Windows.</b><br>
  Rust and Svelte on <a href="https://tauri.app">Tauri</a>, powered by the <a href="https://github.com/ikatson/rqbit">librqbit</a> engine.
</p>

<p align="center">
  <a href="https://github.com/Krab1/driftbt/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Krab1/driftbt?label=download"></a>
  <img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4">
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/github/license/Krab1/driftbt"></a>
</p>

<p align="center">
  <img src="docs/screenshots/main.png" alt="Drift main window: torrent list with progress bars, the filter rail on the left, and the details panel below" width="900">
</p>

Drift is the client you leave running and forget about. It opens in about 0.3 seconds, idles near 0.2 % CPU, and installs from a ~7 MB file. The things people actually use (queue, speed limits, categories, seeding goals, search, play-while-downloading) are one click away. **No ads, no telemetry, no bundled VPN or indexer.**

> **Status:** early (0.1.x), Windows 10/11 x64. Used daily by its author; expect rough edges, and please [open an issue](https://github.com/Krab1/driftbt/issues) when you find one.

**Contents:** [Install](#install) · [Highlights](#highlights) · [Screenshots](#screenshots) · [All features](#all-features) · [What it does not do](#what-it-does-not-do) · [Build from source](#build-from-source) · [Performance](#performance)

## Install

1. Download `Drift_<version>_x64-setup.exe` from the [latest release](https://github.com/Krab1/driftbt/releases/latest) and run it.
2. Paste a magnet link, or drop a `.torrent` file anywhere in the window.

Drift checks for updates once a day (or **Settings → General → Check now**). A banner appears, and nothing is installed until you click **Install and restart**. Updates are signed, and Drift refuses anything that doesn't match its built-in key.

Drift needs the Microsoft WebView2 runtime, which is already part of Windows 11 and current Windows 10.

## Highlights

| | |
|---|---|
| **Light** | ~0.3 s to open, ~0.2 % CPU idle, ~7 MB installer, smooth with thousands of torrents. |
| **Play while downloading** | Start a video in your own player before it has finished downloading. |
| **Bandwidth priority** | Mark torrents High, Normal or Low, and they share your speed limit 4 : 2 : 1. A torrent that can't use its share leaves it to the others. |
| **When downloads finish** | Close Drift or shut down the PC once everything is done, with a minute to cancel. |
| **Search** | Search the sources you turn on (your own Prowlarr or Jackett indexers, the Internet Archive), merged and ranked by seeders. |
| **Honest** | True upload and download numbers only, plain-language errors, nothing installed without asking. |
| **Your language** | English, Russian, German and Spanish. |

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/peers.png" alt="Peers tab: addresses with country flags, client names, connection type and transfer totals"><br><b>Peers</b>, with country flags and per-peer totals</td>
    <td width="50%"><img src="docs/screenshots/files.png" alt="Files tab: a folder tree with checkboxes and progress per file"><br><b>Files</b>: pick what to download, before or after adding</td>
  </tr>
  <tr>
    <td><img src="docs/screenshots/context-menu.png" alt="Right-click menu with queue moves, category, priority, tags, speed limit and seeding goal"><br><b>Right-click</b> a torrent for queue, category, priority, limits and goals</td>
    <td><img src="docs/screenshots/settings.png" alt="Settings dialog, General tab"><br><b>Settings</b>, one tab per topic</td>
  </tr>
  <tr>
    <td><img src="docs/screenshots/speed-limit.png" alt="Download limit menu opened from the status bar"><br><b>Speed limits</b> straight from the status bar</td>
    <td><img src="docs/screenshots/when-done.png" alt="When downloads finish menu: do nothing, close Drift, shut down the PC"><br><b>When downloads finish</b>: close Drift or shut down</td>
  </tr>
  <tr>
    <td colspan="2"><img src="docs/screenshots/light.png" alt="Drift in the light theme"><br><b>Light theme</b>: follows Windows, or pick one</td>
  </tr>
</table>

<sub>Screenshots use Drift's built-in demo data: Linux ISOs, and peer addresses from the range reserved for documentation.</sub>

## All features

**Everyday**
- Add by magnet, `.torrent` file or URL: paste anywhere, drag and drop, or make Drift the handler for `magnet:` links and `.torrent` files.
- Choose which files to download, before or after adding. Skipped files are never downloaded and take almost no disk space.
- A torrent list that stays smooth with thousands of entries: filters, a search box, categories and tags, sortable columns, keyboard navigation, and a command palette (`Ctrl+K`).
- A detail panel with overview, files, peers (with country flags) and trackers, plus a live speed graph.
- Tray icon, close to tray, optional start with Windows, completion notifications, and plain-language error messages.
- Light and dark themes, plus colour-only theme packs.
- The interface in English, Russian, German and Spanish.

**Control**
- Overall download and upload limits, set from the status bar, with a weekly schedule.
- A speed limit for one torrent (right-click → *Speed limit…*). The overall limit still applies when it is lower.
- **Bandwidth priority** (right-click → *Priority*): with an overall limit on, running torrents share it by priority. On real torrents it measured about 77 % / 23 % for High against Low.
- A download queue with a maximum number of active downloads, reordered by drag and drop or from the right-click menu.
- Seeding goals (stop at a ratio or after a time), a minimum seed time, and per-tracker ratio totals.
- **When downloads finish** (power button in the status bar): close Drift or shut down the PC once every download is done. It lasts for this session only, and you get a 60-second countdown to cancel.
- A save folder per category, moving finished downloads to another folder or drive, a watch folder for `.torrent` files, and `.m3u8` playlists for multi-file torrents.

**Network**
- SOCKS5 proxy, fixed or random port, UPnP and DHT switches.
- IP filter: blocklists such as eMule `ipfilter.dat` or PeerGuardian text (zip and gz accepted), refreshed on a schedule. Off until you turn it on.
- VPN guard: pauses everything if your chosen network adapter disappears.

**Find and watch**
- **Play while downloading:** start a video in your player before it finishes.
- **Search** across the sources you turn on (your own Torznab indexers such as Prowlarr or Jackett, and the Internet Archive), merged and ranked by seeders.

**Extend**
- **Plugins** are separate programs that talk to Drift over a small JSON protocol. They can add search sources or act when a torrent finishes (move it, show a notice). Each runs in its own process, so a bad plugin can't take the app down. See [docs/PLUGINS.md](docs/PLUGINS.md).
- **Headless mode** (`drift-server`) runs the same engine without a window, with a web UI and an HTTP API, for a NAS or an always-on PC. See [docs/HEADLESS.md](docs/HEADLESS.md).

## What it does not do

- It does not report fake upload or download numbers to trackers, and never will.
- It ships no torrent index and no scrapers. Search uses sources you add yourself.
- No protocol encryption (MSE) yet, so some peers that require it will not connect.
- The headless server speaks plain HTTP. Keep it on `127.0.0.1` and put it behind a VPN or an HTTPS reverse proxy if you need remote access.
- Windows only for now. The engine and server crates are portable; the desktop app has not been built or tested elsewhere.

Please use Drift only for content you have the right to download and share (Linux distributions, public-domain material, your own files).

## Build from source

You need [Rust](https://rustup.rs) (stable, MSVC toolchain), [Node.js](https://nodejs.org) (a current LTS, 22 or newer), and the Visual Studio C++ build tools.

```powershell
git clone https://github.com/Krab1/driftbt
cd driftbt
npm ci
scripts\bundle-plugins.ps1     # builds the bundled search plugins into src-tauri\bundled-plugins
npm run tauri dev              # development window with hot reload
npm run tauri build            # release installer under target\release\bundle\nsis
```

Checks that must pass before a change is done:

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
npm run check                  # Drift's Svelte config, architecture rules and translations
npm test                       # frontend unit tests (Vitest)
```

If a Windows sandbox blocks hard links in Cargo's incremental cache, run the Rust checks with `$env:CARGO_INCREMENTAL = '0'` in that PowerShell session. Normal Windows builds can keep incremental compilation enabled.

For UI work without the engine, run `npm run dev` and open `http://localhost:1420/?n=1000` for a mock with 1,000 fake torrents.

The headless server is `cargo build --release -p drift-server`; its web UI is the output of `npm run build`.

## How it is put together

```
crates/drift-core     engine trait, queue, rules, settings, plugins host (no UI or HTTP dependencies)
  engine/rqbit.rs     the only file that touches librqbit
crates/drift-server   headless HTTP server + web UI host
crates/drift-search-plugin   the bundled first-party search plugins
src-tauri             desktop shell and composition root
src                   Svelte 5 + TypeScript front end (talks to the backend only through src/lib/api)
```

The rules that keep it that way (one engine seam, one composition root, a front end that does not know about Tauri or librqbit) are in [CLAUDE.md](CLAUDE.md) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Why each choice was made is in [docs/DECISIONS.md](docs/DECISIONS.md).

## Documentation

| | |
|---|---|
| [docs/FEATURES.md](docs/FEATURES.md) | what is in scope, and what is not |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | modules, contracts, IPC |
| [docs/UI_SPEC.md](docs/UI_SPEC.md) | layout, tokens, states and copy |
| [docs/PLUGINS.md](docs/PLUGINS.md), [docs/PLUGIN_PROTOCOL.md](docs/PLUGIN_PROTOCOL.md) | writing plugins and theme packs |
| [docs/HEADLESS.md](docs/HEADLESS.md) | running `drift-server` |
| [docs/PERF.md](docs/PERF.md) | measured start-up time, memory and scrolling |
| [docs/RELEASING.md](docs/RELEASING.md) | how releases are built, signed and published |
| [docs/ROADMAP.md](docs/ROADMAP.md) | the task list |

## Performance

Measured on Windows 11 with a release build (details and method in [docs/PERF.md](docs/PERF.md)):

| | |
|---|---|
| Start to visible window | about 0.3 s |
| Memory, app plus WebView2 | about 120 MB |
| Idle CPU | about 0.2 % of one core |
| Scrolling 1,000 torrents | 60 fps |
| Installer | about 7 MB |

## Contributing

Issues and pull requests are welcome. Keep changes small, add a test for new logic, and update the matching document in `docs/` in the same change. A new dependency needs a one-line reason in `docs/DECISIONS.md`.

## License

[MIT](LICENSE)
