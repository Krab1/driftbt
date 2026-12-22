import { expect, test } from "vitest";
import { goalForm, goalNumber } from "./goal";

test("the form starts from the torrent's own goal", () => {
  expect(goalForm({ ratio: 3, minutes: null })).toEqual({ custom: true, ratio: 3, minutes: null });
  expect(goalForm(null).custom).toBe(false);
  expect(goalForm(undefined).custom).toBe(null);
});

test("fields: empty is unused, minutes are whole", () => {
  expect(goalNumber("")).toBe(null);
  expect(goalNumber(1.5)).toBe(1.5);
  expect(goalNumber(1.5, true)).toBe(2);
  expect(goalNumber(0.2, true)).toBe(null);
});
