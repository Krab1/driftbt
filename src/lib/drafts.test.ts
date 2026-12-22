import { expect, test } from "vitest";
import { linesLeft, mergeLines } from "./drafts";

test("a second magnet goes below the first, once", () => {
  expect(mergeLines("", "a")).toBe("a");
  expect(mergeLines("a\n", "b")).toBe("a\nb");
  expect(mergeLines("a\nb", "b")).toBe("a\nb");
  expect(mergeLines("a", "")).toBe("a");
});

test("after a submit only what was not added stays, also what arrived meanwhile", () => {
  expect(linesLeft("a\nfailed\nlate", ["a"])).toBe("failed\nlate");
  expect(linesLeft(" a ", ["a"])).toBe("");
});
