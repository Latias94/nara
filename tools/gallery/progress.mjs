// Exercise the standalone loader with decoded Fetch chunks and wire headers.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { runInNewContext } from "node:vm";

const [encoding, length, wasmBytes, type = "basic", mode = "read"] = JSON.parse(process.argv[2]);
const headers = new Headers();
if (encoding) headers.set("Content-Encoding", encoding);
if (length) headers.set("Content-Length", String(length));
let cancelled;
let reading;
const pending = new Promise(resolve => { reading = resolve; });
const body = new ReadableStream({
  pull(controller) {
    reading();
    if (mode === "cancel") return;
    if (mode === "error") return controller.error(new Error("read failed"));
    controller.enqueue(new Uint8Array(1024 * 1024));
    controller.enqueue(new Uint8Array(1024 * 1024));
    controller.close();
  },
  cancel(reason) { cancelled = reason; },
}, { highWaterMark: 0 });
const original = new Response(body, { headers });
Object.defineProperty(original, "type", { value: type });
const phases = [];
const messages = [];
const reports = [];
const classes = new Set();
const bar = { style: {}, classList: { add: name => classes.add(name), remove: name => classes.delete(name) } };
const status = { dataset: {}, addEventListener() {}, setAttribute() {} };
const elapsed = { hidden: true, textContent: "" };
let now = 0;
let clockMs = 1000;
let started = false;
let rafQueue = [];
let intervalFn = null;
let intervalId = 0;
let clearedIntervals = [];
const timeoutMap = new Map();
let nextTimeoutId = 1;
const source = await readFile(new URL("./example_web/boot.js", import.meta.url), "utf8");
const vmContext = {
  Response, Headers, ReadableStream, navigator: { gpu: {} }, performance: { now: () => now += 100 },
  document: {
    documentElement: { dataset: { wasmBytes } },
    getElementById: id => id === "nara-progress-bar" ? bar
      : id === "nara-status-elapsed" ? elapsed : status,
  },
  window: {
    addEventListener() {}, location: { origin: "https://example.test" },
    parent: { postMessage(data) {
      messages.push({ ...data, width: bar.style.width, indeterminate: classes.has("indeterminate") });
      if (data.phase) phases.push(data.phase);
      if (data.phase === "download" && data.loaded) {
        reports.push({ ...data, width: bar.style.width, indeterminate: classes.has("indeterminate") });
      }
    } },
  },
  fetch: () => original,
  gameModule: {
    async default({ module_or_path: response }) {
      assert.equal(response.headers.get("content-type"), "application/wasm");
      assert.equal(response.headers.get("content-length"), null);
      assert.equal(response.headers.get("content-encoding"), null);
      if (mode === "cancel") {
        await pending;
        return response.body.cancel("stop");
      }
      assert.equal((await response.arrayBuffer()).byteLength, 2 * 1024 * 1024);
    },
    nara_example_start() { started = true; },
  },
};
if (mode === "lifecycle") {
  vmContext.Date = { now: () => clockMs };
  vmContext.requestAnimationFrame = fn => rafQueue.push(fn);
  vmContext.setTimeout = (fn, ms) => {
    const id = nextTimeoutId++;
    timeoutMap.set(id, { fn, ms });
    return id;
  };
  vmContext.clearTimeout = id => timeoutMap.delete(id);
  vmContext.setInterval = (fn, ms) => {
    assert.equal(ms, 1000);
    intervalFn = fn;
    return ++intervalId;
  };
  vmContext.clearInterval = id => { clearedIntervals.push(id); intervalFn = null; };
}
const bootPromise = runInNewContext(source.replace('import("./game.js")', "gameModule"), vmContext);
if (mode === "lifecycle") {
  for (let i = 0; i < 20 && rafQueue.length === 0; i++) await Promise.resolve();
  assert.equal(started, false, "must yield via double-rAF before nara_example_start");
  assert.equal(phases.at(-1), "init");
  assert.equal(rafQueue.length, 1);
  assert.equal(timeoutMap.size, 1);
  const firstRaf = rafQueue.shift();
  firstRaf();
  assert.equal(started, false, "single rAF must not start yet");
  assert.equal(rafQueue.length, 1);
  rafQueue.shift()();
  await bootPromise;
  assert.equal(started, true);
  assert.equal(timeoutMap.size, 0, "yield fallback timeout must be cleared");
  assert.equal(elapsed.hidden, true);
  clockMs += 1999;
  intervalFn();
  assert.equal(elapsed.hidden, true);
  clockMs += 1;
  intervalFn();
  assert.equal(elapsed.hidden, false);
  assert.equal(elapsed.textContent, "2s");
  clockMs += 63000;
  intervalFn();
  assert.equal(elapsed.textContent, "1m 05s");
  vmContext.__nara_on_progress("shaders", "Compiling shaders… 2 / 4", 2.9, 4.1);
  assert.equal(bar.style.width, "50%");
  assert.equal(classes.has("indeterminate"), false);
  vmContext.__nara_on_progress("", null, -5, "NaN");
  const coerced = messages.at(-1);
  assert.equal(coerced.phase, "shaders");
  assert.equal(coerced.message, "Initializing WebGPU…");
  assert.equal(coerced.loaded, 0);
  assert.equal(coerced.total, 0);
  assert.equal(classes.has("indeterminate"), true);
  vmContext.__nara_on_progress("frame", "Rendering first frame…", 1, 2);
  assert.equal(classes.has("indeterminate"), true);
  const beforeReady = messages.length;
  vmContext.__nara_on_ready();
  assert.equal(status.hidden, true);
  assert.equal(elapsed.hidden, true);
  assert.equal(intervalFn, null);
  assert.deepEqual(clearedIntervals, [1]);
  vmContext.__nara_on_progress("shaders", "late", 3, 4);
  assert.equal(messages.length, beforeReady + 1, "late progress after ready must be ignored");
} else {
  await bootPromise;
}
assert.equal(body.locked, false);
if (mode === "error") {
  assert.equal(status.dataset.state, "error");
  assert.match(status.textContent, /read failed/);
} else {
  assert.equal(status.dataset.state, undefined, status.textContent);
}
if (mode === "cancel") assert.equal(cancelled, "stop");
const compiled = messages.find(m => m.phase === "compile");
assert.equal(Boolean(compiled), mode === "read" || mode === "lifecycle");
if (compiled) {
  assert.equal(compiled.loaded, 0);
  assert.equal(compiled.total, 0);
  assert.equal(compiled.indeterminate, true);
}
console.log(JSON.stringify(reports));
