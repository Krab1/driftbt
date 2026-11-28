<script lang="ts">
  import { formatBytes, formatSpeed } from "../../format";
  import { t, tn } from "../i18n.svelte";
  import { torrents } from "../stores/torrents.svelte";
  import { ui } from "../stores/ui.svelte";
  import Icon from "./Icon.svelte";
  import CustomRateDialog from "./CustomRateDialog.svelte";
  import LimitMenu from "./LimitMenu.svelte";
  import Sparkline from "./Sparkline.svelte";
  import WhenDoneCountdown from "./WhenDoneCountdown.svelte";
  import WhenDoneMenu from "./WhenDoneMenu.svelte";
  import { api, type WhenDone, type WhenDoneStatus } from "../api";

  const queued = $derived(torrents.all.filter((t) => t.state === "queued").length);
  const s = $derived(ui.settings);
  // Which direction's limit popover is open, anchored to its button.
  let open = $state<"down" | "up" | null>(null);
  let anchor = $state<HTMLButtonElement>();
  // The limit in force for a direction in bytes/s (a schedule wins), or 0 for none.
  const cap = (dir: "down" | "up") =>
    ui.limits.scheduled ? ((dir === "down" ? ui.limits.down_bps : ui.limits.up_bps) ?? 0) : s?.limits_enabled ? (dir === "down" ? s.down_limit_kib : s.up_limit_kib) * 1024 : 0;
  let custom = $state<"down" | "up" | null>(null);
  const inForce = (dir: "down" | "up") => (s?.limits_enabled ? (dir === "down" ? s.down_limit_kib : s.up_limit_kib) : 0);
  /** Sets the overall limit for one direction (0 = unlimited); the limit switches itself on or off with what is set. */
  async function setLimit(dir: "down" | "up", kib: number): Promise<boolean> {
    const d = dir === "down" ? kib : inForce("down");
    const u = dir === "up" ? kib : inForce("up");
    return ui.saveSettings({ limits_enabled: d > 0 || u > 0, down_limit_kib: d, up_limit_kib: u });
  }
  function speedTitle(dir: "down" | "up"): string {
    const limit = cap(dir) ? `${formatBytes(cap(dir))}/s` : "";
    if (dir === "down") return limit ? t("Download speed, limited to {limit}. Click to change.", { limit }) : t("Download speed, no limit. Click to set a limit.");
    return limit ? t("Upload speed, limited to {limit}. Click to change.", { limit }) : t("Upload speed, no limit. Click to set a limit.");
  }
  function toggle(dir: "down" | "up", e: MouseEvent) {
    anchor = e.currentTarget as HTMLButtonElement;
    open = open === dir ? null : dir;
  }

  // When downloads finish: close Drift or shut the PC down. null where it isn't available (the remote web UI).
  let whenDone = $state<WhenDoneStatus | null>(null);
  let wdOpen = $state(false);
  let wdButton = $state<HTMLButtonElement>();
  $effect(() => {
    let off: (() => void) | undefined;
    let gone = false;
    api.whenDoneStatus().then((s) => !gone && (whenDone = s)).catch(() => {});
    api.onWhenDone((s) => (whenDone = s)).then((u) => (gone ? u() : (off = u)));
    let offFail: (() => void) | undefined;
    api.onWhenDoneFailed((detail) => ui.fail({ code: "backend", message: t("Windows didn't start the shutdown, so Drift stays open."), detail })).then((u) => (gone ? u() : (offFail = u)));
    return () => {
      gone = true;
      off?.();
      offFail?.();
    };
  });
  async function setWhenDone(a: WhenDone) {
    try {
      whenDone = await api.setWhenDone(a);
    } catch (e) {
      ui.fail(e);
    }
  }
  async function whenDoneNow() {
    try {
      await api.whenDoneNow();
    } catch (e) {
      ui.fail(e);
    }
  }
  const wdLabel = $derived(whenDone?.action === "quit" ? t("Then close") : whenDone?.action === "shutdown" ? t("Then shut down") : "");
</script>

<footer>
  <button class="lim num" class:on={cap("down") > 0} aria-haspopup="menu" aria-expanded={open === "down"} title={speedTitle("down")} onclick={(e) => toggle("down", e)}>
    <Icon name="down" size={13} /> {formatSpeed(torrents.totals.down)}{#if cap("down")}<span class="of">/ {formatBytes(cap("down"))}/s</span>{/if}
  </button>
  <button class="lim num" class:on={cap("up") > 0} aria-haspopup="menu" aria-expanded={open === "up"} title={speedTitle("up")} onclick={(e) => toggle("up", e)}>
    <Icon name="up" size={13} /> {formatSpeed(torrents.totals.up)}{#if cap("up")}<span class="of">/ {formatBytes(cap("up"))}/s</span>{/if}
  </button>
  <Sparkline down={torrents.history.map((h) => h.d)} up={torrents.history.map((h) => h.u)} label={t("Transfer speed over the last two minutes: download in blue, upload in green")} />
  {#if open && anchor}<LimitMenu dir={open} {anchor} onset={setLimit} oncustom={() => (custom = open)} onclose={() => (open = null)} />{/if}
  {#if custom}<CustomRateDialog dir={custom} current={inForce(custom)} onset={(k) => setLimit(custom!, k)} onclose={() => (custom = null)} />{/if}
  <button class="lim" onclick={() => (ui.ratioOpen = true)}>{t("Ratios")}</button>
  {#if whenDone}
    <button
      class="lim"
      class:on={whenDone.action !== "nothing"}
      bind:this={wdButton}
      aria-haspopup="menu"
      aria-expanded={wdOpen}
      aria-label={t("When downloads finish")}
      title={wdLabel ? t("When downloads finish: {what}. Click to change.", { what: whenDone.action === "quit" ? t("Close Drift") : t("Shut down the PC") }) : t("When downloads finish: do nothing. Click to close Drift or shut down the PC.")}
      onclick={() => (wdOpen = !wdOpen)}
    >
      <Icon name="power" size={13} />{#if wdLabel}{wdLabel}{/if}
    </button>
    {#if wdOpen && wdButton}<WhenDoneMenu now={whenDone.action} anchor={wdButton} onset={setWhenDone} onclose={() => (wdOpen = false)} />{/if}
    {#if whenDone.pending}<WhenDoneCountdown action={whenDone.pending.action} atMs={whenDone.pending.at_ms} oncancel={() => setWhenDone("nothing")} onnow={whenDoneNow} />{/if}
  {/if}
  <span class="end num">{tn("{n} torrent", "{n} torrents", torrents.counts.all)} · {t("{n} active", { n: torrents.counts.downloading - queued })}{#if queued}{" · "}{t("{n} queued", { n: queued })}{/if}</span>
</footer>

<style>
  footer {
    display: flex;
    align-items: center;
    gap: 16px;
    height: 26px;
    padding: 0 12px;
    border-top: 1px solid var(--border);
    font-size: 11px;
    color: var(--text-secondary);
  }
  span {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
  .lim {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 20px;
    padding: 0 6px;
    border: 0;
    border-radius: var(--radius);
    background: transparent;
    color: inherit;
    font-size: inherit;
  }
  .lim:hover {
    background: var(--hover);
  }
  .of {
    color: var(--text-muted);
  }
  .lim.on {
    color: var(--accent-fg);
  }
  .end {
    margin-left: auto;
    color: var(--text-muted);
  }
</style>
