<script lang="ts">
  import { api, remote, type Theme } from "../api";
  import { MAX_KIB } from "../rate";
  import { parsePack, warnings } from "../themepack";
  import { LANGUAGES, N_, t as tr, td } from "../i18n.svelte";
  import { auth } from "../stores/auth.svelte";
  import { ui } from "../stores/ui.svelte";
  import Dialog from "./Dialog.svelte";
  import Icon from "./Icon.svelte";
  import NetworkPane from "./NetworkPane.svelte";
  import PluginsPane from "./PluginsPane.svelte";
  import SchedulePane from "./SchedulePane.svelte";

  type Tab = "general" | "speed" | "queue" | "network" | "plugins";
  const tabs: { key: Tab; label: string }[] = [
    { key: "general", label: N_("General") },
    { key: "speed", label: N_("Speed") },
    { key: "queue", label: N_("Queue and seeding") },
    { key: "network", label: N_("Network") },
    { key: "plugins", label: N_("Plugins") },
  ];

  const stored = () => {
    // Asked for a particular tab (the status bar's "Edit the schedule"): go there, but don't make it the new default.
    const wanted = ui.settingsTab as Tab | null;
    ui.settingsTab = null;
    if (wanted && tabs.some((x) => x.key === wanted)) return wanted;
    try {
      // A tab that no longer exists (the old Search tab) falls back to the first one.
      const t = localStorage.getItem("drift.settingsTab") as Tab;
      return tabs.some((x) => x.key === t) ? t : "general";
    } catch {
      return "general" as Tab;
    }
  };
  let tab = $state<Tab>(stored());
  function pick(t: Tab) {
    tab = t;
    try {
      localStorage.setItem("drift.settingsTab", t);
    } catch {
      /* not remembered in private mode */
    }
  }
  function onTabKey(e: KeyboardEvent) {
    const i = tabs.findIndex((t) => t.key === tab);
    const n = e.key === "ArrowRight" ? i + 1 : e.key === "ArrowLeft" ? i - 1 : null;
    if (n === null) return;
    e.preventDefault();
    pick(tabs[(n + tabs.length) % tabs.length].key);
    queueMicrotask(() => document.getElementById(`stab-${tab}`)?.focus());
  }

  let packInput = $state<HTMLInputElement>();
  let packNote = $state("");
  let packBad = $state(false);
  let packWarnings = $state<string[]>([]);
  async function importPack(e: Event & { currentTarget: HTMLInputElement }) {
    const file = e.currentTarget.files?.[0];
    e.currentTarget.value = "";
    packWarnings = [];
    if (!file) return;
    const { pack, error } = parsePack(file.size > 40_000 ? "x".repeat(40_000) : await file.text());
    packBad = !pack;
    if (!pack) {
      packNote = error ?? tr("That file can't be used.");
      return;
    }
    packNote = (await ui.saveSettings({ theme_pack: pack })) ? tr("Using \"{name}\".", { name: pack.name }) : "";
    packWarnings = warnings(pack);
  }

  const themes: { key: Theme; label: string }[] = [
    { key: "system", label: N_("System") },
    { key: "light", label: N_("Light") },
    { key: "dark", label: N_("Dark") },
  ];

  let version = $state("");
  let checking = $state(false);
  let updateNote = $state("");
  void api.version?.().then((v) => (version = v)).catch(() => {});
  async function checkNow() {
    checking = true;
    updateNote = "";
    try {
      const u = await api.checkUpdate!();
      if (u) ui.update = u;
      updateNote = u ? tr("Version {version} is available.", { version: u.version }) : tr("You're up to date.");
    } catch (e) {
      updateNote = td((e as { message?: string }).message ?? tr("Couldn't check for updates."));
    }
    checking = false;
  }
  let newName = $state("");
  let newPath = $state<string | null>(null);
  let catError = $state("");

  async function changeFolder() {
    const dir = await api.pickFolder(ui.settings?.download_dir ?? null);
    if (dir) await ui.saveSettings({ download_dir: dir });
  }

  async function changeMoveDone() {
    const dir = await api.pickFolder(ui.settings?.move_on_complete ?? ui.settings?.download_dir ?? null);
    if (dir) await ui.saveSettings({ move_on_complete: dir });
  }

  async function changeWatch() {
    const dir = await api.pickFolder(ui.settings?.watch_dir ?? ui.settings?.download_dir ?? null);
    if (dir) await ui.saveSettings({ watch_dir: dir });
  }

  async function pickCategoryFolder() {
    newPath = (await api.pickFolder(newPath ?? ui.settings?.download_dir ?? null)) ?? newPath;
  }

  let addingCategory = false;
  async function addCategory() {
    // Enter again before the save returns would append the same category twice.
    if (addingCategory) return;
    const name = newName.trim();
    const s = ui.settings;
    if (!s) return;
    if (!name) return void (catError = tr("Enter a category name."));
    if (s.categories.some((c) => c.name.toLowerCase() === name.toLowerCase())) return void (catError = tr("That category already exists."));
    catError = "";
    const added = { name, save_path: newPath };
    addingCategory = true;
    const ok = await ui.saveSettings((c) => ({ categories: [...c.categories, added] }));
    addingCategory = false;
    if (!ok) return;
    newName = "";
    newPath = null;
  }

  /** Empty or invalid input means 0 / unset. */
  function whole(e: Event, max = 5_256_000): number {
    const n = Math.floor(Number((e.currentTarget as HTMLInputElement).value));
    return Number.isFinite(n) && n > 0 ? Math.min(n, max) : 0;
  }

  function ratio(e: Event): number | null {
    const n = Number((e.currentTarget as HTMLInputElement).value);
    return Number.isFinite(n) && n > 0 ? Math.min(1000, Math.round(n * 100) / 100) : null;
  }
