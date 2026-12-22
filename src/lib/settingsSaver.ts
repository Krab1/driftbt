/** A change to the settings: fields to replace, or a function of the current settings for nested values. */
export type Patch<S> = Partial<S> | ((current: S) => Partial<S>);

/**
 * Saves one change at a time, each on top of the settings as stored right now, so a stale copy in this window
 * can't put old values back.
 * ponytail: the backend still replaces the whole object, so another client writing between our read and write
 * loses its change. Closing that needs a patch command in the IPC/HTTP contract.
 */
export function settingsSaver<S>(read: () => Promise<S>, write: (s: S) => Promise<S>) {
  let last: Promise<unknown> = Promise.resolve();
  return (patch: Patch<S>): Promise<S> => {
    const run = last.then(async () => {
      const current = await read();
      return write({ ...current, ...(typeof patch === "function" ? patch(current) : patch) });
    });
    last = run.catch(() => {});
    return run;
  };
}
