import { expect, test } from "vitest";
import { toggleResumes } from "./listKeys";

test("toggle resumes paused and failed torrents, pauses the rest", () => {
  expect(toggleResumes("paused")).toBe(true);
  expect(toggleResumes("error")).toBe(true);
  for (const s of ["downloading", "seeding", "queued", "checking"] as const) expect(toggleResumes(s)).toBe(false);
});
