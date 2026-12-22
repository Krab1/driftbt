<script lang="ts">
  import { SvelteMap } from "svelte/reactivity";
  import { t as tr, tn } from "../i18n.svelte";
  import { api, type AddInput, type TorrentPreview } from "../api";
  import { linesLeft } from "../drafts";
  import { formatBytes } from "../../format";
  import { torrents } from "../stores/torrents.svelte";
  import { ui, errorText, errorDetail, type DraftFile } from "../stores/ui.svelte";
  import Dialog from "./Dialog.svelte";
  import FileTree from "./FileTree.svelte";
  import Icon from "./Icon.svelte";

  let error = $state("");
  /** Technical text behind `error` or `previewError`, shown by the More details button. */
  let more = $state("");
  let busy = $state(false);
  let picker = $state<HTMLInputElement>();
  let category = $state<string>(torrents.category ?? "");
  const categories = $derived(ui.settings?.categories ?? []);
  const categoryPath = $derived(categories.find((c) => c.name === category)?.save_path);
  const savePath = $derived(categoryPath ?? ui.settings?.download_dir ?? "…");

  const magnetLines = $derived(ui.draftMagnets.split(/\r?\n/).map((l) => l.trim()).filter(Boolean));
  const lineInput = (l: string, only_files?: number[]): AddInput =>
    /^https?:\/\//i.test(l) ? { kind: "url", value: l, only_files } : { kind: "magnet", value: l, only_files };
  const count = $derived(magnetLines.length + ui.draftFiles.length);

  // Preview: only when exactly one source is present; stale answers are dropped.
  let preview = $state<TorrentPreview | null>(null);
  let previewing = $state(false);
  let previewError = $state("");
  /** The files to download of each source (its line or its file) of which some were unticked. Kept when another source
      arrives and the list of files goes away. */
  const picks = new SvelteMap<string | DraftFile, Set<number>>();
  const shown = $derived(count === 1 ? (magnetLines[0] ?? ui.draftFiles[0]) : null);
  const selected = $derived((shown ? picks.get(shown) : null) ?? new Set(preview?.files.map((f) => f.index)));

  function pick(chosen: Set<number>) {
    if (!shown || !preview) return;
    if (chosen.size === preview.files.length) picks.delete(shown);
    else picks.set(shown, chosen);
  }

  const single = $derived<AddInput | null>(
    count !== 1 ? null : magnetLines.length ? lineInput(magnetLines[0]) : { kind: "file", bytes: ui.draftFiles[0].bytes },
  );

  $effect(() => {
    const input = single;
    preview = null;
    previewError = "";
    more = "";
    if (!input) {
      previewing = false;
      return;
    }
    // Don't hit the network for text that obviously isn't a magnet yet.
    if (input.kind === "magnet" && !/^magnet:\?|^[0-9a-f]{40}$/i.test(input.value)) {
      previewing = false;
      return;
    }
    let stale = false;
    previewing = true;
    const t = setTimeout(() => {
      api
        .inspect(input)
        .then((p) => {
          if (stale) return;
          preview = p;
        })
        .catch((e) => !stale && ((previewError = errorText(e)), (more = errorDetail(e) ?? "")))
        .finally(() => !stale && (previewing = false));
    }, 450);
    return () => {
      stale = true;
      clearTimeout(t);
    };
  });

  const chosenBytes = $derived(preview ? preview.files.filter((f) => selected.has(f.index)).reduce((a, f) => a + f.size, 0) : 0);

  async function pickFiles(list: FileList | null) {
    if (!list) return;
    const added = await Promise.all([...list].map(async (f) => ({ name: f.name, bytes: [...new Uint8Array(await f.arrayBuffer())] })));
    ui.draftFiles = [...ui.draftFiles, ...added];
    error = "";
  }

  async function changeFolder() {
    const dir = await api.pickFolder(ui.settings?.download_dir ?? null);
    if (dir) await ui.saveSettings({ download_dir: dir });
  }

  async function submit() {
    if (!count) {
      error = tr("Paste a magnet link or choose a .torrent file.");
      return;
    }
    if ([...magnetLines, ...ui.draftFiles].some((s) => picks.get(s)?.size === 0)) {
      error = tr("Select at least one file to download.");
      return;
    }
    busy = true;
    error = "";
    more = "";
    const only = (s: string | DraftFile) => (picks.has(s) ? [...picks.get(s)!] : undefined);
    let added = 0;
    // What is sent now: anything that arrives while adding stays in the dialog.
    const lines = magnetLines;
    const files = ui.draftFiles;
    const addedLines: string[] = [];
    const addedFiles = new Set<DraftFile>();
    let firstError = "";
    let firstDetail = "";
    for (const m of lines) {
      try {
        await api.add(lineInput(m, only(m)), category || null);
        added++;
        addedLines.push(m);
      } catch (e) {
        if (!firstError) [firstError, firstDetail] = [errorText(e), errorDetail(e) ?? ""];
      }
    }
    for (const f of files) {
      try {
        await api.add({ kind: "file", bytes: f.bytes, only_files: only(f) }, category || null);
        added++;
        addedFiles.add(f);
      } catch (e) {
        if (!firstError) [firstError, firstDetail] = [`${f.name}: ${errorText(e)}`, errorDetail(e) ?? ""];
      }
    }
    busy = false;
    if (added) {
      await torrents.refresh();
      ui.toast(tn("Torrent added", "{n} torrents added", added));
    }
    ui.draftMagnets = linesLeft(ui.draftMagnets, addedLines);
    ui.draftFiles = ui.draftFiles.filter((f) => !addedFiles.has(f));
    error = firstError;
    more = firstDetail;
    if (!firstError && !count) ui.addOpen = false;
  }
