import type { Torrent } from "./api/types";

/** What the pause/resume toggle (button, Space, Retry) does: a failed torrent is retried, not paused. */
export const toggleResumes = (state: Torrent["state"]) => state === "paused" || state === "error";

/** True when a key was pressed on a control inside the list: Space and Delete belong to it, not to the selection. */
export const fromControl = (target: EventTarget | null) => !!(target as Element | null)?.closest("button, input, select, textarea, a");
