# Releasing Drift

Releases live on GitHub Releases of `Krab1/driftbt`. Installed copies check
`https://github.com/Krab1/driftbt/releases/latest/download/latest.json` once a day (and from Settings → General → Check now),
show a banner, and install only after the user clicks **Install and restart**.

## Cut a release

```powershell
scripts\release.ps1 -Version 0.1.0 -Notes "What changed"            # build + sign, files in target\release-out\0.1.0
scripts\release.ps1 -Version 0.1.0 -Notes "What changed" -Publish   # same, then `gh release create v0.1.0`
```

The script sets the version in `Cargo.toml` and `src-tauri/tauri.conf.json`, builds the NSIS installer, signs it, writes
`latest.json`, and uploads the installer, its `.sig` and `latest.json`. Commit the version bump afterwards.
`npm run tauri build` needs `cargo` on `PATH`.

## The signing key

`%USERPROFILE%\.tauri\drift.key` (no password) signs every update; the public half is `plugins.updater.pubkey` in
`tauri.conf.json`. **Back it up and never commit it.** If it is lost, installed copies can never update again and users must
reinstall by hand. Changing the key has the same effect.

**Known risk, accepted for now.** The key has no password, lies on the machine used for daily work, and signs both the updates and
the plugin list (`registry/index.json`). A program that runs once as that user can copy it; together with the GitHub login on the
same machine it could then send a signed update to every installed copy. There is no way to take the key back: the app knows
one public key, so a new one reaches only people who reinstall. What would help, in this order: an offline copy, a password that
`release.ps1` asks for (the key itself stays the same, so installed copies don't notice), and a second key for the plugin list.

## The version is signed too

Every signature names the version it was made for (`--app-version` in `release.ps1`, which stops if it is missing), and
`requireSignedVersion` in `tauri.conf.json` makes the app refuse an update without it or with another one. Otherwise somebody
who can edit the GitHub release, but has no key, could announce an old installer with its real signature as a new version, and
bring back mistakes that are fixed. Copies up to 0.1.60 don't have the setting: until they are updated they still accept such an
old installer from the releases since 0.1.13, whose signatures name no version. Never sign an installer by hand without
`--app-version`: later copies would not update to it.

Tested on 2026-12-21 with `release.ps1 -Version 0.1.61 -BaseUrl http://127.0.0.1:8899` and nothing published: a debug build of 0.1.60
and one with the setting were offered the result by a local server, and both downloaded and verified it. The 0.1.60 installer
announced as 0.9.0 was accepted by the first and refused by the second. The installer itself was not started in this test.

## Testing an update without publishing

1. `scripts\release.ps1 -Version 0.0.2 -BaseUrl http://127.0.0.1:8899` (builds and writes a manifest pointing at a local server),
   then put the version back to the current one.
2. Serve `target\release-out\0.0.2` on that port.
3. Run a **debug** build with `DRIFT_UPDATE_URL=http://127.0.0.1:8899/latest.json` (the override is compiled out of release
   builds) and click Check now → Install and restart.

This starts the real installer, which replaces the Drift installed on this computer. Because the signature carries the version, the test manifest must keep the real version; run a debug build whose `tauri.conf.json` version is temporarily one lower (and put it back). This was done on 2026-10-14 for 0.1.2: the signature verified, the installer ran, the app came back as 0.0.2.

## Unsigned installer

The installer isn't code-signed, so Windows SmartScreen warns on first run. The update signature is a different thing: it
protects the update channel, not SmartScreen.
