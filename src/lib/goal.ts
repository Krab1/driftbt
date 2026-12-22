import type { Goal } from "./api/types";

/** What the Seeding goal dialog starts from. `custom: null` = the torrent's goal isn't known, so nothing is ticked. */
export function goalForm(goal: Goal | null | undefined) {
  return { custom: goal === undefined ? null : goal !== null, ratio: goal?.ratio ?? null, minutes: goal?.minutes ?? null };
}

/** A typed goal field: empty or nonsense = not used. Minutes are whole (the backend refuses a fraction). */
export function goalNumber(v: string | number | null, whole = false): number | null {
  const n = whole ? Math.round(Number(v)) : Number(v);
  return Number.isFinite(n) && n > 0 ? n : null;
}
