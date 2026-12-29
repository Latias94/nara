import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdir } from "node:fs/promises";
import path from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { compare, richness } from "./pixels.mjs";

export const liveScenarios = ["dw5_wt", "dw5_ws_fallback"];

export function endpoints(scenario, url) {
  const endpoint = new URL(url);
  assert.equal(endpoint.hostname, "127.0.0.1");
  assert.ok(endpoint.port && endpoint.href === endpoint.origin + "/");
  assert.equal(endpoint.protocol, scenario === "dw5_wt" ? "https:" : "ws:");
  return new Set([endpoint.href, "https://" + endpoint.host + "/"]);
}

export function startHost(args, report, deadline) {
  const child = spawn(args.host, [args.scenario], { windowsHide: true, stdio: ["pipe", "pipe", "inherit"] });
  let ready, reject, closing = false;
  const started = new Promise((resolve, fail) => { ready = resolve; reject = fail; });
  const error = (message) => {
    report.errors.push({ source: "native", message });
    reject(new Error(message));
  };
  const exited = new Promise((resolve) => {
    child.once("error", (e) => { error(e.message); resolve(); });
    child.once("exit", (code) => {
      if (!closing || code !== 0) error("Native host exited with " + code);
      resolve();
    });
  });
  child.stdin.on("error", (e) => error(e.message));
  report.native = {};
  createInterface({ input: child.stdout }).on("line", (line) => {
    try {
      const { event, ...data } = JSON.parse(line);
      if (event === "ready") return ready(data);
      assert.ok(["rejected", "hidden", "complete"].includes(event) && !report.native[event]);
      report.native[event] = data;
    } catch { error("Invalid native event"); }
  });
  return {
    ready: deadline(started, 15000, "native host"),
    async stop() {
      closing = true;
      child.stdin.end();
      try { await deadline(exited, 5000, "native shutdown"); }
      finally { if (child.exitCode === null) child.kill(); }
    },
  };
}

export function workerEvents(page, report, event, allowed) {
  const { method, params } = event;
  const workers = report.workers;
  if (method === "Target.attachedToTarget") {
    // Chromium also pauses AudioWorklet targets when auto-attach is enabled.
    if (params.targetInfo.type !== "worker") {
      page.call("Runtime.runIfWaitingForDebugger", {}, params.sessionId).catch((e) => report.errors.push({ source: "attach", message: e.message }));
      return;
    }
    const { sessionId } = params;
    if (workers.sessions[sessionId]) {
      report.errors.push({ source: "worker", message: "Duplicate worker session" });
      return;
    }
    workers.attached++;
    const record = workers.sessions[sessionId] = { sessionId, targetId: params.targetInfo.targetId,
      attached: true, domainsEnabled: false, transport: null, detached: false };
    Promise.all(["Runtime.enable", "Network.enable"].map((name) => page.call(name, {}, sessionId)))
      .then(() => {
        record.domainsEnabled = true;
        return page.call("Runtime.runIfWaitingForDebugger", {}, sessionId);
      })
      .catch((e) => report.errors.push({ source: "worker attach", message: e.message }));
  } else if (method === "Target.detachedFromTarget") {
    const record = workers.sessions[params.sessionId];
    if (!record) return; // AudioWorklet
    if (record.detached || (params.targetId && record.targetId !== params.targetId)) {
      report.errors.push({ source: "worker", message: "Unexpected worker detach" });
    }
    record.detached = true;
    workers.detached++;
  } else if (method === "Network.webTransportCreated" || method === "Network.webSocketCreated") {
    const record = workers.sessions[event.sessionId];
    if (!allowed.has(params.url) || !record?.domainsEnabled || record.detached || record.transport) {
      report.errors.push({ source: "worker", message: "Unattributed or duplicate transport" });
      return;
    }
    record.transport = method === "Network.webSocketCreated" ? "WS" : "WT";
    record.attempt = report.transports.length;
    report.transports.push(record.transport);
  } else if (event.sessionId && method === "Runtime.consoleAPICalled") workers.console++;
  else if (event.sessionId && method === "Inspector.targetCrashed") {
    report.errors.push({ source: "worker", message: "Dedicated worker crashed" });
  }
}

