import { expect, test } from "vitest";
import { settingsSaver } from "./settingsSaver";

function backend() {
  const state = { stored: { theme: "system", upnp: false, list: [] as number[] }, fail: false, sent: [] as object[] };
  const save = settingsSaver(
    async () => ({ ...state.stored }),
    async (patch) => {
      state.sent.push(patch);
      await new Promise((r) => setTimeout(r, 1));
      if (state.fail) throw new Error("refused");
      return (state.stored = { ...state.stored, ...patch });
    },
  );
  return { state, save };
}

test("a change keeps what was stored since this window last read", async () => {
  const { state, save } = backend();
  state.stored.upnp = true; // set by another client
  await save({ theme: "dark" });
  expect(state.stored).toEqual({ theme: "dark", upnp: true, list: [] });
});

test("only the changed fields are sent, so another client's change on the way is kept", async () => {
  const { state, save } = backend();
  const saving = [save({ theme: "dark" }), save((s) => ({ list: [...s.list, 1] }))];
  setTimeout(() => (state.stored.upnp = true), 0); // set by another client meanwhile
  await Promise.all(saving);
  expect(state.sent).toEqual([{ theme: "dark" }, { list: [1] }]);
  expect(state.stored.upnp).toBe(true);
});

test("overlapping saves build on each other", async () => {
  const { state, save } = backend();
  await Promise.all([save({ upnp: true }), save((s) => ({ list: [...s.list, 1] })), save((s) => ({ list: [...s.list, 2] }))]);
  expect(state.stored).toEqual({ theme: "system", upnp: true, list: [1, 2] });
});

test("a refused save does not block the next one", async () => {
  const { state, save } = backend();
  state.fail = true;
  await expect(save({ upnp: true })).rejects.toThrow("refused");
  state.fail = false;
  await save({ theme: "light" });
  expect(state.stored.theme).toBe("light");
});

test("a save that never answers is reported and doesn't hold up the next one", async () => {
  let hang = true;
  const save = settingsSaver<{ n: number }>(
    async () => ({ n: 0 }),
    (patch) => (hang ? new Promise(() => {}) : Promise.resolve({ n: 0, ...patch })),
    5,
  );
  const first = save({ n: 1 });
  const refused = expect(first).rejects.toMatchObject({ code: "timeout" });
  await refused;
  hang = false;
  await expect(save({ n: 2 })).resolves.toEqual({ n: 2 });
});

test("a save of the IP lists is given longer", async () => {
  const save = settingsSaver<{ ip_filter?: number }>(
    async () => ({}),
    (patch) => new Promise((r) => setTimeout(() => r(patch), 20)),
    5,
    200,
  );
  await expect(save({ ip_filter: 1 })).resolves.toEqual({ ip_filter: 1 });
});
