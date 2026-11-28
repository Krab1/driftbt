<script lang="ts">
  // Windows has no flag emoji, so flags are SVG files (flag-icons, MIT). Only their URLs are bundled (eager), so the
  // image is known at once: an async lookup blanked every flag on each peer-list refresh, which made the tab flicker.
  // The browser still fetches each SVG only when it is shown.
  const files = import.meta.glob<string>("/node_modules/flag-icons/flags/4x3/*.svg", { query: "?url", import: "default", eager: true });
  const names = new Intl.DisplayNames(undefined, { type: "region" });

  let { code }: { code: string | null } = $props();

  const src = $derived(code ? (files[`/node_modules/flag-icons/flags/4x3/${code.toLowerCase()}.svg`] ?? "") : "");
  const name = $derived.by(() => {
    try {
      return code ? (names.of(code.toUpperCase()) ?? code) : "";
    } catch {
      return code ?? "";
    }
  });
</script>

{#if src}
  <img {src} alt={name} title={name} width="16" height="12" />
{:else}
  <span class="none" title={name || "Unknown country"} aria-label={name || "Unknown country"}>{code ?? ""}</span>
{/if}

<style>
  img {
    display: block;
    border-radius: 2px;
    box-shadow: 0 0 0 1px var(--border);
  }
  .none {
    font-size: 10px;
    color: var(--text-muted);
    width: 16px;
    text-align: center;
  }
</style>