export function verifyWorkers(workers, transports) {
  const attempts = Object.values(workers.sessions).sort((a, b) => a.attempt - b.attempt);
  assert.deepEqual([workers.attached, workers.detached, attempts.length], [3, 2, 3]);
  assert.equal(new Set(attempts.map((record) => record.targetId)).size, 3);
  for (const [index, record] of attempts.entries()) {
    assert.ok(record.sessionId && record.targetId && workers.sessions[record.sessionId] === record);
    assert.ok(record.attached && record.domainsEnabled);
    assert.deepEqual([record.attempt, record.transport], [index, transports[index]]);
    assert.equal(record.detached, index < 2, "Worker lifetime for attempt " + index);
  }
  return attempts[2];
}

// This script runs in the fixture document. The track and both ships are rendered by Nara.
export function installLive(config) {
  const live = globalThis.__dw5 = { config, command: 0, visibility: [] };
  document.addEventListener("visibilitychange", () => live.visibility.push(document.visibilityState));
  addEventListener("DOMContentLoaded", () => {
    const hud = document.createElement("div");
    hud.style.cssText = "position:fixed;inset:0;pointer-events:none;z-index:100;color:#edf4ff;font:600 18px monospace;letter-spacing:2px";
    hud.innerHTML = '<div style="position:absolute;left:80px;top:57px;color:#90a3b8">DW5 &nbsp;/&nbsp; ' +
      (config.url.startsWith("ws:") ? "WEBSOCKET FALLBACK" : "WEBTRANSPORT") + '</div>' +
      '<div style="position:absolute;left:80px;top:88px;font:700 36px system-ui"></div>' +
      '<div style="position:absolute;right:80px;top:90px;font-size:32px"></div>' +
      '<div style="position:absolute;left:94px;top:169px;color:#ffad68">01 &nbsp; NATIVE</div>' +
      '<div style="position:absolute;left:94px;top:389px;color:#58ede1">02 &nbsp; WASM</div>' +
      '<div style="position:absolute;left:80px;bottom:78px;color:#9fb2c8"></div>';
    document.body.append(hud);
    function paint() {
      const state = globalThis.__nara_e2e.state.live;
      if (state) {
        hud.children[1].textContent = ({ Predict: "Predicted position", Correct: "Rollback correction", Restored: "Checkpoint restored", Done: "Synchronized" })[state.stage] ?? state.stage;
        hud.children[2].textContent = String(state.tick).padStart(3, "0") + " / 360";
        hud.children[5].textContent = "REPLAY STEPS   " + state.replaySteps + "     •     RESYNCS   " + state.resync.count + "     •     CUE STARTS   " + state.audio.physicalStarts;
      }
      requestAnimationFrame(paint);
    }
    paint();
  });
}

// Non-overlapping vertical strips of the colored hull in dw5_live::draw, with
// the centered 22x20 cockpit removed. The trail shifts the centroid left.
const strips = [[-69, -35, 6], [-35, -5, 52], [-5, 28, 34], [28, 38.5, 16]];
const area = strips.reduce((sum, [l, r, h]) => sum + (r - l) * h, -22 * 20);
const centroidOffset = strips.reduce((sum, [l, r, h]) => sum + (r - l) * h * (r + l) / 2, 0) / area;
const shipX = (meters) => 640 - 427 + (meters * 22) % 860;

