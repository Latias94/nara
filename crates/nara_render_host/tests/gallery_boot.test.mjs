import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = await readFile(new URL("../../../tools/gallery/example_web/boot.js", import.meta.url), "utf8");

async function boot(performance, wallClock = Date.now) {
  const messages = [];
  const overlay = { dataset: {}, setAttribute() {} };
  const bar = { style: {}, classList: { add() {}, remove() {} } };
  const elements = {
    "nara-status": overlay, "nara-canvas": { addEventListener() {} },
    "nara-progress": {}, "nara-progress-bar": bar,
  };
  const context = {
    Response, Headers, ReadableStream, performance, Date: { now: wallClock },
    navigator: { gpu: {} },
    document: { getElementById: id => elements[id] ?? null },
    window: {
      location: { origin: "https://example.test" }, addEventListener() {},
      parent: { postMessage: data => messages.push(data) },
    },
    fetch: async () => new Response(new Uint8Array([1, 2]), { headers: { "Content-Length": "2" } }),
    gameModule: {
      async default({ module_or_path }) {
        assert.equal((await module_or_path.arrayBuffer()).byteLength, 2);
      },
      nara_example_start() {},
    },
  };
  await runInNewContext(source.replace('import("./game.js")', "gameModule"), context);
  assert.equal(messages.at(-1)?.progress?.phase, "AppSetup", overlay.textContent);
  return { context, messages, bar };
}

test("legacy and structured callbacks share phase and count ordering", async () => {
  const marks = [];
  const { context, messages, bar } = await boot({ mark: name => marks.push(name) });
  const legacy = context.__nara_on_progress;
  const stage = context.__nara_on_startup_progress;
  legacy("gpu", "Requesting WebGPU adapter…");
  stage({ phase: "DeviceRequest", completed: 2, total: 4 });
  legacy("gpu", "Requesting WebGPU adapter…");
  legacy("gpu", "late count", 1, 4);
  assert.equal(messages.at(-1).progress.phase, "DeviceRequest");
  assert.equal(messages.at(-1).progress.completed, 2);
  legacy("shaders", "Compiling", 3, 6);
  const count = messages.length;
  legacy("gpu", "late");
  legacy("shaders", "late", 2, 6);
  stage({ phase: "PipelinePrewarm", completed: 1, total: 6 });
  stage({ phase: "ResourceUpload" });
  assert.equal(messages.length, count);
  legacy("Still compiling");
  const latest = messages.at(-1);
  assert.equal(latest.message, "Still compiling");
  assert.equal(latest.phase, "shaders");
  assert.equal(latest.progress.completed, 3);
  assert.equal(latest.progress.total, 6);
  assert.equal(bar.style.width, "50%");
  stage({ phase: "PipelinePrewarm", completed: 4, total: 6 });
  legacy("shaders", "late", 3, 6);
  assert.equal(messages.at(-1).loaded, 4);
  legacy("frame", "Rendering");
  legacy("shaders", "late", 6, 6);
  assert.equal(messages.at(-1).progress.phase, "FirstFrame");
  stage({ phase: "Interactive" });
  context.__nara_on_ready();
  assert.deepEqual(marks, ["Download", "WasmInstantiate", "AppSetup", "AdapterRequest",
    "DeviceRequest", "PipelinePrewarm", "FirstFrame", "Interactive"].map(name => "nara.startup." + name));
});

test("missing or throwing performance APIs allow streaming and ready", async () => {
  const disabled = () => { throw new Error("disabled"); };
  for (const timing of [undefined, {}, { mark: disabled, now: disabled }, { mark: disabled, now: () => 5 }]) {
    const { messages, context } = await boot(timing);
    assert.ok(messages.some(m => m.phase === "download" && m.loaded === 2));
    context.__nara_on_ready();
    assert.equal(messages.at(-1).state, "ready");
  }
});

test("elapsed time stays monotonic without a timer element across clock and host resets", async () => {
  let now = 500;
  let wall = 10000;
  const { context, messages } = await boot({ now: () => now }, () => wall);
  const stage = context.__nara_on_startup_progress;
  now += 1300;
  wall -= 5000;
  stage({ phase: "SceneBuild", elapsed_ms: 100 });
  assert.equal(messages.at(-1).progress.elapsed_ms, 1300);
  stage({ phase: "AdapterRequest", elapsed_ms: 2500 });
  now = 1;
  stage({ phase: "DeviceRequest", elapsed_ms: 0 });
  assert.equal(messages.at(-1).progress.elapsed_ms, 2500);
  const fallback = await boot(undefined, () => wall);
  wall += 800;
  fallback.context.__nara_on_progress("gpu", "Starting");
  wall -= 850;
  fallback.context.__nara_on_progress("frame", "Rendering");
  assert.equal(fallback.messages.at(-1).progress.elapsed_ms, 800);
});
