import { afterEach, expect, test, vi } from "vitest";
import { httpApi } from "./http";

const answer = (status: number, body: string) => vi.stubGlobal("fetch", async () => new Response(body, { status }));
afterEach(() => vi.unstubAllGlobals());

test("a plain-text refusal is a plain message with the text as detail", async () => {
  answer(422, "Failed to deserialize the JSON body");
  await expect(httpApi.list()).rejects.toMatchObject({ message: "Something went wrong. Try again.", detail: "HTTP 422 Failed to deserialize the JSON body" });
  answer(413, "length limit exceeded");
  await expect(httpApi.list()).rejects.toMatchObject({ message: "That is too large for the server to accept." });
  answer(200, "<html>a proxy's page</html>");
  await expect(httpApi.list()).rejects.toMatchObject({ code: "unknown" });
});

test("the server's own error is passed through", async () => {
  answer(400, JSON.stringify({ code: "settings", message: "No." }));
  await expect(httpApi.list()).rejects.toEqual({ code: "settings", message: "No." });
});