export function measureShips(image, phase, previous) {
  const { width, height, channels, data } = image;
  assert.deepEqual([width, height], [1280, 720]);
  return ["01 NATIVE", "02 WASM"].map((name, seat) => {
    const origin = shipX(phase.meters[seat]), expectedY = 360 - (110 - 220 * seat);
    const old = previous && shipX(previous.meters[seat]);
    let count = 0, sumX = 0, sumY = 0, stale = 0;
    // Scan the lane independently of the expected X. Exclude the matching HUD labels.
    for (let y = expectedY - 48; y < expectedY + 48; y++) {
      for (let x = 80; x < 1200; x++) {
        const i = (y * width + x) * channels;
        const r = data[i], g = data[i + 1], b = data[i + 2];
        const orange = r > 210 && r - g > 30 && g - b > 55;
        const cyan = g > 190 && b > 190 && Math.min(g, b) - r > 90;
        if (!(seat ? cyan : orange)) continue;
        count++;
        sumX += x + 0.5;
        sumY += y + 0.5;
        // When poses overlap, only the part vacated by the new hull must clear.
        if (previous && x >= old - 69 && x < old + 39 &&
            !strips.some(([l, r, h]) => x >= origin + l - 1 && x < origin + r + 1 &&
              Math.abs(y + 0.5 - expectedY) <= h / 2 + 1)) stale++;
      }
    }
    return { name, count, x: sumX / count, y: sumY / count, stale };
  });
}

export function verifyShips(ships, phase, previous) {
  assert.equal(ships.length, 2);
  for (const [seat, { name, count, x, y, stale }] of ships.entries()) {
    const meters = phase.meters[seat];
    assert.ok(Number.isSafeInteger(meters) && meters >= 0);
    const expectedX = shipX(meters) + centroidOffset, expectedY = 360 - (110 - 220 * seat);
    if (previous) assert.notEqual(shipX(previous.meters[seat]), shipX(meters), name + " did not move");
    assert.equal(stale, 0, name + " left pixels at the old position");
    assert.ok(Math.abs(count - area) < area * 0.08, name + " missing or duplicated hull");
    assert.ok(Math.hypot(x - expectedX, y - expectedY) <= 2,
      name + " centroid " + [x, y] + " expected " + [expectedX, expectedY]);
  }
}

export async function qualifyLive({ call, evaluate, sample, wait, screenshot, browser, until }, args, report) {
  const dir = path.join(path.dirname(args.screenshot), args.scenario);
  await mkdir(dir, { recursive: true });
  const command = (n) => evaluate("globalThis.__dw5.command=" + n);
  const capture = async (stage, filename) => {
    const state = await wait((s) => s.live?.stage === stage && s.live.tick > 0, stage);
    await wait((s) => s.gpu.completed >= state.gpu.completed + 3, "presented " + stage);
    const image = await screenshot(filename ? path.join(dir, filename + ".png") : args.screenshot);
    report.phases[stage] = (await sample()).live;
    return image;
  };
  const mouse = { x: 640, y: 360, button: "left", clickCount: 1 };
  await call("Input.dispatchMouseEvent", { ...mouse, type: "mousePressed", buttons: 1 });
  await call("Input.dispatchMouseEvent", { ...mouse, type: "mouseReleased", buttons: 0 });
  await wait((s) => s.audio.gestures && s.audio.worklets, "trusted WebAudio gesture");
  report.phases = {};
  await command(1);
  await wait((s) => s.live?.audio.physicalStarts === 1 && s.audio.audibleChunks > 0, "speculative PCM");
  const before = await capture("Predict", "before-correction");
  await command(2);
  await wait((s) => s.live?.tick === 2 && s.live.replaySteps > 0, "real replay");
  const after = await capture("Correct", "after-correction");
  await command(3);
  await wait((s) => s.live?.stage === "Parked", "pre-sent inputs");
  const { targetId } = await browser.call("Target.createTarget", { url: "about:blank", background: false });
  try {
    await browser.call("Target.activateTarget", { targetId });
    // Wait purely in Node for the hidden page's real visibilitychange -> Control::Hidden ->
    // native host progress, without waking or stalling the backgrounded WebGPU tab via CDP eval.
    await until(async () => {
      if (report.errors.length) throw new Error(report.errors[0].message);
      return report.native.hidden;
    }, Boolean, "native progress while hidden", 20);
    await sleep(350);
    await call("Page.bringToFront");
  } finally { await browser.call("Target.closeTarget", { targetId }); }
  const restored = await capture("Restored", "after-resync");
  await command(4);
  const done = await capture("Done");
  report.visibility = await evaluate("globalThis.__dw5.visibility");
  const { Predict, Correct, Restored, Done } = report.phases;
  const ships = { Predict: measureShips(before, Predict), Correct: measureShips(after, Correct, Predict),
    Restored: measureShips(restored, Restored, Correct), Done: measureShips(done, Done, Restored) };
  report.pixels = { ...richness(done), ships, correction: compare(before, after, 80, 80, 1120, 160, 180),
    resumed: compare(after, restored, 80, 80, 1120, 160, 400) };
  const active = verifyLive(report);
  const probe = await call("Runtime.evaluate", { expression: "self instanceof DedicatedWorkerGlobalScope" }, active.sessionId);
  assert.equal(probe.result.value, true, "Game worker must still respond at the final sample");
  assert.equal(active.detached, false);
}

