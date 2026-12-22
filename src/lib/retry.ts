/** Runs `load` until it succeeds, waiting longer each time (1 s up to 15 s). `onError` hears of the first failure only.
 *  `done` ends it early: the data arrived another way, or nobody wants it any more. */
export async function retry(load: () => Promise<unknown>, onError: (e: unknown) => void, done: () => boolean = () => false) {
  for (let wait = 1000, first = true; !done(); wait = Math.min(wait * 2, 15_000), first = false) {
    try {
      await load();
      return;
    } catch (e) {
      if (first) onError(e);
      await new Promise((r) => setTimeout(r, wait));
    }
  }
}
