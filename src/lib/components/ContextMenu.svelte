<script lang="ts">
  import { N_, t as tr, td } from "../i18n.svelte";
  import { api, type Priority, type QueueMove, type SimulatorState } from "../api";
  import { torrents } from "../stores/torrents.svelte";
  import { ui, errorText } from "../stores/ui.svelte";
  import Icon from "./Icon.svelte";

  const menu = ui.menu!;
  const t = torrents.all.find((x) => x.id === menu.id);
  const canToggle = !!t && t.state !== "checking" && t.state !== "error";
  const inQueue = !!t && t.queue_pos !== null;
  const categories = ui.settings?.categories ?? [];
  const queueMoves: { to: QueueMove; label: string }[] = [
    { to: "top", label: N_("Move to top of queue") },
    { to: "up", label: N_("Move up in queue") },
    { to: "down", label: N_("Move down in queue") },
    { to: "bottom", label: N_("Move to bottom of queue") },
  ];

  const priorities: { value: Priority; label: string }[] = [
    { value: "high", label: N_("High") },
    { value: "normal", label: N_("Normal") },
    { value: "low", label: N_("Low") },
  ];

  // Simulator plugins answer on their own time, so their section appears when they have; the rest of the menu never waits.
  let sims = $state<SimulatorState[]>([]);
  if (t && t.state !== "error") api.simulatorStates().then((s) => { sims = s; ui.applySimulated(s); }).catch(() => {});
  const simOn = (s: SimulatorState) => s.selections.find((x) => x.info_hash === t?.id);

  let el = $state<HTMLDivElement>();
  let pos = $state({ x: menu.x, y: menu.y });

  // Keep the menu inside the window, then focus the first item for keyboard use.
  $effect(() => {
    if (!el) return;
    sims.length; // the menu grows when the simulator section arrives
    const r = el.getBoundingClientRect();
    // A menu taller than the window starts at its top and scrolls (max-height below).
    pos = { x: Math.min(menu.x, innerWidth - r.width - 8), y: Math.max(8, Math.min(menu.y, innerHeight - r.height - 8)) };
    if (!el.contains(document.activeElement)) el.querySelector<HTMLButtonElement>("button")?.focus();
  });

  /** Closing returns focus to the torrent list so keyboard users keep their place. */
  function close() {
    ui.menu = null;
    document.querySelector<HTMLElement>('[role="grid"]')?.focus();
  }

  async function toggle() {
    close();
    if (!t) return;
    try {
      await (t.state === "paused" ? api.resume(t.id) : api.pause(t.id));
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  async function recheck() {
    close();
    if (!t) return;
    try {
      await api.recheck(t.id);
      await torrents.refresh();
      ui.toast(tr("Checking the downloaded files. Anything missing or damaged will be downloaded again."));
    } catch (e) {
      ui.fail(e);
    }
  }

  async function moveFiles() {
    close();
    if (!t) return;
    try {
      const dir = await api.pickFolder(ui.settings?.download_dir ?? null);
      if (!dir) return;
      await api.moveTorrent(t.id, dir);
      await torrents.refresh();
      ui.toast(tr("Moved to {dir}", { dir }));
    } catch (e) {
      ui.fail(e);
    }
  }

  // Settings → General can switch Play and the playlist off.
  const player = $derived(ui.settings?.media_player !== false);

  async function play() {
    close();
    if (!t) return;
    try {
      await api.play(t.id);
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  async function playlist() {
    close();
    if (!t) return;
    try {
      const path = await api.createPlaylist(t.id);
      ui.toast(tr("Playlist saved: {path}", { path }));
    } catch (e) {
      ui.fail(e);
    }
  }

  async function reveal() {
    close();
    if (t) await api.revealTorrent(t.id).catch((e) => ui.fail(e));
  }

  async function copyMagnet() {
    close();
    if (!t) return;
    try {
      await navigator.clipboard.writeText(`magnet:?xt=urn:btih:${t.id}&dn=${encodeURIComponent(t.name)}`);
      ui.toast(tr("Magnet link copied"));
    } catch {
      ui.toast(tr("Couldn't copy to the clipboard."), "error");
    }
  }

  async function move(to: QueueMove) {
    close();
    if (!t) return;
    try {
      await api.moveInQueue(t.id, to);
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  async function setPriority(p: Priority) {
    close();
    if (!t) return;
    try {
      await api.setPriority(t.id, p);
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  async function setCategory(name: string | null) {
    close();
    if (!t) return;
    try {
      await api.setCategory(t.id, name);
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  /** A plugin with a per-torrent form asks for it when the torrent is switched on, so the first start already has the user's choices. */
  function simTarget(s: SimulatorState, enabled: boolean) {
    return { plugin: s.id, pluginName: s.name, id: t!.id, name: t!.name, enabled, fields: s.fields };
  }

  function simSettings(s: SimulatorState) {
    close();
    if (t) ui.simTarget = simTarget(s, true);
  }

  function simStats(s: SimulatorState) {
    close();
    if (t) ui.simStatsTarget = { plugin: s.id, pluginName: s.name, id: t.id, name: t.name };
  }

  async function simulate(s: SimulatorState) {
    close();
    if (!t) return;
    if (!simOn(s)?.enabled && s.fields.length) {
      ui.simTarget = simTarget(s, false);
      return;
    }
    const on = !simOn(s)?.enabled;
    try {
      await api.setSimulation(s.id, t.id, on);
      ui.toast(on ? tr("{name} is simulating this torrent.", { name: s.name }) : tr("{name} stopped simulating this torrent.", { name: s.name }));
      void ui.refreshSimulated();
    } catch (e) {
      ui.fail(e);
    }
  }

  function goal() {
    close();
    if (t) ui.goalTarget = { id: t.id, name: t.name };
  }

  function limit() {
    close();
    if (t) ui.limitTarget = { id: t.id, name: t.name };
  }

  function tags() {
    close();
    if (t) ui.tagTarget = { id: t.id, name: t.name };
  }

  function remove() {
    close();
    if (t) ui.removeTarget = { id: t.id, name: t.name };
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") return close();
    const items = [...(el?.querySelectorAll<HTMLButtonElement>("button") ?? [])];
    const i = items.indexOf(document.activeElement as HTMLButtonElement);
    if (e.key === "ArrowDown") (e.preventDefault(), items[(i + 1) % items.length]?.focus());
    if (e.key === "ArrowUp") (e.preventDefault(), items[(i - 1 + items.length) % items.length]?.focus());
  }
</script>

<svelte:window onclick={close} onblur={close} onresize={close} {onkeydown} />

<div class="menu" role="menu" tabindex="-1" bind:this={el} style="left: {pos.x}px; top: {pos.y}px" oncontextmenu={(e) => e.preventDefault()}>
  {#if t && t.state !== "error" && player}
    <button role="menuitem" onclick={play}><Icon name="play" />{tr("Play")}</button>
  {/if}
  {#if canToggle}
    <button role="menuitem" onclick={toggle}><Icon name={t!.state === "paused" ? "play" : "pause"} />{t!.state === "paused" ? tr("Resume") : tr("Pause")}</button>
  {/if}
  {#if t && t.total_bytes > 0 && t.state !== "checking"}
    <button role="menuitem" onclick={recheck}><Icon name="check" />{tr("Check downloaded files")}</button>
  {/if}
  {#if t && t.total_bytes > 0 && t.state !== "checking"}
    <button role="menuitem" onclick={moveFiles}><Icon name="folder" />{tr("Move files…")}</button>
  {/if}
  <button role="menuitem" onclick={reveal}><Icon name="folder" />{tr("Show in folder")}</button>
  {#if player}<button role="menuitem" onclick={playlist}><Icon name="list" />{tr("Create playlist")}</button>{/if}
  <button role="menuitem" onclick={copyMagnet}><Icon name="file" />{tr("Copy magnet link")}</button>
  {#if inQueue}
    <hr />
    {#each queueMoves as m (m.to)}
      <button role="menuitem" onclick={() => move(m.to)}><Icon name={m.to === "top" || m.to === "up" ? "up" : "down"} />{td(m.label)}</button>
    {/each}
  {/if}
  {#if categories.length}
    <hr />
    <div class="lbl" id="cm-cat">{tr("Category")}</div>
    <div role="group" aria-labelledby="cm-cat">
      <button role="menuitemradio" aria-checked={!t?.category} onclick={() => setCategory(null)}><span class="tick">{!t?.category ? "✓" : ""}</span>{tr("None")}</button>
      {#each categories as c (c.name)}
        <button role="menuitemradio" aria-checked={t?.category === c.name} onclick={() => setCategory(c.name)}><span class="tick">{t?.category === c.name ? "✓" : ""}</span>{c.name}</button>
      {/each}
    </div>
  {/if}
  {#if t}
    <hr />
    <div class="lbl" id="cm-prio" title={tr("A bigger share of the overall speed limit when torrents compete for it. Has no effect while no overall limit is on.")}>{tr("Priority")}</div>
    <div role="group" aria-labelledby="cm-prio">
      {#each priorities as p (p.value)}
        <button role="menuitemradio" aria-checked={t.priority === p.value} onclick={() => setPriority(p.value)}><span class="tick">{t.priority === p.value ? "✓" : ""}</span>{td(p.label)}</button>
      {/each}
    </div>
  {/if}
  {#if sims.length}
    <hr />
    <div class="lbl" id="cm-sim">{tr("Simulator plugins")}</div>
    <div role="group" aria-labelledby="cm-sim">
      {#each sims as s (s.id)}
        {@const sel = simOn(s)}
        {#if s.ok}
          <button role="menuitemcheckbox" aria-checked={!!sel?.enabled} onclick={() => simulate(s)}><span class="tick">{sel?.enabled ? "✓" : ""}</span>{tr("{name}: Simulate this torrent", { name: s.name })}{#if sel?.enabled && sel.label}<span class="cur">{sel.label}</span>{/if}</button>
          {#if sel?.enabled && s.fields.length}<button role="menuitem" onclick={() => simSettings(s)}><Icon name="sliders" />{tr("Simulation settings…")}</button>{/if}
          {#if sel?.enabled && s.has_status}<button role="menuitem" onclick={() => simStats(s)}><Icon name="list" />{tr("Simulation statistics…")}</button>{/if}
        {:else}
          <button role="menuitem" disabled title={tr("It didn't answer. Look at its log in Settings → Plugins.")}>{tr("{name}: not responding", { name: s.name })}</button>
        {/if}
      {/each}
    </div>
  {/if}
  <hr />
  <button role="menuitem" onclick={tags}><Icon name="file" />{tr("Tags…")}</button>
  <button role="menuitem" onclick={limit}><Icon name="sliders" />{tr("Speed limit…")}{#if t && (t.limit_down_kib || t.limit_up_kib)}<span class="cur">{tr("on")}</span>{/if}</button>
  <button role="menuitem" onclick={goal}><Icon name="clock" />{tr("Seeding goal…")}</button>
  <button role="menuitem" onclick={remove}><Icon name="trash" />{tr("Remove…")}</button>
</div>

<style>
  .menu {
    position: fixed;
    z-index: 50;
    min-width: 160px;
    max-height: calc(100vh - 16px);
    overflow-y: auto;
    padding: 4px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    background: var(--surface-2);
    box-shadow: var(--shadow-menu);
  }
  button {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    height: 30px;
    padding: 0 10px;
    border: 0;
    border-radius: var(--radius);
    background: transparent;
    text-align: left;
  }
  hr {
    margin: 4px 0;
    border: 0;
    border-top: 1px solid var(--border);
  }
  .lbl {
    padding: 4px 10px 2px;
    font-size: 11px;
    color: var(--text-muted);
  }
  .cur {
    margin-left: auto;
    color: var(--accent-fg);
    font-size: 11px;
  }
  .tick {
    display: inline-block;
    width: 16px;
    text-align: center;
  }
  button:disabled {
    color: var(--text-muted);
  }
  button:hover:not(:disabled),
  button:focus-visible {
    background: var(--hover);
    outline: none;
  }
</style>
