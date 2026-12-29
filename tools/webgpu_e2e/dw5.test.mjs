import assert from "node:assert/strict";
import test from "node:test";
import { isExternalRequest } from "./checks.mjs";
import { endpoints, workerEvents, verifyWorkers, measureShips, verifyShips } from "./dw5.mjs";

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
  const calls = [], report = { workers: { attached: 0, sessions: {} }, errors: [] };
  const page = { call: async (method, _, session) => calls.push([method, session]) };
  workerEvents(page, report, { method: "Target.attachedToTarget", params: { targetInfo: { type: "worker", targetId: "target" }, sessionId: "child" } });
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(calls, ["Runtime.enable", "Network.enable", "Runtime.runIfWaitingForDebugger"].map((m) => [m, "child"]));
  workerEvents(page, report, { method: "Inspector.targetCrashed", sessionId: "child" });
  assert.equal(report.errors.length, 1);
});

test("a leaked bad-cert worker cannot offset a prematurely detached game worker", async () => {
  const workers = { attached: 0, detached: 0, sessions: {} };
  const report = { workers, errors: [], transports: [] };
  const page = { call: async () => {} };
  const emit = (event) => workerEvents(page, report, event, endpoints("dw5_ws_fallback", ws));
  const detach = (sessionId) => emit({ method: "Target.detachedFromTarget", params: { sessionId } });
  for (const sessionId of ["auth", "pin", "game"]) {
    emit({ method: "Target.attachedToTarget", params: { sessionId, targetInfo: { type: "worker", targetId: sessionId + "-target" } } });
    await new Promise((resolve) => setImmediate(resolve));
    emit({ method: sessionId === "pin" ? "Network.webTransportCreated" : "Network.webSocketCreated",
      sessionId, params: { url: sessionId === "pin" ? wt : ws } });
  }
  detach("auth");
  const good = structuredClone(workers);
  good.sessions.pin.detached = true;
  good.detached++;
  assert.equal(verifyWorkers(good, report.transports).sessionId, "game");
  detach("game");
  assert.deepEqual(report.errors, []);
  assert.deepEqual(report.transports, ["WS", "WT", "WS"]);
  assert.deepEqual([workers.attached, workers.detached], [3, 2]);
  assert.throws(() => verifyWorkers(workers, report.transports), /Worker lifetime/);
});

// Rasterize the fixture's overlapping sprites independently of the centroid calculation.
function raceImage(nativeX, wasmX, channels = 3) {
  const width = 1280, height = 720, data = Buffer.alloc(width * height * channels);
  function rect(x, y, w, h, color) {
    for (let j = y - h / 2; j < y + h / 2; j++) {
      for (let i = Math.floor(x - w / 2); i < Math.floor(x + w / 2); i++) {
        data.set(color, (j * width + i) * channels);
      }
    }
  }
  for (const [x, y, color] of [[nativeX, 250, [255, 197, 108]], [wasmX, 470, [80, 239, 241]]]) {
    rect(x - 42, y, 54, 6, color);
    rect(x - 20, y, 30, 52, color);
    rect(x + 4, y, 48, 34, color);
    rect(x + 32, y, 13, 16, color);
    rect(x, y, 22, 20, [15, 28, 56]);
    rect(x + 7, y, 5, 14, [204, 250, 255]);
  }
  return { width, height, data, channels };
}

test("both ship centroids follow meters, rejecting tick-only movement and a frozen lane", () => {
  const check = (image, phase, previous) => verifyShips(measureShips(image, phase, previous), phase, previous);
  const predicted = { tick: 1, meters: [1, 9] }, corrected = { tick: 2, meters: [10, 18] };
  check(raceImage(235, 411), predicted);
  check(raceImage(433, 609, 4), corrected, predicted);
  const restored = { tick: 180, meters: [724, 724] };
  check(raceImage(661, 661), restored, corrected);
  check(raceImage(601, 405), { tick: 360, meters: [1464, 1416] }, restored);
  assert.throws(() => check(raceImage(257, 433), corrected, predicted), /01 NATIVE/);
  assert.throws(() => check(raceImage(433, 411), corrected, predicted), /02 WASM/);
  assert.throws(() => check(raceImage(438, 609), corrected), /centroid/);
  const ghost = raceImage(433, 609);
  ghost.data.set([255, 197, 108], (250 * ghost.width + 215) * 3);
  assert.throws(() => check(ghost, corrected, predicted), /old position/);
});
