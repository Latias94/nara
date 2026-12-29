import assert from "node:assert/strict";
import test from "node:test";
import { isExternalRequest } from "./checks.mjs";
import { endpoints, workerEvents } from "./dw5.mjs";

const origin = "http://127.0.0.1:3090";
const wt = "https://127.0.0.1:3091/", ws = "ws://127.0.0.1:3091/";
test("only the live fixture's exact ephemeral authority is admitted", () => {
  const primary = endpoints("dw5_wt", wt), fallback = endpoints("dw5_ws_fallback", ws);
  assert.ok(isExternalRequest(wt, origin) && isExternalRequest(ws, origin));
  assert.ok(!isExternalRequest(wt, origin, primary) && isExternalRequest(ws, origin, primary));
  assert.ok(!isExternalRequest(wt, origin, fallback) && !isExternalRequest(ws, origin, fallback));
  for (const url of [ws + "elsewhere", wt + "?query", ws.replace("3091", "3092"), ws.replace("ws:", "wss:"),
    wt.replace("127.0.0.1", "localhost"), wt.replace("https:", "http:"), "https://example.org/"]) {
    assert.ok(isExternalRequest(url, origin, fallback));
  }
  assert.throws(() => endpoints("dw5_wt", "https://example.org:3091/"));
  assert.throws(() => endpoints("dw5_ws_fallback", "ws://127.0.0.1/"));
});

test("worker remains paused until both CDP domains are enabled on its own session", async () => {
  const calls = [], report = { workers: { attached: 0 }, errors: [] };
  const page = { call: async (method, _, session) => calls.push([method, session]) };
  workerEvents(page, report, { method: "Target.attachedToTarget", params: { targetInfo: { type: "worker" }, sessionId: "child" } }, new Set());
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(calls, ["Runtime.enable", "Network.enable", "Runtime.runIfWaitingForDebugger"].map((m) => [m, "child"]));
  workerEvents(page, report, { method: "Inspector.targetCrashed", sessionId: "child" });
  assert.equal(report.errors.length, 1);
});
