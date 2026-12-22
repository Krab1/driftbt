import { expect, test } from "vitest";
import { fromControl, toggleResumes } from "./listKeys";

test("toggle resumes paused and failed torrents, pauses the rest", () => {
  expect(toggleResumes("paused")).toBe(true);
  expect(toggleResumes("error")).toBe(true);
  for (const s of ["downloading", "seeding", "queued", "checking"] as const) expect(toggleResumes(s)).toBe(false);
});

test("keys on a button or checkbox are not for the list; the grid and its rows are", () => {
  const on = (tag: string) => ({ closest: (s: string) => (s.split(", ").includes(tag) ? {} : null) }) as unknown as EventTarget;
  expect(fromControl(on("button"))).toBe(true);
  expect(fromControl(on("input"))).toBe(true);
  expect(fromControl(on("div"))).toBe(false);
});
