import type { Torrent } from "../api/types";

export type Filter = "all" | "downloading" | "seeding" | "paused" | "error";
export const SORT_KEYS = ["queue", "name", "progress", "size", "speed", "eta", "added", "finished", "uploaded", "ratio", "peers", "category", "tracker", "tags"] as const;
export type SortKey = (typeof SORT_KEYS)[number];

export interface Sort {
  key: SortKey;
  dir: 1 | -1;
}

/** Reads a remembered sort ("finished:-1"); anything unknown or damaged gives null, so the default applies. */
export function parseSort(raw: string | null): Sort | null {
  const parts = (raw ?? "").split(":");
  const [key, dir] = parts;
  if (parts.length !== 2 || !(SORT_KEYS as readonly string[]).includes(key) || (dir !== "1" && dir !== "-1")) return null;
  return { key: key as SortKey, dir: dir === "1" ? 1 : -1 };
}

export const formatSort = (s: Sort): string => `${s.key}:${s.dir}`;

export const matches: Record<Filter, (t: Torrent) => boolean> = {
  all: () => true,
  downloading: (t) => t.state === "downloading" || t.state === "checking" || t.state === "queued",
  seeding: (t) => t.state === "seeding",
  paused: (t) => t.state === "paused",
  error: (t) => t.state === "error",
};

const sortValue: Record<SortKey, (t: Torrent) => string | number> = {
  // Downloads in queue order first, then everything else.
  queue: (t) => t.queue_pos ?? Number.MAX_SAFE_INTEGER,
  name: (t) => t.name.toLowerCase(),
  progress: (t) => (t.total_bytes ? t.progress_bytes / t.total_bytes : 0),
  size: (t) => t.total_bytes,
  speed: (t) => t.down_bps + t.up_bps,
  // No ETA sorts last in ascending order.
  eta: (t) => t.eta_secs ?? Number.MAX_SAFE_INTEGER,
  added: (t) => t.added_at ?? 0,
  // Unfinished torrents come before the latest completion when sorting newest first.
  finished: (t) => t.finished_at ?? Number.MAX_SAFE_INTEGER,
  uploaded: (t) => t.uploaded_bytes,
  ratio: (t) => (t.total_bytes ? t.uploaded_bytes / t.total_bytes : 0),
  peers: (t) => t.peers_live,
  category: (t) => (t.category ?? "").toLowerCase(),
  tracker: (t) => (t.tracker ?? "").toLowerCase(),
  tags: (t) => t.tags.join(" ").toLowerCase(),
};

/** `category`: null shows everything; a name shows only that category. */
export function visibleTorrents(all: Torrent[], filter: Filter, query: string, key: SortKey, dir: 1 | -1, category: string | null = null, tag: string | null = null): Torrent[] {
  const q = query.trim().toLowerCase();
  const rows = all.filter((t) => matches[filter](t) && (category === null || t.category === category) && (tag === null || t.tags.includes(tag)) && (!q || t.name.toLowerCase().includes(q)));
  const val = sortValue[key];
  return rows.sort((a, b) => {
    const x = val(a);
    const y = val(b);
    return (x < y ? -1 : x > y ? 1 : a.id < b.id ? -1 : 1) * dir;
  });
}
