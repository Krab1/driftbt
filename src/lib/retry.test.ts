import { expect, test, vi } from "vitest";
import { retry } from "./retry";

test("keeps trying, reports once, stops on success or when done", async () => {
  vi.useFakeTimers();
  const load = vi.fn().mockRejectedValueOnce(1).mockRejectedValueOnce(2).mockResolvedValue(0);
  const onError = vi.fn();
  const run = retry(load, onError);
  await vi.advanceTimersByTimeAsync(3000);
  await run;
  expect(load).toHaveBeenCalledTimes(3);
  expect(onError).toHaveBeenCalledExactlyOnceWith(1);

  let done = false;
  const failing = vi.fn().mockRejectedValue(3);
  const stopped = retry(failing, onError, () => done);
  done = true;
  await vi.advanceTimersByTimeAsync(1000);
  await stopped;
  expect(failing).toHaveBeenCalledTimes(1);
  vi.useRealTimers();
});
