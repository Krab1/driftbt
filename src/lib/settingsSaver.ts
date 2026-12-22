import { N_ } from "./i18n.svelte";

export const SAVE_TIMEOUT_MS = 30_000;
/** The server downloads due IP lists inside that save, up to a minute each. */
export const LIST_TIMEOUT_MS = 5 * 60_000;

/** Gives up waiting after `ms`; the call itself can't be taken back. */
export function within<T>(call: Promise<T>, ms = SAVE_TIMEOUT_MS): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject({ code: "timeout", message: N_("Saving the settings is taking too long. Check that they were applied.") }), ms);
  });
  return Promise.race([call, late]).finally(() => clearTimeout(timer));
}

/** A change to the settings: fields to replace, or a function of the current settings for nested values. */
export type Patch<S> = Partial<S> | ((current: S) => Partial<S>);

/**
 * Saves one change at a time and sends only the changed fields, so a stale copy in this window can't put old values
 * back. A function gets the settings as stored right now.
 * A save that gets no answer is reported and no longer holds up the ones behind it.
 * ponytail: a field is replaced as a whole, so two clients changing the same list at once end with the later one (as
 * does a save that was given up on and lands after all).
 */
export function settingsSaver<S>(read: () => Promise<S>, write: (patch: Partial<S>) => Promise<S>, ms = SAVE_TIMEOUT_MS, listMs = LIST_TIMEOUT_MS) {
  let last: Promise<unknown> = Promise.resolve();
  return (patch: Patch<S>): Promise<S> => {
    const run = last.then(async () => {
      const fields = typeof patch === "function" ? patch(await within(read(), ms)) : patch;
      return within(write(fields), "ip_filter" in fields ? listMs : ms);
    });
    last = run.catch(() => {});
    return run;
  };
}
