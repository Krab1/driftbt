// What the buttons, menus and keys do to a torrent, in one place.
import { api, type Torrent } from "./api";
import { toggleResumes } from "./listKeys";
import { torrents } from "./stores/torrents.svelte";
import { ui } from "./stores/ui.svelte";

/** Runs a call, then reads the list again; a failure is shown. */
export async function act(run: () => Promise<unknown>) {
  try {
    await run();
    await torrents.refresh();
  } catch (e) {
    ui.fail(e);
  }
}

export const toggle = (t: Pick<Torrent, "id" | "state">) => act(() => (toggleResumes(t.state) ? api.resume(t.id) : api.pause(t.id)));