</script>

<Dialog title={tr("Settings")} wide keep onclose={() => (ui.settingsOpen = false)}>
  {#if ui.settings}
    {@const s = ui.settings}
    <div class="tabs" role="tablist" aria-label={tr("Settings sections")} tabindex="-1" onkeydown={onTabKey}>
      {#each tabs as t (t.key)}
        <button role="tab" id="stab-{t.key}" aria-selected={tab === t.key} aria-controls="spane" tabindex={tab === t.key ? 0 : -1} class:on={tab === t.key} onclick={() => pick(t.key)}>{td(t.label)}</button>
      {/each}
    </div>

    <div class="pane" id="spane" role="tabpanel" aria-labelledby="stab-{tab}">
      <!-- A refused change redraws the inputs with what is in force. The other two panes do that themselves. -->
      {#key tab === "network" || tab === "plugins" ? 0 : ui.settingsRev}
      {#if tab === "general"}
        <div class="field">
          <span>{tr("Download folder")}</span>
          <div class="folder">
            <code title={s.download_dir ?? ""}>{s.download_dir ?? "…"}</code>
            <button class="btn" onclick={changeFolder}><Icon name="folder" />{tr("Change")}</button>
          </div>
          <small>{tr("New torrents are saved here. Existing torrents keep their folder.")}</small>
        </div>

        <div class="field">
          <span>{tr("Move finished downloads to")}</span>
          <div class="folder">
            <code title={s.move_on_complete ?? ""}>{s.move_on_complete ?? tr("Off")}</code>
            <button class="btn" onclick={changeMoveDone}><Icon name="folder" />{s.move_on_complete ? tr("Change") : tr("Choose…")}</button>
            {#if s.move_on_complete}<button class="btn" onclick={() => ui.saveSettings({ move_on_complete: null })}>{tr("Turn off")}</button>{/if}
          </div>
          <small>{tr("When a download finishes it is moved here and keeps seeding from the new place. Drift checks the files again after the move, which takes a while for big torrents. Torrents already finished are not moved; right-click one and choose Move files to do that.")}</small>
        </div>

        <div class="field">
          <span>{tr("Watch folder")}</span>
          <div class="folder">
            <code title={s.watch_dir ?? ""}>{s.watch_dir ?? tr("Off")}</code>
            <button class="btn" onclick={changeWatch}><Icon name="folder" />{s.watch_dir ? tr("Change") : tr("Choose…")}</button>
            {#if s.watch_dir}<button class="btn" onclick={() => ui.saveSettings({ watch_dir: null })}>{tr("Turn off")}</button>{/if}
          </div>
          <small>{tr("A .torrent file dropped in this folder is added automatically, then renamed to .torrent.added so it isn't added twice.")}</small>
        </div>

        <div class="field">
          <span>{tr("Window and startup")}</span>
          <label class="check"><input type="checkbox" checked={s.close_to_tray} onchange={(e) => ui.saveSettings({ close_to_tray: e.currentTarget.checked })} /> {tr("Keep running in the tray when the window is closed")}</label>
          <label class="check"><input type="checkbox" checked={s.start_with_windows} onchange={(e) => ui.saveSettings({ start_with_windows: e.currentTarget.checked })} /> {tr("Start Drift when Windows starts")}</label>
          <label class="check sub"><input type="checkbox" checked={s.start_minimized} onchange={(e) => ui.saveSettings({ start_minimized: e.currentTarget.checked })} /> {tr("Start minimized to the tray")}</label>
          <label class="check"><input type="checkbox" checked={s.folder_for_single_files} onchange={(e) => ui.saveSettings({ folder_for_single_files: e.currentTarget.checked })} /> {tr("Save a single-file torrent in a folder of its own")}</label>
          <label class="check"><input type="checkbox" checked={s.media_player} onchange={(e) => ui.saveSettings({ media_player: e.currentTarget.checked })} /> {tr("Show Play (watch while downloading) and playlist options")}</label>
          {#if s.media_player}<label class="check sub"><input type="checkbox" checked={s.playlist_on_complete} onchange={(e) => ui.saveSettings({ playlist_on_complete: e.currentTarget.checked })} /> {tr("Create a playlist when a multi-file download finishes")}</label>{/if}
          {#if api.checkUpdate}
            <label class="check"><input type="checkbox" checked={s.check_updates} onchange={(e) => ui.saveSettings({ check_updates: e.currentTarget.checked })} /> {tr("Check for updates once a day (contacts GitHub)")}</label>
            <div class="row">
              <button class="btn" disabled={checking} onclick={checkNow}>{checking ? tr("Checking…") : tr("Check now")}</button>
              <small role="status">{updateNote || (version ? `Drift ${version}` : "")}</small>
            </div>
          {/if}
          <label class="check"><input type="checkbox" checked={s.notify_on_complete} onchange={(e) => ui.saveSettings({ notify_on_complete: e.currentTarget.checked })} /> {tr("Notify me when a download finishes")}</label>
        </div>

        <div class="field">
          <span id="lang-label">{tr("Language")}</span>
          <select class="txt" aria-labelledby="lang-label" value={LANGUAGES.some((l) => l.code === s.language) || (import.meta.env.DEV && s.language === "xx") ? s.language : "system"} onchange={(e) => ui.saveSettings({ language: e.currentTarget.value })}>
            <option value="system">{tr("System default")}</option>
            {#each LANGUAGES as l (l.code)}<option value={l.code}>{l.name}</option>{/each}
            {#if import.meta.env.DEV}<option value="xx">{tr("Pseudo (long text, dev)")}</option>{/if}
          </select>
        </div>
        <div class="field" role="radiogroup" aria-label={tr("Theme")}>
          <span>{tr("Theme")}</span>
          <div class="seg">
            {#each themes as th (th.key)}
              <button role="radio" aria-checked={s.theme === th.key} class:on={s.theme === th.key} onclick={() => ui.saveSettings({ theme: th.key })}>{td(th.label)}</button>
            {/each}
          </div>
        </div>
        <div class="field">
          <span>{tr("Theme pack")}</span>
          <div class="row">
            {#if s.theme_pack}
              <small>{s.theme_pack.name}</small>
              <button class="btn" onclick={() => ui.saveSettings({ theme_pack: null })}>{tr("Remove")}</button>
            {:else}
              <button class="btn" onclick={() => packInput?.click()}>{tr("Import a theme pack…")}</button>
            {/if}
            <input bind:this={packInput} type="file" accept=".json,application/json" hidden onchange={importPack} />
          </div>
          {#if packNote}<small role="status" class:bad={packBad}>{packNote}</small>{/if}
          {#each packWarnings as w}<small class="warn">{w}</small>{/each}
        </div>
        <small class="credit">{tr("Country flags: flag-icons (MIT). Peer countries: IP Geolocation by DB-IP.com (CC BY 4.0), built into the app and used offline.")}</small>
      {:else if tab === "speed"}
        <div class="field">
          <span>{tr("Speed limits")}</span>
          <label class="check"><input type="checkbox" checked={s.limits_enabled} onchange={(e) => ui.saveSettings({ limits_enabled: e.currentTarget.checked })} /> {tr("Limit transfer speed")}</label>
          <div class="limits">
            <label>{tr("Download")} <input type="number" min="0" step="50" inputmode="numeric" value={s.down_limit_kib || ""} placeholder={tr("No limit")} onchange={(e) => ui.saveSettings({ down_limit_kib: whole(e, MAX_KIB) })} /> {tr("KiB/s")}</label>
            <label>{tr("Upload")} <input type="number" min="0" step="50" inputmode="numeric" value={s.up_limit_kib || ""} placeholder={tr("No limit")} onchange={(e) => ui.saveSettings({ up_limit_kib: whole(e, MAX_KIB) })} /> {tr("KiB/s")}</label>
          </div>
          <small>{tr("Leave a field empty for no limit in that direction. The switch also lives in the status bar.")}</small>
        </div>
        <SchedulePane />
      {:else if tab === "queue"}
        <div class="field">
          <span>{tr("Download queue")}</span>
          <label class="inline">{tr("Download at most")} <input type="number" min="0" step="1" inputmode="numeric" value={s.max_active_downloads || ""} placeholder={tr("All")} onchange={(e) => ui.saveSettings({ max_active_downloads: whole(e, 100) })} /> {tr("torrents at a time")}</label>
          <small>{tr("Others wait in the queue and start when a slot frees up. Leave empty to download everything at once.")}</small>
        </div>

        <div class="field">
          <span>{tr("Seeding goals")}</span>
          <div class="limits">
            <label>{tr("Stop at ratio")} <input type="number" min="0" step="0.1" inputmode="decimal" value={s.default_goal.ratio ?? ""} placeholder={tr("Never")} onchange={(e) => { const v = ratio(e); ui.saveSettings((c) => ({ default_goal: { ...c.default_goal, ratio: v } })); }} /></label>
            <label>{tr("or after")} <input type="number" min="0" step="10" inputmode="numeric" value={s.default_goal.minutes ?? ""} placeholder={tr("Never")} onchange={(e) => { const v = whole(e) || null; ui.saveSettings((c) => ({ default_goal: { ...c.default_goal, minutes: v } })); }} /> {tr("minutes")}</label>
          </div>
          <label class="inline">{tr("Always seed for at least")} <input type="number" min="0" step="10" inputmode="numeric" value={s.min_seed_minutes || ""} placeholder="0" onchange={(e) => ui.saveSettings({ min_seed_minutes: whole(e) })} /> {tr("minutes")}</label>
          <small>{tr("Applies to every torrent without its own goal (right-click a torrent to set one). Nothing stops before the minimum, whatever the ratio.")}</small>
        </div>

        <div class="field">
          <span>{tr("Categories")}</span>
          {#each s.categories as c (c.name)}
            <div class="cat"><Icon name="folder" size={14} /><span class="cn">{c.name}</span><code title={c.save_path ?? tr("Default download folder")}>{c.save_path ?? tr("Default folder")}</code>
              <button class="btn ghost icon" aria-label={tr("Remove category {name}", { name: c.name })} onclick={() => ui.saveSettings((cur) => ({ categories: cur.categories.filter((x) => x.name !== c.name) }))}><Icon name="x" size={14} /></button>
            </div>
          {/each}
          <div class="cat add">
            <input type="text" class="txt" placeholder={tr("New category")} aria-label={tr("New category name")} bind:value={newName} onkeydown={(e) => e.key === "Enter" && addCategory()} />
            <button class="btn" onclick={pickCategoryFolder} title={newPath ?? tr("Use the default download folder")}><Icon name="folder" />{newPath ? tr("Folder set") : tr("Folder…")}</button>
            <button class="btn" onclick={addCategory}><Icon name="plus" />{tr("Add")}</button>
          </div>
          {#if catError}<small class="bad" role="alert">{catError}</small>{/if}
          <small>{tr("A category can send its torrents to their own folder. Assign one in the Add dialog or from a torrent's right-click menu.")}</small>
        </div>
      {:else if tab === "plugins"}
        <PluginsPane />
      {:else}
        <NetworkPane />
      {/if}
      {/key}
    </div>
  {/if}

  {#snippet footer()}
    {#if remote}<button class="btn" onclick={() => ((ui.settingsOpen = false), auth.logout())}>{tr("Sign out")}</button>{/if}
    <button class="btn" onclick={() => (ui.settingsOpen = false)}>{tr("Done")}</button>
  {/snippet}
</Dialog>

<style>
  .tabs {
    display: flex;
    border-bottom: 1px solid var(--border);
    margin-bottom: 14px;
  }
  .tabs button {
    height: 32px;
    padding: 0 12px;
    border: 0;
    border-bottom: 2px solid transparent;
    background: none;
    color: var(--text-secondary);
  }
  .tabs button:hover {
    color: var(--text-primary);
  }
  .tabs button.on {
    color: var(--text-primary);
    border-bottom-color: var(--accent);
  }
  .pane {
    display: grid;
    gap: 18px;
    padding-top: 4px;
  }
  .field {
    display: grid;
    gap: 6px;
  }
  .field > span {
    color: var(--text-secondary);
    font-size: 12px;
  }
  small {
    color: var(--text-muted);
  }
  .bad {
    color: var(--danger-fg);
  }
  .warn {
    color: var(--warning);
  }
  .folder {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  code {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 5px 8px;
    border-radius: var(--radius);
    background: var(--surface-1);
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .check {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  .check.sub {
    padding-left: 24px;
  }
  input[type="checkbox"] {
    accent-color: var(--accent);
    margin: 0;
  }
  .limits {
    display: flex;
    gap: 16px;
    flex-wrap: wrap;
  }
  .limits label,
  .inline {
    display: flex;
    gap: 8px;
    align-items: center;
    flex-wrap: wrap;
  }
  input[type="number"] {
    width: 96px;
    height: 28px;
    padding: 0 8px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--bg);
    text-align: right;
    user-select: text;
  }
  .cat {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  .cn {
    min-width: 90px;
  }
  .cat code {
    flex: 1;
  }
  .txt {
    flex: 1;
    height: 28px;
    padding: 0 8px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--bg);
    user-select: text;
  }
  .seg {
    display: inline-flex;
    width: fit-content;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    overflow: hidden;
  }
  .seg button {
    height: 28px;
    padding: 0 14px;
    border: 0;
    background: transparent;
  }
  .seg button + button {
    border-left: 1px solid var(--border-strong);
  }
  .seg button.on {
    background: var(--selected);
    color: var(--accent-fg);
    font-weight: 500;
  }
</style>
