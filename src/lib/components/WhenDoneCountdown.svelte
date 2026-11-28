<script lang="ts">
  import { t } from "../i18n.svelte";
  import type { WhenDone } from "../api";
  import Dialog from "./Dialog.svelte";

  // Cancel is the default: a key pressed by someone who just walked up to the PC must not shut it down.
  let { action, atMs, oncancel, onnow }: { action: WhenDone; atMs: number; oncancel: () => void; onnow: () => void } = $props();

  let nowMs = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (nowMs = Date.now()), 250);
    return () => clearInterval(timer);
  });
  const left = $derived(Math.max(0, Math.ceil((atMs - nowMs) / 1000)));
  const shutdown = $derived(action === "shutdown");
</script>

<Dialog title={t("Downloads finished")} onclose={oncancel} keep>
  <p class="msg" aria-live="polite">
    {shutdown ? t("The PC shuts down in {n} s.", { n: left }) : t("Drift closes in {n} s.", { n: left })}
  </p>
  {#if shutdown}<p class="note">{t("Apps with unsaved work can still stop the shutdown.")}</p>{/if}
  {#snippet footer()}
    <!-- svelte-ignore a11y_autofocus -->
    <button class="btn" autofocus onclick={oncancel}>{t("Cancel")}</button>
    <button class="btn danger" onclick={onnow}>{shutdown ? t("Shut down now") : t("Close now")}</button>
  {/snippet}
</Dialog>

<style>
  .msg {
    margin: 0;
    font-size: 14px;
    font-variant-numeric: tabular-nums;
  }
  .note {
    margin: 8px 0 0;
    color: var(--text-muted);
    font-size: 12px;
  }
  /* Same as the Remove dialog's destructive button. */
  .danger {
    background: var(--danger);
    border-color: var(--danger);
    color: #fff;
  }
  .danger:hover {
    filter: brightness(1.08);
    background: var(--danger);
  }
</style>
