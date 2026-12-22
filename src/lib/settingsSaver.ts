/** A change to the settings: fields to replace, or a function of the current settings for nested values. */
export type Patch<S> = Partial<S> | ((current: S) => Partial<S>);

/**
 * Saves one change at a time and sends only the changed fields, so a stale copy in this window can't put old values
 * back. A function gets the settings as stored right now.
 * ponytail: a field is replaced as a whole, so two clients changing the same list at once end with the later one.
 */
export function settingsSaver<S>(read: () => Promise<S>, write: (patch: Partial<S>) => Promise<S>) {
  let last: Promise<unknown> = Promise.resolve();
  return (patch: Patch<S>): Promise<S> => {
    const run = last.then(async () => write(typeof patch === "function" ? patch(await read()) : patch));
    last = run.catch(() => {});
    return run;
  };
}
