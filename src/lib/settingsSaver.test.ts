import { expect, test } from "vitest";
import { settingsSaver } from "./settingsSaver";

function backend() {
  const state = { stored: { theme: "system", upnp: false, list: [] as number[] }, fail: false };
  const save = settingsSaver(
    async () => ({ ...state.stored }),
    async (s) => {
      await new Promise((r) => setTimeout(r, 1));
      if (state.fail) throw new Error("refused");
      return (state.stored = s);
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