export function verifyLive({ scenario, native, phases, workers, state, pixels, visibility, transports, pinRejection }) {
  const { Predict: before, Correct: after, Restored: restored, Done: end } = phases;
  assert.equal(pinRejection, "QUIC_TLS_CERTIFICATE_UNKNOWN");
  assert.deepEqual(transports, scenario === "dw5_wt" ? ["WT", "WT", "WT"] : ["WS", "WT", "WS"]);
  assert.equal(native.rejected.code, 401);
  assert.equal(end.authError, "AuthRejected(401)");
  if (scenario === "dw5_wt") assert.equal(end.pinError, "TransportFault(1)");
  const active = verifyWorkers(workers, transports);
  assert.equal(end.retired, 2);
  assert.deepEqual([before.tick, before.audio.emissions, before.audio.physicalStarts], [1, 1, 1]);
  assert.deepEqual([after.tick, after.mispredicted, after.replaySteps], [2, true, 1]);
  assert.deepEqual(visibility, ["hidden", "visible"]);
  assert.deepEqual([native.hidden.from, native.hidden.to, restored.tick, end.resync.count], [174, 180, 180, 1]);
  assert.ok(end.resync.hiddenMs >= 250 && end.resync.chunks > 0 && end.resync.chunks <= 4);
  assert.equal(end.resync.digest, native.hidden.digest);
  assert.notEqual(end.resync.prior, native.hidden.digest);
  assert.ok(end.maxSteps <= 4 && end.maxReplay <= 12);
  assert.deepEqual([native.complete.inputs, native.complete.tick, end.tick, end.committed], [360, 359, 360, 359]);
  assert.match(end.digest, /^[0-9a-f]{64}$/);
  assert.equal(end.digest, native.complete.digest);
  assert.deepEqual(end.prefix, native.complete.prefix);
  assert.deepEqual(end.audio, { emissions: 2, admissions: 1, physicalStarts: 1, deduplicated: 1, duplicateStarts: 0, confirmed: 1 });
  assert.ok(state.audio.audibleChunks > 0 && state.audio.gestures > 0 && state.audio.peak > 0);
  assert.equal(state.audio.bursts, 1, "PCM must be continuous across worklet underruns");
  assert.ok(state.audio.outputFrames >= state.audio.audibleFrames + state.audio.quietFrames &&
    state.audio.outputFrames >= state.audio.underrunFrames + state.audio.audibleFrames);
  const seconds = state.audio.audibleFrames / state.audio.rate;
  assert.ok(seconds > 0.09 && seconds < 0.14 && state.audio.quietFrames > state.audio.rate * 0.1);
  verifyShips(pixels.ships.Predict, before);
  verifyShips(pixels.ships.Correct, after, before);
  verifyShips(pixels.ships.Restored, restored, after);
  verifyShips(pixels.ships.Done, end, restored);
  assert.ok(pixels.correction.meanAbsoluteRgb > 0.5 && pixels.resumed.meanAbsoluteRgb > 0.5);
  return active;
}
