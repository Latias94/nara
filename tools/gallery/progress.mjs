// Exercise the standalone loader with decoded Fetch chunks and wire headers.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { runInNewContext } from "node:vm";

const [encoding, length, wasmBytes] = JSON.parse(process.argv[2]);
const headers = new Headers();
if (encoding) headers.set("Content-Encoding", encoding);
if (length) headers.set("Content-Length", String(length));
const body = new ReadableStream({
  start(controller) {
    controller.enqueue(new Uint8Array(1024 * 1024));
    controller.enqueue(new Uint8Array(1024 * 1024));
    controller.close();
  },
});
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
      if (data.phase === "download" && data.loaded) {
        reports.push({ ...data, width: bar.style.width, indeterminate: classes.has("indeterminate") });
      }
    } },
  },
  fetch: () => new Response(body, { headers }),
  gameModule: {
    async default({ module_or_path: response }) {
      assert.equal(response.headers.get("content-type"), "application/wasm");
      assert.equal(response.headers.get("content-length"), null);
      assert.equal(response.headers.get("content-encoding"), null);
      assert.equal((await response.arrayBuffer()).byteLength, 2 * 1024 * 1024);
    },
    nara_example_start() {},
  },
});
assert.equal(status.dataset.state, undefined, status.textContent);
console.log(JSON.stringify(reports));
