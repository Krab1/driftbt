<script lang="ts">
  import { N_, t, td } from "../i18n.svelte";
  import type { WhenDone } from "../api";

  let { now, anchor, onset, onclose }: { now: WhenDone; anchor: HTMLElement; onset: (a: WhenDone) => void; onclose: () => void } = $props();

  const CHOICES: { value: WhenDone; label: string }[] = [
    { value: "nothing", label: N_("Do nothing") },
    { value: "quit", label: N_("Close Drift") },
    { value: "shutdown", label: N_("Shut down the PC") },
  ];

  let el = $state<HTMLDivElement>();
  let pos = $state({ left: 0, bottom: 0 });
  $effect(() => {
    if (!el) return;
    const a = anchor.getBoundingClientRect();
    pos = { left: Math.max(8, Math.min(a.left, innerWidth - el.offsetWidth - 8)), bottom: innerHeight - a.top + 6 };
    el.querySelector<HTMLElement>('[aria-checked="true"]')?.focus();
  });

  function close(refocus = false) {
    onclose();
    if (refocus) anchor.focus();
  }
  function pick(a: WhenDone) {
    onset(a);
    close(true);
  }
  function onwindowclick(e: MouseEvent) {
    const target = e.target as Node;
    if (!el?.contains(target) && !anchor.contains(target)) close();
  }
  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      close(true);
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const items = [...(el?.querySelectorAll<HTMLElement>('[role="menuitemradio"]') ?? [])];
      const i = items.indexOf(document.activeElement as HTMLElement);
      items[(i + (e.key === "ArrowDown" ? 1 : -1) + items.length) % items.length]?.focus();
    }
  }
</script>

<svelte:window onclick={onwindowclick} onresize={() => close()} {onkeydown} />

<div class="pop" bind:this={el} style="left: {pos.left}px; bottom: {pos.bottom}px">
  <p class="head" id="wd-head">{t("When downloads finish")}</p>
  <div class="items" role="menu" aria-labelledby="wd-head">
    {#each CHOICES as c (c.value)}
      <button role="menuitemradio" aria-checked={now === c.value} class:on={now === c.value} onclick={() => pick(c.value)}><span class="tick">{now === c.value ? "✓" : ""}</span>{td(c.label)}</button>
    {/each}
  </div>
  <small>{t("For this session only. Paused torrents are not waited for. You get a minute to cancel.")}</small>
</div>

<style>
  .pop {
    position: fixed;
    z-index: 60;
    width: 240px;
    display: grid;
    gap: 1px;
    padding: 6px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    background: var(--surface-2);
    box-shadow: var(--shadow-menu);
    font-size: 13px;
    color: var(--text-primary);
  }
  .items {
    display: grid;
    gap: 1px;
  }
  .head {
    margin: 0;
    padding: 4px 8px;
    color: var(--text-muted);
    font-size: 11px;
  }
  [role="menuitemradio"] {
    display: flex;
    align-items: center;
    gap: 6px;
    height: 26px;
    padding: 0 8px;
    border: 0;
    border-radius: var(--radius);
    background: transparent;
    color: inherit;
    font-size: inherit;
    text-align: left;
  }
  [role="menuitemradio"]:hover,
  [role="menuitemradio"]:focus-visible {
    background: var(--hover);
  }
  [role="menuitemradio"].on {
    color: var(--accent-fg);
  }
  .tick {
    width: 12px;
    flex: none;
  }
  small {
    margin: 0;
    padding: 6px 8px 2px;
    color: var(--text-muted);
    font-size: 11px;
    line-height: 1.4;
  }
</style>
