/** What the user changed about the list columns (widths, order), and the rules for reading it back. Kept apart from
 *  the store so the rules are testable on their own. Column widths are in CSS px. */
export const MIN_WIDTH = 40;
export const MAX_WIDTH = 400;

export const clampWidth = (px: number): number => Math.round(Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, px)));

/** Reads saved widths ({"size": 120, ...}). Only known columns with a sensible number are kept; anything else (a
 *  removed column, a damaged entry, a different format) is dropped, so that column falls back to its default. */
export function parseWidths(raw: string | null, known: readonly string[]): Record<string, number> {
  let v: unknown;
  try {
    v = JSON.parse(raw ?? "null");
  } catch {
    return {};
  }
  if (!v || typeof v !== "object" || Array.isArray(v)) return {};
  const out: Record<string, number> = {};
  for (const k of known) {
    const px = (v as Record<string, unknown>)[k];
    if (typeof px === "number" && Number.isFinite(px) && px >= MIN_WIDTH && px <= MAX_WIDTH) out[k] = Math.round(px);
  }
  return out;
}

/** Reads a saved column order (["speed", "size", ...]). Unknown names and repeats are dropped; columns missing from
 *  it (new in this version) go back to their default place. Anything unreadable gives the default order. */
export function parseOrder(raw: string | null, defaults: readonly string[]): string[] {
  let v: unknown;
  try {
    v = JSON.parse(raw ?? "null");
  } catch {
    return [...defaults];
  }
  if (!Array.isArray(v)) return [...defaults];
  const order = [...new Set(v.filter((k): k is string => typeof k === "string" && defaults.includes(k)))];
  defaults.forEach((k, i) => {
    if (order.includes(k)) return;
    // After the column that comes before it by default, or first.
    const before = defaults.slice(0, i).reverse().find((p) => order.includes(p));
    order.splice(before === undefined ? 0 : order.indexOf(before) + 1, 0, k);
  });
  return order;
}

/** Moves \`key\` to just before \`target\` (or to the end when \`target\` is null), in the full order. */
export function moveBefore(order: readonly string[], key: string, target: string | null): string[] {
  if (key === target) return [...order];
  const rest = order.filter((k) => k !== key);
  const at = target === null ? rest.length : rest.indexOf(target);
  return at < 0 ? [...order] : [...rest.slice(0, at), key, ...rest.slice(at)];
}
