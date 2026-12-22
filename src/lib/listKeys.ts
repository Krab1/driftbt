import type { Torrent } from "./api/types";

/** What the pause/resume toggle (button, Space, Retry) does: a failed torrent is retried, not paused. */
export const toggleResumes = (state: Torrent["state"]) => state === "paused" || state === "error";
