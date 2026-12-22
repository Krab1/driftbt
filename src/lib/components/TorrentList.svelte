<script lang="ts">
  import { N_, t as tr, td } from "../i18n.svelte";
  import { api } from "../api";
  import { torrents, type SortKey } from "../stores/torrents.svelte";
  import { ui, errorText } from "../stores/ui.svelte";
  import { fromControl, toggleResumes } from "../listKeys";
  import TorrentRow from "./TorrentRow.svelte";
  import Icon from "./Icon.svelte";
  import { COLUMNS, columns, type Column } from "../stores/columns.svelte";
  import { MAX_WIDTH, MIN_WIDTH } from "../stores/columnPrefs";

  const ROW = 44;
  const BUFFER = 6;

  let viewport = $state<HTMLDivElement>();
  let scrollTop = $state(0);
  let height = $state(0);

  const items = $derived(torrents.visible);
  const start = $derived(Math.max(0, Math.floor(scrollTop / ROW) - BUFFER));
  const end = $derived(Math.min(items.length, Math.ceil((scrollTop + height) / ROW) + BUFFER));
  const slice = $derived(items.slice(start, end));
  const selIndex = $derived(items.findIndex((t) => t.id === torrents.selectedId));

  const heads = $derived<{ key: SortKey; label: string; col?: Column["key"] }[]>([{ key: "name", label: N_("Name") }, ...columns.shown.map((c) => ({ key: c.key, label: c.label, col: c.key }))]);

  // A new viewport (the list was empty or nothing matched) starts at the top; the old offset would leave it blank.
  $effect(() => {
    if (viewport) scrollTop = viewport.scrollTop;
  });

  // Resizing: drag a column's left edge. Name takes whatever is left, so the edge follows the pointer.
  let resizing = $state(false);
  function startResize(e: PointerEvent, key: Column["key"]) {
    if (e.button !== 0) return;
    e.preventDefault();
    e.stopPropagation();
    const grip = e.currentTarget as HTMLElement;
    grip.setPointerCapture(e.pointerId);
    const x0 = e.clientX;
    const w0 = columns.widthOf(key);
    resizing = true;
    const move = (ev: PointerEvent) => columns.setWidth(key, w0 + (x0 - ev.clientX), false);
    const end = () => {
      grip.removeEventListener("pointermove", move);
      grip.removeEventListener("pointerup", end);
      grip.removeEventListener("pointercancel", end);
      grip.removeEventListener("lostpointercapture", end);
      resizing = false;
      // A click without a drag saves nothing, so the column keeps following its default.
      if (columns.widthOf(key) !== w0) columns.setWidth(key, columns.widthOf(key));
    };
    grip.addEventListener("pointermove", move);
    grip.addEventListener("pointerup", end);
    grip.addEventListener("pointercancel", end);
    // Alt+Tab or anything else that takes the pointer away mid-drag must end it too.
    grip.addEventListener("lostpointercapture", end);
  }
  // Reordering: drag a column header sideways. A plain click still sorts; the drag starts after a few pixels.
  let headEl = $state<HTMLDivElement>();
  let drag = $state<{ key: Column["key"]; dx: number; before: Column["key"] | null; lineX: number } | null>(null);
  let swallowClick = false;
  function startMove(e: PointerEvent, key: Column["key"]) {
    // The narrow layout shows only Name and Speed, so there is nothing to reorder against.
    if (e.button !== 0 || !headEl || matchMedia("(max-width: 760px)").matches) return;
    const x0 = e.clientX;
    let started = false;
    const move = (ev: PointerEvent) => {
      const dx = ev.clientX - x0;
      if (!started) {
        if (Math.abs(dx) < 5) return;
        started = true;
      }
      // The drop goes before the first other column whose middle is right of the pointer.
      const cells = [...headEl!.querySelectorAll<HTMLElement>("[data-col]")].filter((c) => c.dataset.col !== key && c.offsetParent !== null);
      const box = headEl!.getBoundingClientRect();
      const hit = cells.find((c) => {
        const r = c.getBoundingClientRect();
        return ev.clientX < r.left + r.width / 2;
      });
      const last = cells[cells.length - 1]?.getBoundingClientRect();
      const lineX = (hit ? hit.getBoundingClientRect().left - 6 : last ? last.right + 6 : 0) - box.left;
      drag = { key, dx, before: (hit?.dataset.col as Column["key"]) ?? null, lineX };
    };
    const end = (ev: Event) => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", end);
      window.removeEventListener("pointercancel", end);
      window.removeEventListener("blur", end);
      window.removeEventListener("keydown", esc, true);
      if (started && drag && ev.type === "pointerup") columns.move(drag.key, drag.before);
      // After a drag (dropped or cancelled) the click the browser still sends must not sort. It comes right after the
      // pointerup, before any timer, so the flag can't outlive it and swallow a later real click.
      if (started) {
        swallowClick = true;
        setTimeout(() => (swallowClick = false));
      }
      drag = null;
    };
    const esc = (ev: KeyboardEvent) => {
      if (ev.key !== "Escape") return;
      ev.stopPropagation();
      end(ev);
    };
    // On the window, not the button: a quick drag leaves the button before the first move arrives. Losing the window
    // (Alt+Tab) cancels, so a stray pointerup later can't drop the column somewhere.
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", end);
    window.addEventListener("pointercancel", end);
    window.addEventListener("blur", end);
    window.addEventListener("keydown", esc, true);
  }
  function headerClick(key: SortKey) {
    if (swallowClick) {
      swallowClick = false;
      return;
    }
    torrents.sortBy(key);
  }
  function headerKey(e: KeyboardEvent, col: Column["key"] | undefined) {
    if (!col || !e.altKey || (e.key !== "ArrowLeft" && e.key !== "ArrowRight")) return;
    e.preventDefault();
    e.stopPropagation();
    columns.nudge(col, e.key === "ArrowLeft" ? -1 : 1);
    // Keep the focus on the moved header.
    queueMicrotask(() => headEl?.querySelector<HTMLElement>(`[data-col="${col}"] .th`)?.focus());
  }

  function keyResize(e: KeyboardEvent, key: Column["key"]) {
    // Keys pressed on the edge are for the edge: Space or arrows must not reach the list (pause, move the selection).
    if (e.key !== "Tab") e.stopPropagation();
    const step = e.key === "ArrowLeft" ? 8 : e.key === "ArrowRight" ? -8 : 0;
    if (step) {
      e.preventDefault();
      columns.setWidth(key, columns.widthOf(key) + step);
    } else if (e.key === "Enter" || e.key === "Delete") {
      e.preventDefault();
      columns.resetWidth(key);
    }
  }
  let picking = $state(false);

  async function toggle(id: string) {
    const t = torrents.all.find((x) => x.id === id);
    if (!t) return;
    try {
      await (toggleResumes(t.state) ? api.resume(id) : api.pause(id));
      await torrents.refresh();
    } catch (e) {
      ui.fail(e);
    }
  }

  function askRemove(id: string) {
    const t = torrents.all.find((x) => x.id === id);
    if (t) ui.removeTarget = { id, name: t.name };
  }

  function select(i: number) {
    const t = items[Math.max(0, Math.min(items.length - 1, i))];
    if (!t || !viewport) return;
    torrents.selectedId = t.id;
    const i2 = items.indexOf(t);
    const top = i2 * ROW;
    if (top < viewport.scrollTop) viewport.scrollTop = top;
    else if (top + ROW > viewport.scrollTop + height) viewport.scrollTop = top + ROW - height;
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.key === " " || e.key === "Delete") && fromControl(e.target)) return;
    if (e.key === "ArrowDown") (e.preventDefault(), select(selIndex < 0 ? 0 : selIndex + 1));
    else if (e.key === "ArrowUp") (e.preventDefault(), select(selIndex < 0 ? 0 : selIndex - 1));
    else if (e.key === "Home") (e.preventDefault(), select(0));
    else if (e.key === "End") (e.preventDefault(), select(items.length - 1));
    // Only a row the view shows: a selection the filter hides is left alone.
    else if (e.key === " " && selIndex >= 0) (e.preventDefault(), toggle(items[selIndex].id));
    else if (e.key === "Delete" && selIndex >= 0) askRemove(items[selIndex].id);
  }

  function oncontext(e: MouseEvent, id: string) {
    e.preventDefault();
    torrents.selectedId = id;
    ui.menu = { x: e.clientX, y: e.clientY, id };
  }