</script>

<Dialog title={tr("Add torrent")} keep onclose={() => (ui.addOpen = false)}>
  <label class="field">
    <span>{tr("Magnet links or .torrent addresses, one per line")}</span>
    <textarea rows="3" placeholder={tr("magnet:?xt=urn:btih:…")} bind:value={ui.draftMagnets} oninput={() => (error = "")}></textarea>
  </label>

  <div class="field">
    <span>{tr("Torrent files")}</span>
    <div class="files">
      {#each ui.draftFiles as f, i (f.name + i)}
        <div class="chip"><Icon name="file" size={14} /><span class="fn">{f.name}</span>
          <button class="btn ghost icon" aria-label={tr("Remove {name}", { name: f.name })} onclick={() => (ui.draftFiles = ui.draftFiles.filter((_, j) => j !== i))}><Icon name="x" size={14} /></button>
        </div>
      {/each}
      <button class="btn" onclick={() => picker?.click()}><Icon name="plus" />{tr("Choose files")}</button>
      <input bind:this={picker} type="file" accept=".torrent" multiple hidden onchange={(e) => (pickFiles(e.currentTarget.files), (e.currentTarget.value = ""))} />
    </div>
  </div>

  {#if previewing}
    <p class="note busy" role="status"><span class="spinner" aria-hidden="true"></span>{tr("Fetching torrent info… You don't have to wait: add it now and everything gets downloaded. You can untick files later.")}</p>
  {:else if previewError}
    <p class="note warn" role="status">{previewError} {tr("You can still add it.")}{#if more} <button class="link" onclick={() => (ui.detailView = { title: previewError, text: more })}>{tr("More details")}</button>{/if}</p>
  {:else if preview}
    <div class="field">
      <div class="phead">
        <span class="pname" title={preview.name}>{preview.name}</span>
        <span class="num psize">{tr("{a} of {b}", { a: formatBytes(chosenBytes), b: formatBytes(preview.total_bytes) })}</span>
      </div>
      {#if preview.files.length > 1}
        <div class="treebox"><FileTree files={preview.files} {selected} onchange={pick} /></div>
      {/if}
    </div>
  {/if}

  {#if categories.length}
    <label class="field">
      <span>{tr("Category")}</span>
      <select bind:value={category}>
        <option value="">{tr("None")}</option>
        {#each categories as c (c.name)}<option value={c.name}>{c.name}</option>{/each}
      </select>
    </label>
  {/if}

  <div class="field">
    <span>{tr("Save to")}</span>
    <div class="folder">
      <code title={savePath}>{savePath}</code>
      <!-- It changes the default for every torrent, so it isn't offered when the category decides the folder. -->
      {#if !categoryPath}<button class="btn" onclick={changeFolder}><Icon name="folder" />{tr("Change default folder")}</button>{/if}
    </div>
  </div>

  {#if error}<p class="err" role="alert">{error}{#if more} <button class="link" onclick={() => (ui.detailView = { title: error, text: more })}>{tr("More details")}</button>{/if}</p>{/if}

  {#snippet footer()}
    <button class="btn" onclick={() => (ui.addOpen = false)}>{tr("Cancel")}</button>
    <button class="btn primary" disabled={busy} onclick={submit}>{busy ? tr("Adding…") : tr("Add torrent")}</button>
  {/snippet}
</Dialog>

<style>
  .link {
    border: 0;
    background: none;
    padding: 0;
    color: var(--accent-fg);
    text-decoration: underline;
    cursor: pointer;
  }
  .field {
    display: grid;
    gap: 6px;
  }
  .field > span {
    color: var(--text-secondary);
    font-size: 12px;
  }
  textarea {
    resize: vertical;
    padding: 8px;
    border-radius: var(--radius);
    border: 1px solid var(--border-strong);
    background: var(--bg);
    user-select: text;
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .files {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 28px;
    padding: 0 2px 0 8px;
    border-radius: var(--radius);
    background: var(--surface-1);
    max-width: 100%;
  }
  .fn {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 260px;
  }
  .note {
    margin: 0;
    color: var(--text-secondary);
  }
  .note.busy {
    display: flex;
    gap: 8px;
    align-items: flex-start;
  }
  .spinner {
    flex: none;
    width: 14px;
    height: 14px;
    margin-top: 2px;
    border: 2px solid var(--border-strong);
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  .note.warn {
    color: var(--warning);
  }
  .phead {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    align-items: baseline;
  }
  .pname {
    font-weight: 500;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .psize {
    flex: none;
    color: var(--text-secondary);
  }
  .treebox {
    max-height: 190px;
    overflow: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 4px 0;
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
  select {
    height: 28px;
    padding: 0 8px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--bg);
    width: fit-content;
    min-width: 160px;
  }
  .err {
    margin: 0;
    color: var(--danger-fg);
  }
</style>
