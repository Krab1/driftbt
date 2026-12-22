import { api, type Torrent } from "../api";
import { retry } from "../retry";
import { formatSort, matches, parseSort, visibleTorrents, type Filter, type SortKey } from "./view";

/** The list's sort order is remembered in the window's own storage, like the visible columns. */
const SORT_MEMORY = "drift.sort";
/** A saved value this version doesn't understand (a renamed column, a damaged entry) is dropped: the default applies. */
function rememberedSort() {
  try {
    const raw = localStorage.getItem(SORT_MEMORY);
    const sort = parseSort(raw);
    if (raw !== null && !sort) localStorage.removeItem(SORT_MEMORY);
    return sort;
  } catch {
    return null;
  }
}
const startSort = rememberedSort() ?? { key: "name" as SortKey, dir: 1 as const };

export type { Filter, SortKey };

class TorrentStore {
  all = $state.raw<Torrent[]>([]);
  filter = $state<Filter>("all");
  query = $state("");
  /** null = all categories */
  category = $state<string | null>(null);
  /** null = all tags */
  tag = $state<string | null>(null);
  sortKey = $state<SortKey>(startSort.key);
  sortDir = $state<1 | -1>(startSort.dir);
  selectedId = $state<string | null>(null);
  /** Total speeds, one sample per snapshot, newest last (about two minutes). */
  history = $state.raw<{ d: number; u: number }[]>([]);
  /** The same samples for the selected torrent, for the detail panel graph. Only that one is kept (the graph starts
   *  again when another torrent is selected): a history per torrent cost about 12 MB for every 1,000 torrents. */
  selectedHistory = $state.raw<{ id: string; samples: { d: number; u: number }[] } | null>(null);

  tagCounts = $derived.by(() => {
    const m = new Map<string, number>();
    for (const t of this.all) for (const g of t.tags) m.set(g, (m.get(g) ?? 0) + 1);
    return new Map([...m].sort((a, b) => a[0].localeCompare(b[0])));
  });
  visible = $derived(visibleTorrents(this.all, this.filter, this.query, this.sortKey, this.sortDir, this.category, this.tag !== null && this.tagCounts.has(this.tag) ? this.tag : null));
  counts = $derived({
    all: this.all.length,
    downloading: this.all.filter(matches.downloading).length,
    seeding: this.all.filter(matches.seeding).length,
    paused: this.all.filter(matches.paused).length,
    error: this.all.filter(matches.error).length,
  });
  categoryCounts = $derived.by(() => {
    const m = new Map<string, number>();
    for (const t of this.all) if (t.category) m.set(t.category, (m.get(t.category) ?? 0) + 1);
    return m;
  });
  totals = $derived({
    down: this.all.reduce((s, t) => s + t.down_bps, 0),
    up: this.all.reduce((s, t) => s + t.up_bps, 0),
  });
  selected = $derived(this.all.find((t) => t.id === this.selectedId) ?? null);

  /** Clicking a column: sorts by it, or reverses the order when it already is the sort. */
  sortBy(key: SortKey) {
    this.setSort(key, this.sortKey === key ? (this.sortDir === 1 ? -1 : 1) : 1);
  }

  /** The one way the sort changes, so it is remembered for the next start. */
  setSort(key: SortKey, dir: 1 | -1) {
    this.sortKey = key;
    this.sortDir = dir;
    try {
      localStorage.setItem(SORT_MEMORY, formatSort({ key, dir }));
    } catch {
      /* storage unavailable: just don't remember */
    }
  }

  /** Follows pushed snapshots and pulls the list once, trying again until one of the two delivers. Returns the
   *  unsubscribe function. */
  async start(onError: (e: unknown) => void): Promise<() => void> {
    let loaded = false;
    let stopped = false;
    const off = await api.onSnapshot((list) => {
      loaded = true;
      this.all = list;
      const d = list.reduce((s, t) => s + t.down_bps, 0);
      const u = list.reduce((s, t) => s + t.up_bps, 0);
      this.history = [...this.history.slice(-119), { d, u }];
      const sel = this.selectedId === null ? undefined : list.find((t) => t.id === this.selectedId);
      const kept = this.selectedHistory;
      this.selectedHistory = sel ? { id: sel.id, samples: [...(kept?.id === sel.id ? kept.samples.slice(-119) : []), { d: sel.down_bps, u: sel.up_bps }] } : null;
    });
    void retry(
      async () => {
        const list = await api.list();
        // A snapshot that came in meanwhile is newer.
        if (!loaded) this.all = list;
        loaded = true;
      },
      onError,
      () => loaded || stopped,
    );
    return () => {
      stopped = true;
      off();
    };
  }

  async refresh() {
    this.all = await api.list();
  }
}

export const torrents = new TorrentStore();