</script>

<div class="list" class:resizing style="--cols-full: {columns.template}" role="grid" aria-label={tr("Torrents")} aria-rowcount={items.length + 1} aria-activedescendant={torrents.selectedId ? `row-${torrents.selectedId}` : undefined} tabindex="0" {onkeydown}>
  <div class="head" role="row" aria-rowindex="1" bind:this={headEl}>
    {#each heads as h (h.key)}
      <!-- The whole cell can be dragged with the pointer; from the keyboard its button moves it (Alt+arrows). -->
      <!-- svelte-ignore a11y_interactive_supports_focus -->
      <div class="hcell c-{h.key}" class:r={!!h.col} class:moving={!!drag && drag.key === h.col} style={drag && drag.key === h.col ? `transform: translateX(${drag.dx}px)` : undefined} data-col={h.col} role="columnheader" onpointerdown={h.col ? (e) => startMove(e, h.col!) : undefined} aria-sort={torrents.sortKey === h.key ? (torrents.sortDir === 1 ? "ascending" : "descending") : "none"}>
        <button
          class="th"
          title={h.col ? tr("Click to sort. Drag sideways to move the column (or Alt+←/→).") : undefined}
          onclick={() => headerClick(h.key)}
          onkeydown={(e) => headerKey(e, h.col)}
        >
          {td(h.label)}{#if torrents.sortKey === h.key}<span class="arrow" aria-hidden="true">{torrents.sortDir === 1 ? "▲" : "▼"}</span>{/if}
        </button>
        {#if h.col}
          {@const col = h.col}
          <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
          <span
            class="grip"
            role="separator"
            aria-orientation="vertical"
            aria-label={tr("Width of {column}", { column: td(h.label) })}
            aria-valuenow={columns.widthOf(col)}
            aria-valuemin={MIN_WIDTH}
            aria-valuemax={MAX_WIDTH}
            tabindex="0"
            title={tr("Drag to change the width. Double-click to reset it.")}
            onpointerdown={(e) => startResize(e, col)}
            ondblclick={() => columns.resetWidth(col)}
            onkeydown={(e) => keyResize(e, col)}
          ></span>
        {/if}
      </div>
    {/each}
    {#if drag}<div class="drop" style="left: {drag.lineX}px" aria-hidden="true"></div>{/if}
    <div class="pick">
      <button class="btn ghost icon" aria-label={tr("Choose columns")} aria-haspopup="true" aria-expanded={picking} title={tr("Choose columns")} onclick={() => (picking = !picking)}><Icon name="sliders" size={14} /></button>
      {#if picking}
        <!-- svelte-ignore a11y_no_static_element_interactions -->
        <div class="scrim" onclick={() => (picking = false)} onkeydown={(e) => e.key === "Escape" && (picking = false)}></div>
        <div class="menu" role="group" aria-label={tr("Columns")}>
          {#each COLUMNS as c (c.key)}
            <label><input type="checkbox" checked={columns.on.includes(c.key)} onchange={(e) => columns.set(c.key, e.currentTarget.checked)} /> {td(c.label)}</label>
          {/each}
          <button class="btn ghost reset" onclick={() => columns.reset()}>{tr("Reset to default")}</button>
        </div>
      {/if}
    </div>
  </div>

  {#if torrents.all.length === 0}
    <div class="empty">
      <Icon name="upload" size={28} />
      <h2>{tr("Add your first torrent")}</h2>
      <p>{tr("Drop a .torrent file here, or paste a magnet link anywhere in the window.")}</p>
      <button class="btn primary" onclick={() => ui.openAdd()}><Icon name="plus" />{tr("Add torrent")}</button>
    </div>
  {:else if items.length === 0}
    <div class="empty">
      <h2>{tr("No matches")}</h2>
      <p>{tr("Nothing in this view fits the current search or filter.")}</p>
    </div>
  {:else}
    <div class="viewport" bind:this={viewport} bind:clientHeight={height} onscroll={(e) => (scrollTop = e.currentTarget.scrollTop)}>
      <div class="space" style="height: {items.length * ROW}px">
        {#each slice as t, i (t.id)}
          <div class="slot" style="transform: translateY({(start + i) * ROW}px)">
            <TorrentRow
              {t}
              index={start + i}
              selected={t.id === torrents.selectedId}
              onselect={() => (torrents.selectedId = t.id)}
              oncontext={(e) => oncontext(e, t.id)}
              ontoggle={() => toggle(t.id)}
              onremove={() => askRemove(t.id)}
            />
          </div>
        {/each}
      </div>
    </div>
  {/if}
</div>

<style>
  .list {
    --cols: var(--cols-full);
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    outline-offset: -2px;
  }
  .head {
    display: grid;
    grid-template-columns: var(--cols);
    gap: 12px;
    padding: 0 12px;
    height: 30px;
    align-items: center;
    border-bottom: 1px solid var(--border);
    color: var(--text-muted);
    font-size: 11px;
  }
  .hcell {
    position: relative;
    min-width: 0;
  }
  /* Sits in the 12px gap left of the column; a hairline shows on hover, focus and while dragging. */
  .grip {
    position: absolute;
    top: 4px;
    bottom: 4px;
    left: -10px;
    width: 8px;
    cursor: col-resize;
    touch-action: none;
  }
  .grip::after {
    content: "";
    position: absolute;
    top: 0;
    bottom: 0;
    left: 3px;
    width: 2px;
    border-radius: 1px;
    background: transparent;
  }
  .grip:hover::after,
  .grip:focus-visible::after {
    background: var(--border-strong);
  }
  .grip:focus-visible {
    outline: none;
  }
  .grip:focus-visible::after {
    background: var(--accent);
  }
  .moving {
    z-index: 2;
    opacity: 0.6;
    cursor: grabbing;
  }
  .drop {
    position: absolute;
    top: 4px;
    bottom: 4px;
    width: 2px;
    border-radius: 1px;
    background: var(--accent);
    pointer-events: none;
  }
  .resizing,
  .resizing :global(*) {
    cursor: col-resize !important;
    user-select: none;
  }
  /* Compact layout (narrow window, or remote UI on a small screen): keep name, speed and actions. */
  @media (max-width: 760px) {
    .list {
      --cols: minmax(0, 1fr) 84px 92px;
    }
    .list :global(.grip),
    .list :global(.hcell:not(.c-name, .c-speed)),
    .list :global(.cell:not(.c-speed)) {
      display: none;
    }
  }
  .head {
    position: relative;
  }
  .pick {
    display: flex;
    justify-content: flex-end;
  }
  .scrim {
    position: fixed;
    inset: 0;
    z-index: 20;
  }
  .menu {
    position: absolute;
    top: 30px;
    right: 8px;
    z-index: 21;
    display: grid;
    gap: 6px;
    padding: 10px 12px;
    min-width: 150px;
    background: var(--bg-elevated, var(--bg));
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    box-shadow: 0 8px 24px rgb(0 0 0 / 0.3);
    color: var(--text-primary);
    font-size: 12px;
  }
  .menu label {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  .menu input {
    accent-color: var(--accent);
    margin: 0;
  }
  .reset {
    margin-top: 4px;
    justify-self: start;
  }
  .hcell.r {
    text-align: right;
  }
  .th {
    background: none;
    border: 0;
    padding: 0;
    color: inherit;
    font-size: inherit;
  }
  .th:hover {
    color: var(--text-primary);
  }
  .arrow {
    margin-left: 4px;
    font-size: 8px;
  }
  .viewport {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
  }
  .space {
    position: relative;
  }
  .slot {
    position: absolute;
    inset: 0 0 auto 0;
    height: 44px;
  }
  .empty {
    flex: 1;
    display: grid;
    place-content: center;
    justify-items: center;
    gap: 8px;
    color: var(--text-secondary);
    text-align: center;
  }
  .empty h2 {
    margin: 4px 0 0;
    font-size: 15px;
    font-weight: 500;
    color: var(--text-primary);
  }
  .empty p {
    margin: 0 0 8px;
    max-width: 320px;
  }
</style>
