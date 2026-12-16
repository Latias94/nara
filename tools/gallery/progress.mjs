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
const reports = [];
const classes = new Set();
const bar = { style: {}, classList: { add: name => classes.add(name), remove: name => classes.delete(name) } };
const status = { dataset: {}, addEventListener() {}, setAttribute() {} };
let now = 0;
const source = await readFile(new URL("./example_web/boot.js", import.meta.url), "utf8");
await runInNewContext(source.replace('import("./game.js")', "gameModule"), {
  Response, Headers, ReadableStream, navigator: { gpu: {} }, performance: { now: () => now += 100 },
  document: {
    documentElement: { dataset: { wasmBytes } },
    getElementById: id => id === "nara-progress-bar" ? bar : status,
  },
  window: {
    addEventListener() {}, location: { origin: "https://example.test" },
    parent: { postMessage(data) {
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
    nara_example_start() {},
  },
});
assert.equal(body.locked, false);
if (mode === "error") {
  assert.equal(status.dataset.state, "error");
  assert.match(status.textContent, /read failed/);
} else {
  assert.equal(status.dataset.state, undefined, status.textContent);
}
if (mode === "cancel") assert.equal(cancelled, "stop");
assert.equal(phases.includes("compile"), mode === "read");
console.log(JSON.stringify(reports));
