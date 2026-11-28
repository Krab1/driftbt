import { N_ } from "../i18n.svelte";
import { formatBytes, formatDay, formatEta, formatSpeed, percent } from "../../format";
import type { Torrent } from "../api/types";
import type { SortKey } from "./view";
import { clampWidth, moveBefore, parseOrder, parseWidths } from "./columnPrefs";

export interface Column {
  key: Exclude<SortKey, "name" | "queue">;
  label: string;
  /** Default width in px; the user can drag it wider or narrower (`ColumnStore.widths`). */
  width: number;
  /** Text shown in the row. */
  text: (t: Torrent) => string;
}

const ratio = (t: Torrent) => (t.total_bytes ? t.uploaded_bytes / t.total_bytes : 0);

/** Every column the list can show besides the name, in display order. */
export const COLUMNS: Column[] = [
  { key: "progress", label: N_("Done"), width: 56, text: (t) => (t.state === "error" ? "" : `${percent(t.progress_bytes, t.total_bytes)}%`) },
  { key: "size", label: N_("Size"), width: 76, text: (t) => (t.total_bytes ? formatBytes(t.total_bytes) : "—") },
  { key: "speed", label: N_("Speed"), width: 84, text: (t) => formatSpeed(t.state === "seeding" ? t.up_bps : t.down_bps) },
  { key: "eta", label: N_("ETA"), width: 64, text: (t) => (t.state === "downloading" ? formatEta(t.eta_secs) : "—") },
  { key: "added", label: N_("Added"), width: 96, text: (t) => formatDay(t.added_at) },
  { key: "finished", label: N_("Finished"), width: 96, text: (t) => formatDay(t.finished_at) },
  { key: "uploaded", label: N_("Uploaded"), width: 76, text: (t) => formatBytes(t.uploaded_bytes) },
  { key: "ratio", label: N_("Ratio"), width: 56, text: (t) => ratio(t).toFixed(2) },
  { key: "peers", label: N_("Peers"), width: 52, text: (t) => String(t.peers_live) },
  { key: "category", label: N_("Category"), width: 96, text: (t) => t.category ?? "—" },
  { key: "tags", label: N_("Tags"), width: 120, text: (t) => (t.tags.length ? t.tags.join(", ") : "—") },
  { key: "tracker", label: N_("Tracker"), width: 132, text: (t) => t.tracker ?? "—" },
];

const DEFAULT: Column["key"][] = ["progress", "size", "speed", "eta"];
const KEY = "drift.columns";
const WIDTHS = "drift.columnWidths";
const ORDER = "drift.columnOrder";
const DEFAULT_ORDER = COLUMNS.map((c) => c.key);

function loadOrder(): Column["key"][] {
  try {
    const raw = localStorage.getItem(ORDER);
    const order = parseOrder(raw, DEFAULT_ORDER) as Column["key"][];
    // Whatever wasn't understood is gone from storage too, not just ignored.
    if (raw !== null && JSON.stringify(order) !== raw) saveOrder(order);
    return order;
  } catch {
    return DEFAULT_ORDER;
  }
}

function saveOrder(order: Column["key"][]) {
  try {
    if (order.join() === DEFAULT_ORDER.join()) localStorage.removeItem(ORDER);
    else localStorage.setItem(ORDER, JSON.stringify(order));
  } catch {
    /* not remembered */
  }
}

function loadWidths(): Partial<Record<Column["key"], number>> {
  try {
    const raw = localStorage.getItem(WIDTHS);
    const w = parseWidths(raw, COLUMNS.map((c) => c.key));
    // Whatever wasn't understood is gone from storage too, not just ignored.
    if (raw !== null && JSON.stringify(w) !== raw) saveWidths(w);
    return w;
  } catch {
    return {};
  }
}

function saveWidths(w: Partial<Record<Column["key"], number>>) {
  try {
    // In column order, the same order reading them back gives, so an unchanged value is never written again.
    const ordered = Object.fromEntries(COLUMNS.filter((c) => w[c.key] !== undefined).map((c) => [c.key, w[c.key]]));
    if (Object.keys(ordered).length) localStorage.setItem(WIDTHS, JSON.stringify(ordered));
    else localStorage.removeItem(WIDTHS);
  } catch {
    /* not remembered */
  }
}

function load(): Column["key"][] {
  try {
    const v = JSON.parse(localStorage.getItem(KEY) ?? "null");
    if (Array.isArray(v)) return COLUMNS.filter((c) => v.includes(c.key)).map((c) => c.key);
  } catch {
    /* unreadable or blocked storage: use the defaults */
  }
  return DEFAULT;
}

class ColumnStore {
  on = $state<Column["key"][]>(load());
  /** Widths the user set; a column without one uses its default. */
  widths = $state<Partial<Record<Column["key"], number>>>(loadWidths());
  /** Every column in the order the user arranged them (hidden ones keep their place for when they come back). */
  order = $state<Column["key"][]>(loadOrder());
  /** Visible columns in display order. */
  shown = $derived(this.order.filter((k) => this.on.includes(k)).map((k) => COLUMNS.find((c) => c.key === k)!));
  /** Grid template: name, the chosen columns, then the action buttons. */
  template = $derived(["minmax(0, 1fr)", ...this.shown.map((c) => `${this.widthOf(c.key)}px`), "92px"].join(" "));

  widthOf(key: Column["key"]): number {
    return this.widths[key] ?? COLUMNS.find((c) => c.key === key)!.width;
  }

  /** While dragging; `save` once the drag ends. */
  setWidth(key: Column["key"], px: number, save = true) {
    this.widths = { ...this.widths, [key]: clampWidth(px) };
    if (save) saveWidths(this.widths);
  }

  /** Back to the default width (double-click the edge). */
  resetWidth(key: Column["key"]) {
    const { [key]: _, ...rest } = this.widths;
    this.widths = rest;
    saveWidths(rest);
  }

  /** Moves a column to just before `before` (a visible column), or after the last visible one when it is null. */
  move(key: Column["key"], before: Column["key"] | null) {
    const shown = this.shown.map((c) => c.key);
    const target = before ?? this.order[this.order.indexOf(shown[shown.length - 1]) + 1] ?? null;
    this.order = moveBefore(this.order, key, target === key ? null : target) as Column["key"][];
    saveOrder(this.order);
  }

  /** Alt+arrow on a header: one place left or right among the visible columns. */
  nudge(key: Column["key"], step: -1 | 1) {
    const shown = this.shown.map((c) => c.key);
    const i = shown.indexOf(key);
    const j = i + step;
    if (i < 0 || j < 0 || j >= shown.length) return;
    this.move(key, step < 0 ? shown[j] : (shown[j + 1] ?? null));
  }

  set(key: Column["key"], visible: boolean) {
    this.on = visible ? [...this.on, key] : this.on.filter((k) => k !== key);
    try {
      localStorage.setItem(KEY, JSON.stringify(this.on));
    } catch {
      /* not remembered */
    }
  }

  reset() {
    this.on = DEFAULT;
    this.widths = {};
    saveWidths({});
    this.order = DEFAULT_ORDER;
    saveOrder(DEFAULT_ORDER);
    try {
      localStorage.removeItem(KEY);
    } catch {
      /* nothing stored anyway */
    }
  }
}

export const columns = new ColumnStore();


