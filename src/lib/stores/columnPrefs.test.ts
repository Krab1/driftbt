import { expect, test } from "vitest";
import { clampWidth, moveBefore, parseOrder, parseWidths } from "./columnPrefs";

const KNOWN = ["size", "speed", "finished"];

test("saved widths read back for known columns", () => {
  expect(parseWidths(JSON.stringify({ size: 120, finished: 200.4 }), KNOWN)).toEqual({ size: 120, finished: 200 });
});

test("anything unknown or damaged falls back to the default for that column", () => {
  // A removed column, a value out of range, the wrong type: only the good entries survive.
  expect(parseWidths(JSON.stringify({ size: 120, seeders: 90, speed: 5000, finished: "wide" }), KNOWN)).toEqual({ size: 120 });
  for (const bad of [null, "", "garbage", "[1,2]", "42", "null", '{"size": -3}', '{"size": null}', '{"__proto__": {"size": 120}}']) {
    expect(parseWidths(bad, KNOWN)).toEqual({});
  }
});

test("dragged widths stay within limits", () => {
  expect(clampWidth(5)).toBe(40);
  expect(clampWidth(999)).toBe(400);
  expect(clampWidth(123.6)).toBe(124);
});

const DEFAULTS = ["progress", "size", "speed", "eta", "added", "finished"];

test("a saved order reads back", () => {
  const saved = ["speed", "size", "progress", "finished", "eta", "added"];
  expect(parseOrder(JSON.stringify(saved), DEFAULTS)).toEqual(saved);
});

test("unknown and repeated names are dropped, and missing columns go back to their default place", () => {
  // "seeders" is gone, "size" is repeated, "eta" and "finished" are missing (as if new in this version): each goes
  // right after the column it follows by default (eta after speed, finished after added).
  expect(parseOrder(JSON.stringify(["speed", "seeders", "size", "size", "progress", "added"]), DEFAULTS)).toEqual(["speed", "eta", "size", "progress", "added", "finished"]);
});

test("an unreadable order gives the default", () => {
  for (const bad of [null, "", "garbage", "{}", '{"0":"speed"}', "42", "[1,2,3]", "[]"]) expect(parseOrder(bad, DEFAULTS)).toEqual(DEFAULTS);
});

test("moving a column", () => {
  expect(moveBefore(DEFAULTS, "speed", "progress")).toEqual(["speed", "progress", "size", "eta", "added", "finished"]);
  expect(moveBefore(DEFAULTS, "progress", null)).toEqual(["size", "speed", "eta", "added", "finished", "progress"]);
  expect(moveBefore(DEFAULTS, "size", "size")).toEqual(DEFAULTS);
  expect(moveBefore(DEFAULTS, "size", "nope")).toEqual(DEFAULTS);
});
