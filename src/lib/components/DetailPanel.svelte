<script lang="ts">
  import { toggle } from "../actions";
  import { N_, t as tr, td, tn } from "../i18n.svelte";
  import { api, type FileConfirmation } from "../api";
  import { fileDrop } from "../filetree";
  import { formatBytes, formatEta, formatSpeed, percent } from "../../format";
  import { torrents } from "../stores/torrents.svelte";
  import { ui, errorText, type DetailTab } from "../stores/ui.svelte";
  import Dialog from "./Dialog.svelte";
  import FileTree from "./FileTree.svelte";
  import Flag from "./Flag.svelte";
  import Icon from "./Icon.svelte";
  import Sparkline from "./Sparkline.svelte";

  const tabs: { key: DetailTab; label: string }[] = [
    { key: "overview", label: N_("Overview") },
    { key: "files", label: N_("Files") },
    { key: "peers", label: N_("Peers") },
    { key: "trackers", label: N_("Trackers") },
  ];

  const sel = $derived(torrents.selected);
  // Details are only trusted when they belong to the torrent that is selected right now.
  const d = $derived(ui.details && sel && ui.details.stats.id === sel.id ? ui.details : null);
  const stats = $derived(d?.stats ?? sel);
  const samples = $derived(sel && torrents.selectedHistory?.id === sel.id ? torrents.selectedHistory.samples : []);

  // The details carry the file list only for the Files tab and the peers only for the Peers tab: a torrent can
  // have tens of thousands of files, and the details arrive twice a second.
  const part = $derived(ui.detailTab === "files" ? "files" : ui.detailTab === "peers" ? "peers" : "summary");
  /** The details on screen were asked for with the tab that is open now, so an empty list in them is really empty. */
  let listsReady = $state(false);

  // Ask the backend to push details for the selected torrent only while the panel is open.
  $effect(() => {
    const id = ui.detailOpen ? torrents.selectedId : null;
    let stale = false;
    listsReady = false;
    api
      .watchDetails(id, part)
      .then((first) => {
        if (stale) return;
        ui.details = first;
        listsReady = true;
      })
      .catch(() => !stale && (ui.details = null));
    return () => {
      stale = true;
    };
  });

  // File selection: show the user's change immediately, drop it once the backend reports the same set.
  let override = $state<Set<number> | null>(null);
  const fromBackend = $derived(new Set((d?.files ?? []).filter((f) => f.selected).map((f) => f.index)));
  const selected = $derived(override ?? fromBackend);
  $effect(() => {
    if (override && override.size === fromBackend.size && [...override].every((i) => fromBackend.has(i))) override = null;
  });
  let dropping = $state.raw<ReturnType<typeof fileDrop>>(null);
  /** The tick the user just clicked was not applied (Cancel): redraw the list so the boxes show what is really chosen. */
  let treeKey = $state(0);
  function cancelDrop() {
    dropping = null;
    treeKey++;
  }

  // Coalesce ordinary clicks, but keep all explicit decisions in order, including Keep followed by Delete.
  let pending: { timer: ReturnType<typeof setTimeout>; send: () => void } | undefined;
  let writes = Promise.resolve();
  function flush() {
    if (!pending) return;
    clearTimeout(pending.timer);
    pending.send();
    pending = undefined;
  }
  $effect(() => {
    void torrents.selectedId;
    flush();
    override = null;
    dropping = null;
  });

  function changeFiles(next: Set<number>) {
    if (!d) return;
    const id = d.stats.id;
    dropping = fileDrop(id, d.files, selected, next);
    if (dropping) return flush();
    override = next;
    clearTimeout(pending?.timer);
    pending = { timer: setTimeout(flush, 200), send: () => save(id, next) };
  }

  function save(id: string, next: Set<number>, confirmation?: FileConfirmation) {
    writes = writes.then(async () => {
      try {
        await api.setFiles(id, [...next], confirmation);
        if (confirmation) ui.toast(tr("Deleted. The torrent is being checked again to repair the pieces next to the deleted files."));
      } catch (e) {
        if (sel?.id === id && override === next) {
          override = null;
          cancelDrop();
        }
        ui.fail(e);
      }
    });
  }

  function decide(deleteUnchecked: boolean) {
    const choice = dropping;
    dropping = null;
    if (!choice || choice.id !== sel?.id) return;
    override = choice.next;
    save(choice.id, choice.next, deleteUnchecked ? choice.confirmation : undefined);
  }

  async function retry() {
    if (sel) await toggle(sel);
  }

  async function play(file: number | null = null) {
    if (!sel) return;
    try {
      await api.play(sel.id, file);
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  async function reveal() {
    if (sel) await api.revealTorrent(sel.id).catch((e) => ui.fail(e));
  }

  // Drag the top edge to resize.
  function startResize(e: PointerEvent) {
    const startY = e.clientY;
    const startH = ui.detailHeight;
    const el = e.currentTarget as HTMLElement;
    el.setPointerCapture(e.pointerId);
    const move = (ev: PointerEvent) => {
      ui.detailHeight = Math.max(140, Math.min(innerHeight * 0.65, startH + (startY - ev.clientY)));
    };
    const up = () => {
      el.removeEventListener("pointermove", move);
      el.removeEventListener("pointerup", up);
      ui.setDetailHeight(Math.round(ui.detailHeight));
    };
    el.addEventListener("pointermove", move);
    el.addEventListener("pointerup", up);
  }

  function onTabKey(e: KeyboardEvent) {
    const i = tabs.findIndex((t) => t.key === ui.detailTab);
    const next = e.key === "ArrowRight" ? i + 1 : e.key === "ArrowLeft" ? i - 1 : null;
    if (next === null) return;
    e.preventDefault();
    ui.setDetailTab(tabs[(next + tabs.length) % tabs.length].key);
  }

  const ratio = $derived(stats && stats.progress_bytes > 0 ? (stats.uploaded_bytes / stats.progress_bytes).toFixed(2) : "0.00");
</script>

<section class="panel" class:closed={!ui.detailOpen} style={ui.detailOpen ? `height: ${ui.detailHeight}px` : undefined} aria-label={tr("Torrent details")}>
  {#if ui.detailOpen}
    <div class="grip" role="separator" aria-orientation="horizontal" aria-label={tr("Resize details")} onpointerdown={startResize}></div>
  {/if}
  <div class="bar">
    <div class="tabs" role="tablist" aria-label={tr("Details")} tabindex="-1" onkeydown={onTabKey}>
      {#each tabs as t (t.key)}
        <button role="tab" id="tab-{t.key}" aria-selected={ui.detailTab === t.key} aria-controls="pane" tabindex={ui.detailTab === t.key ? 0 : -1} class:on={ui.detailTab === t.key} onclick={() => { ui.setDetailTab(t.key); ui.setDetailOpen(true); }}>
          {td(t.label)}{#if t.key === "peers" && d}<span class="n num">{d.stats.peers_live}</span>{/if}
        </button>
      {/each}
    </div>
    <span class="who" title={stats?.name ?? ""}>{stats?.name ?? ""}</span>
    <button class="btn ghost icon" aria-label={ui.detailOpen ? "Hide details" : "Show details"} aria-expanded={ui.detailOpen} onclick={() => ui.setDetailOpen(!ui.detailOpen)}>
      <span class="chev" class:down={ui.detailOpen}>▴</span>
    </button>
  </div>

  {#if ui.detailOpen}
    <!-- Scrollable, so it must be reachable by keyboard. -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="pane" id="pane" role="tabpanel" aria-labelledby="tab-{ui.detailTab}" tabindex="0">
      {#if !stats}
        <p class="hint">{tr("Select a torrent to see its details.")}</p>
      {:else if ui.detailTab === "overview"}
        {#if stats.state === "error"}
          <div class="banner" role="alert">
            <Icon name="alert" /><span>{stats.error ?? tr("Something went wrong with this torrent.")}</span>
            <button class="btn" onclick={retry}>{tr("Retry")}</button>
          </div>
        {/if}
        <dl class="grid">
          <div><dt>{tr("Progress")}</dt><dd class="num">{percent(stats.progress_bytes, stats.total_bytes)}%</dd></div>
          <div><dt>{tr("Size")}</dt><dd class="num">{stats.total_bytes ? formatBytes(stats.total_bytes) : "—"}</dd></div>
          <div><dt>{tr("Downloaded")}</dt><dd class="num">{formatBytes(stats.progress_bytes)}</dd></div>
          <div><dt>{tr("Uploaded")}</dt><dd class="num">{formatBytes(stats.uploaded_bytes)}</dd></div>
          <div><dt>{tr("Ratio")}</dt><dd class="num">{ratio}</dd></div>
          <div><dt>{tr("Download speed")}</dt><dd class="num">{formatSpeed(stats.down_bps)}</dd></div>
          <div><dt>{tr("Upload speed")}</dt><dd class="num">{formatSpeed(stats.up_bps)}</dd></div>
          <div><dt>{tr("Peers")}</dt><dd class="num">{stats.peers_live}</dd></div>
          <div><dt>{tr("Time left")}</dt><dd class="num">{stats.state === "downloading" ? formatEta(stats.eta_secs) : "—"}</dd></div>
        </dl>
        <div class="graph">
          <Sparkline width={600} height={64} down={samples.map((x) => x.d)} up={samples.map((x) => x.u)} label={tr("Speed of this torrent over the last two minutes: download in blue, upload in green")} />
          <span class="legend"><i class="d"></i>{tr("Download")} <i class="u"></i>{tr("Upload · last 2 min")}</span>
        </div>
        <div class="path">
          <span class="lbl">{tr("Saved in")}</span>
          <code title={d?.save_path ?? ""}>{d?.save_path ?? "…"}</code>
          <button class="btn" onclick={reveal}><Icon name="folder" />{tr("Show in folder")}</button>
        </div>
      {:else if ui.detailTab === "files"}
        {#if !d || !listsReady}
          <p class="hint">{tr("Loading…")}</p>
        {:else if d.files.length === 0}
          <p class="hint">{tr("The file list appears once the torrent info has been fetched.")}</p>
        {:else}
          {#key treeKey}<FileTree files={d.files} {selected} onchange={changeFiles} showProgress onplay={ui.settings?.media_player === false ? undefined : (i) => play(i)} />{/key}
        {/if}
      {:else if ui.detailTab === "peers"}
        {#if d && !listsReady}
          <p class="hint">{tr("Loading…")}</p>
        {:else if !d || d.peers.length === 0}
          <p class="hint">{stats.state === "paused" ? tr("Resume the torrent to connect to peers.") : tr("No peers connected yet.")}</p>
        {:else}
          <!-- Fixed column widths: sized from their content, the columns jumped as peers came and went. -->
          <table class="peers">
            <colgroup><col class="c-addr" /><col class="c-client" /><col class="c-via" /><col class="c-bytes" /><col class="c-bytes" /></colgroup>
            <thead><tr><th>{tr("Address")}</th><th>{tr("Client")}</th><th>{tr("Via")}</th><th class="r">{tr("Downloaded")}</th><th class="r">{tr("Uploaded")}</th></tr></thead>
            <tbody>
              {#each d.peers as p (p.addr)}
                <tr><td class="mono"><span class="addr"><Flag code={p.country} /><span class="cut" title={p.addr}>{p.addr}</span></span></td><td title={p.client ?? undefined}>{p.client ?? "—"}</td><td>{p.transport.toUpperCase() || "—"}</td><td class="r num">{formatBytes(p.downloaded_bytes)}</td><td class="r num">{formatBytes(p.uploaded_bytes)}</td></tr>
              {/each}
            </tbody>
          </table>
        {/if}
      {:else}
        {#if !d || d.trackers.length === 0}
          <p class="hint">{tr("This torrent has no trackers; it finds peers through DHT.")}</p>
        {:else}
          <ul class="trackers">{#each d.trackers as t (t)}<li class="mono">{t}</li>{/each}</ul>
        {/if}
      {/if}
    </div>
  {/if}
</section>

{#if dropping}
  {@const have = dropping.files.reduce((a, f) => a + f.progress_bytes, 0)}
  <Dialog title={tn("Stop downloading this file?", "Stop downloading {n} files?", dropping.files.length)} onclose={cancelDrop}>
    <p class="ask">
      {tn("This file already has {size} downloaded. Delete it to free the space, or keep it on disk?", "These files already have {size} downloaded. Delete it to free the space, or keep it on disk?", dropping.files.length, { size: formatBytes(have) })}
    </p>
    <ul class="askfiles">
      {#each dropping.files.slice(0, 5) as f (f.path)}<li title={f.path}>{f.path}</li>{/each}
      {#if dropping.files.length > 5}<li>{tr("and {n} more", { n: dropping.files.length - 5 })}</li>{/if}
    </ul>
    <p class="hint">{tr("Deleting makes the torrent check itself again, which takes a moment. A few pieces next to the deleted files are fetched once more.")}</p>
    {#snippet footer()}
      <button class="btn" onclick={cancelDrop}>{tr("Cancel")}</button>
      <button class="btn" onclick={() => decide(false)}>{tr("Keep files")}</button>
      <button class="btn danger" onclick={() => decide(true)}>{tr("Delete files")}</button>
    {/snippet}
  </Dialog>
{/if}

<style>
  .ask {
    margin: 0 0 8px;
  }
  .askfiles {
    margin: 0 0 8px;
    padding-left: 18px;
    color: var(--text-secondary);
  }
  .askfiles li {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 420px;
  }
  .danger {
    background: var(--danger);
    border-color: var(--danger);
    color: #fff;
  }
  .danger:hover {
    filter: brightness(1.08);
    background: var(--danger);
  }
  .graph {
    margin: 12px 0 4px;
  }
  .graph :global(svg) {
    display: block;
    width: 100%;
    height: 64px;
    border-bottom: 1px solid var(--border);
  }
  .legend {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-top: 4px;
    font-size: 11px;
    color: var(--text-muted);
  }
  .legend i {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    margin-left: 6px;
  }
  .legend i:first-child {
    margin-left: 0;
  }
  .legend .d {
    background: var(--accent);
  }
  .legend .u {
    background: var(--success);
  }
  .panel {
    position: relative;
    display: flex;
    flex-direction: column;
    border-top: 1px solid var(--border);
    background: var(--bg);
    min-height: 0;
  }
  .grip {
    position: absolute;
    inset: -3px 0 auto 0;
    height: 6px;
    cursor: ns-resize;
    z-index: 2;
  }
  .grip:hover {
    background: var(--selected);
  }
  .bar {
    display: flex;
    align-items: center;
    gap: 12px;
    height: 34px;
    padding: 0 8px 0 4px;
    flex: none;
  }
  .tabs {
    display: flex;
  }
  .tabs button {
    height: 34px;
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
  .n {
    margin-left: 6px;
    font-size: 11px;
    color: var(--text-muted);
  }
  .who {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--text-muted);
    font-size: 12px;
  }
  .chev {
    display: inline-block;
    transition: transform var(--dur);
  }
  .chev.down {
    transform: rotate(180deg);
  }
  .pane {
    flex: 1;
    min-height: 0;
    overflow: auto;
    padding: 4px 12px 12px;
    border-top: 1px solid var(--border);
  }
  .hint {
    margin: 12px 0;
    color: var(--text-muted);
  }
  .banner {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 8px 0;
    padding: 8px 12px;
    border-radius: var(--radius);
    background: color-mix(in srgb, var(--danger) 14%, transparent);
    color: var(--text-primary);
  }
  .banner :global(svg) {
    color: var(--danger);
    flex: none;
  }
  .banner span {
    flex: 1;
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(150px, 1fr));
    gap: 10px 16px;
    margin: 8px 0 12px;
  }
  dt {
    font-size: 11px;
    color: var(--text-muted);
  }
  dd {
    margin: 0;
    font-size: 14px;
  }
  .path {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .lbl {
    color: var(--text-muted);
    font-size: 11px;
  }
  code,
  .mono {
    font-family: var(--font-mono);
    font-size: 12px;
  }
  code {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 4px 8px;
    border-radius: var(--radius);
    background: var(--surface-1);
  }
  table {
    width: 100%;
    border-collapse: collapse;
    /* Starts over the pane's 4px top padding, where the header sticks: it stays put when scrolling starts. */
    margin-top: -4px;
  }
  .peers {
    table-layout: fixed;
  }
  .c-addr {
    width: 32%;
  }
  .c-client {
    width: 30%;
  }
  .c-via {
    width: 10%;
  }
  .c-bytes {
    width: 14%;
  }
  th {
    position: sticky;
    /* Over the pane's 4px top padding, or scrolled rows show through above the header. */
    top: -4px;
    background: var(--bg);
    text-align: left;
    font-weight: 400;
    font-size: 11px;
    color: var(--text-muted);
    padding: 6px 8px 6px 0;
  }
  .addr {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .addr :global(img),
  .addr :global(.none) {
    flex: none;
  }
  td {
    padding: 4px 8px 4px 0;
    border-top: 1px solid var(--border);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .cut {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .r {
    text-align: right;
  }
  .trackers {
    margin: 8px 0;
    padding: 0;
    list-style: none;
    display: grid;
    gap: 4px;
  }
  .trackers li {
    padding: 4px 8px;
    border-radius: var(--radius);
    background: var(--surface-1);
    overflow: hidden;
    text-overflow: ellipsis;
  }
</style>
