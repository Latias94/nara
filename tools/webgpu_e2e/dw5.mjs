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

export function workerEvents(page, report, event, workerSessions) {
  const { method, params } = event;
  const workers = report.workers;
  if (method === "Target.attachedToTarget") {
    // Chromium also pauses AudioWorklet targets when auto-attach is enabled.
    if (params.targetInfo.type !== "worker") {
      page.call("Runtime.runIfWaitingForDebugger", {}, params.sessionId).catch((e) => report.errors.push({ source: "attach", message: e.message }));
      return;
    }
    const { sessionId } = params;
    workers.attached++;
    workerSessions.add(sessionId);
    Promise.all(["Runtime.enable", "Network.enable"].map((name) => page.call(name, {}, sessionId)))
      .then(() => page.call("Runtime.runIfWaitingForDebugger", {}, sessionId))
      .catch((e) => report.errors.push({ source: "worker attach", message: e.message }));
  } else if (method === "Target.detachedFromTarget" && workerSessions.delete(params.sessionId)) workers.detached++;
  else if (event.sessionId && method === "Runtime.consoleAPICalled") workers.console++;
  else if (event.sessionId && method === "Inspector.targetCrashed") {
    report.errors.push({ source: "worker", message: "Dedicated worker crashed" });
  }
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
    await until(async () => { await sample(); return evaluate("document.hidden"); }, Boolean, "hidden page", 8);
    await wait(() => report.native.hidden, "native progress while hidden");
    await sleep(350);
    assert.equal(await evaluate("document.hidden"), true);
    await call("Page.bringToFront");
  } finally { await browser.call("Target.closeTarget", { targetId }); }
  const restored = await capture("Restored", "after-resync");
  await command(4);
  const done = await capture("Done");
  report.visibility = await evaluate("globalThis.__dw5.visibility");
  report.pixels = { ...richness(done), correction: compare(before, after, 80, 80, 1120, 160, 180),
    resumed: compare(after, restored, 80, 80, 1120, 160, 400) };
  verifyLive(report);
}

export function verifyLive({ scenario, native, phases, workers, state, pixels, visibility, transports, pinRejection }) {
  const { Predict: before, Correct: after, Restored: restored, Done: end } = phases;
  assert.equal(pinRejection, "QUIC_TLS_CERTIFICATE_UNKNOWN");
  assert.deepEqual(transports, scenario === "dw5_wt" ? ["WT", "WT", "WT"] : ["WS", "WT", "WS"]);
  assert.equal(native.rejected.code, 401);
  assert.equal(end.authError, "AuthRejected(401)");
  if (scenario === "dw5_wt") assert.equal(end.pinError, "TransportFault(1)");
  assert.deepEqual([workers.attached, workers.detached, end.retired], [3, 2, 2]);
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
  assert.equal(state.audio.bursts, 1);
  const seconds = state.audio.audibleFrames / state.audio.rate;
  assert.ok(seconds > 0.09 && seconds < 0.14 && state.audio.quietFrames > state.audio.rate * 0.1);
  assert.ok(pixels.correction.meanAbsoluteRgb > 0.5 && pixels.resumed.meanAbsoluteRgb > 0.5);
}
