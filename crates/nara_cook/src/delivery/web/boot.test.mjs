import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = (await readFile(new URL("./boot.js", import.meta.url), "utf8"))
  .replaceAll("import(", "loadModule(");
const fixture = JSON.parse(await readFile(new URL("./two-scenes.json", import.meta.url), "utf8"));
const manifest = Uint8Array.from(Buffer.from(fixture.manifest, "hex"));
const archive = fixture.packs.map((pack) => Buffer.from(pack, "hex"));

function decodeManifest(bytes) {
  assert.equal(Buffer.from(bytes.subarray(0, 4)).toString(), "NMAN");
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  assert.equal(view.getUint32(4, true), 1);
  assert.ok(bytes.subarray(8, 40).some(Boolean));
  const packs = [];
  let offset = 48;
  for (let id = 0; id < view.getUint32(40, true); id++) {
    const length = Number(view.getBigUint64(offset, true));
    const digest = Buffer.from(bytes.subarray(offset + 8, offset + 40)).toString("hex");
    packs.push({ length, path: `packs/${digest}.npak` });
    offset += 48 + 4 * view.getUint32(offset + 44, true);
  }
  const scenes = new Map();
  for (let id = 0; id < view.getUint32(44, true); id++) {
    const key = bytes[offset + 15];
    const pack = view.getUint32(offset + 32, true);
    const kind = view.getBigUint64(offset + 36, true);
    if (kind === 1n) {
      scenes.set(key, packs[pack]);
    } else {
      assert.equal(kind, 5n);
      assert.equal(pack, 0);
    }
    offset += 44;
  }
  assert.equal(offset, bytes.length);
  return { packs, scenes };
}

const { packs } = decodeManifest(manifest);
const packUrl = (index) => `./${packs[index].path}`;

function response(bytes, { status = 200, range = null, reads = [], name, type, cancels = [] } = {}) {
  let offset = 0;
  const body = type === "byob" ? {
    getReader({ mode }) {
      assert.equal(mode, "byob");
      return {
        async read(target) {
          if (offset === bytes.length) return { done: true };
          const size = Math.min(11, bytes.length - offset, target.byteLength);
          target.set(bytes.subarray(offset, offset + size));
          offset += size;
          reads.push([name, size, target.byteLength]);
          return { done: false, value: target.subarray(0, size) };
        },
        releaseLock() {},
        async cancel() { cancels.push(name); },
      };
    },
    async cancel() { cancels.push(name); },
  } : new ReadableStream({
    pull(controller) {
      if (offset === bytes.length) return controller.close();
      const size = type === "subarray" ? Math.min(7, bytes.length - offset) : bytes.length;
      const backing = new Uint8Array(bytes.length + 128);
      backing.set(bytes.subarray(offset, offset + size), 4);
      offset += size;
      reads.push([name, size, backing.byteLength]);
      controller.enqueue(backing.subarray(4, 4 + size));
    },
    cancel() { cancels.push(name); },
  }, { highWaterMark: 0 });
  return { ok: status === 200, status, headers: { get: () => range }, body };
}

async function harness({ fatal = false, mode = "plain", defaultReader, failSecond = false, missingStart = false,
                         pso, wasmResponse, wasmBytes, legacy = false, consumeWasm, extraContext = {},
                         onStart } = {}) {
  const calls = [];
  const gets = [];
  const reads = [];
  const cancels = [];
  const signals = [];
  const received = [];
  const progress = [];
  const messages = [];
  const phases = [];
  const status = { dataset: {}, hidden: true, setAttribute() {} };
  const download = { removeAttribute(name) { delete this[name]; } };
  const elapsed = { hidden: true, textContent: "" };
  const saveStatus = { hidden: true, textContent: "" };
  const elements = new Map([["nara-status", status], ["nara-save-status", saveStatus]]);
  if (!legacy) {
    const text = {};
    elements.set("nara-status-text", text);
    elements.set("nara-progress", download);
    elements.set("nara-status-elapsed", elapsed);
    Object.defineProperty(status, "textContent", { get: () => text.textContent });
  }
  let bootRef;
  let requestProduct;
  const context = {
    AbortController, Error, URL, Headers, Response, ReadableStream,
    document: {
      documentElement: { dataset: { wasmBytes } },
      baseURI: "https://example.test/relay/",
      getElementById: id => elements.get(id) ?? null,
      querySelector(key) {
        return { content: key.includes("asset-manifest") ? "./assets.manifest" : "./hook.js" };
      },
    },
    window: {
      addEventListener() {}, location: { origin: "https://example.test" },
      parent: { postMessage(data) {
        messages.push({ ...data, bar: { ...download } });
        if (data.phase) phases.push(data.phase);
        if (data.phase === "download" && data.loaded) progress.push({ ...data, bar: { ...download } });
      } },
    },
    navigator: { gpu: {} },
    async fetch(input, options) {
      const url = String(input);
      gets.push([url, options?.headers?.Range ?? null]);
      if (url === "./assets.manifest") return response(manifest, { type: "byob" });
      if (url === "./game_bg.wasm") return wasmResponse ?? { ok: true };
      if (url === "https://example.test/relay/pso_manifest.npso") {
        return response(pso ?? new Uint8Array(), { status: pso ? 200 : 404, type: "byob" });
      }
      assert.equal(options.method, "GET");
      const index = packs.findIndex((pack) => `./${pack.path}` === url);
      assert.notEqual(index, -1, `unexpected request for ${url}`);
      signals.push(options.signal);
      const length = packs[index].length;
      if (options.headers && mode === "unsupported") {
        return response(new Uint8Array(), { status: 416, name: url, cancels });
      }
      const partial = options.headers && ["partial", "invalid-range"].includes(mode);
      let bytes = archive[index];
      if (mode === "truncated" || (failSecond && index === 1)) bytes = bytes.subarray(0, bytes.length - 1);
      return response(bytes, {
        status: partial ? 206 : 200,
        range: partial ? `bytes 0-${length - 1}/${length + Number(mode === "invalid-range")}` : null,
        reads, name: url, type: defaultReader ?? "byob", cancels,
      });
    },
    async loadModule(specifier) {
      if (specifier === "./hook.js") {
        return {
          async beforeInit(boot) {
            await Promise.resolve();
            bootRef = boot;
            boot.plugins.ready = true;
            boot.preferRange = ["partial", "invalid-range", "ignored", "unsupported"].includes(mode);
            calls.push("beforeInit");
          },
          async afterInit({ wasm }) { calls.push(wasm.result); },
        };
      }
      assert.equal(specifier, "./game.js");
      calls.push("import game");
      const game = {
        async default({ module_or_path: wasm }) {
          if (wasmResponse) {
            assert.equal(wasm.headers.get("content-type"), "application/wasm");
            assert.equal(wasm.headers.get("content-encoding"), null);
            assert.equal(wasm.headers.get("content-length"), null);
            if (consumeWasm) await consumeWasm(wasm);
            else assert.equal((await wasm.arrayBuffer()).byteLength, 2 * 1024 * 1024);
          }
          assert.equal(context.__nara_boot.plugins.ready, true);
          calls.push("init game");
          if (fatal) context.__nara_on_error(new Error("fatal startup"));
          return { result: "afterInit" };
        },
        async nara_segmented_start() {
          calls.push("async start");
          if (onStart) onStart();
          assert.equal(gets.filter(([url]) => url.endsWith(".npak")).length, 0);
          const boot = context.__nara_boot;
          assert.deepEqual(Buffer.from(boot.manifest), Buffer.from(manifest));
          const { scenes } = decodeManifest(boot.manifest);
          // This stub mirrors the WASM adapter: copy each returned view into its final slice.
          requestProduct = async (scene) => {
            const { path, length } = scenes.get(scene);
            const stream = boot.openSegment(path, 16, length);
            const input = new Uint8Array(length);
            let offset = 0;
            try {
              assert.equal(await stream.ready, mode === "partial" ? length : null);
              for (let chunk; (chunk = await stream.next()) !== null;) {
                assert.ok(chunk.byteLength <= 16 && chunk.buffer.byteLength <= 16);
                input.set(chunk, offset);
                offset += chunk.length;
              }
              assert.equal(offset, length);
              assert.deepEqual(Buffer.from(input), archive[scene - 1]);
              assert.equal(Buffer.from(input.subarray(0, 4)).toString(), "NPAK");
              received.push(scene);
            } finally {
              stream.cancel();
            }
          };
          await requestProduct(1);
          if (failSecond) await requestProduct(2);
        },
      };
      if (missingStart) delete game.nara_segmented_start;
      return game;
    },
    ...extraContext,
  };
  await runInNewContext(`(async () => { ${source}\n})()`, context);
  return { calls, gets, reads, cancels, signals, received, status, download, elapsed, saveStatus, requestProduct,
    progress, messages, phases, boot: context.__nara_boot, bootRef, setSaveStatus: context.__nara_on_save_status,
    onProgress: context.__nara_on_progress, onReady: context.__nara_on_ready,
    showError: context.__nara_on_error };
}

test("cached page without progress elements can start and display an error", async () => {
  const wasmResponse = new Response(new Uint8Array(2 * 1024 * 1024));
  const { status, calls, showError } = await harness({ legacy: true, wasmResponse });
  assert.ok(calls.includes("async start"));
  assert.match(status.textContent, /Initializing WebGPU/);
  showError(new Error("late failure"));
  assert.equal(status.hidden, false);
  assert.equal(status.textContent, "late failure");
});

test("cancelling a pending Wasm read releases the lock without reporting compile", async () => {
  let cancelled;
  let reading;
  const pending = new Promise(resolve => { reading = resolve; });
  const wasmResponse = new Response(new ReadableStream({
    pull() { reading(); },
    cancel(reason) { cancelled = reason; },
  }, { highWaterMark: 0 }));
  const { phases, status } = await harness({ wasmResponse, async consumeWasm(wasm) {
    await pending;
    await wasm.body.cancel("stop");
  } });
  assert.equal(status.dataset.state, undefined, status.textContent);
  assert.equal(cancelled, "stop");
  assert.equal(wasmResponse.body.locked, false);
  assert.ok(!phases.includes("compile"));
});

test("failed Wasm read releases the lock and preserves the error", async () => {
  const wasmResponse = new Response(new ReadableStream({
    pull(controller) { controller.error(new Error("read failed")); },
  }));
  const { phases, status } = await harness({ wasmResponse });
  assert.equal(status.textContent, "read failed");
  assert.equal(wasmResponse.body.locked, false);
  assert.ok(!phases.includes("compile"));
});

for (const [encoding, length, wasmBytes, total, type = "basic"] of [
  [null, 1500000, "2097152", 2097152, "cors"], [null, 1500000, undefined, 0, "cors"],
  ["identity", 2097152, "1500000", 2097152, "cors"],
  ["br", 512, "2097152", 2097152], ["gzip", 512, undefined, 0],
  ["br", 512, undefined, 0], ["br", 512, "invalid", 0],
  [null, 2097152, undefined, 2097152], [null, 0, undefined, 0],
  [null, 2097152, "1500000", 2097152],
  [null, 1500000, undefined, 0], ["gzip", 512, "1500000", 0],
]) {
  test(`Wasm progress with type=${type} encoding=${encoding} length=${length} metadata=${wasmBytes}`, async () => {
    const headers = new Headers();
    if (encoding) headers.set("Content-Encoding", encoding);
    if (length) headers.set("Content-Length", String(length));
    const wasmResponse = new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(new Uint8Array(1024 * 1024));
        controller.enqueue(new Uint8Array(1024 * 1024));
        controller.close();
      },
    }), { headers });
    Object.defineProperty(wasmResponse, "type", { value: type });
    const canUseLength = encoding === "identity" || (!encoding && type !== "cors");
    const { progress, messages, status } = await harness({ wasmResponse, wasmBytes });
    assert.equal(wasmResponse.body.locked, false);
    if (type === "cors" && !encoding) assert.equal(progress[0].total, total);
    assert.equal(status.dataset.state, undefined, status.textContent);
    assert.equal(progress.at(-1).total, total);
    assert.equal(progress.at(-1).bar.hidden, false);
    const compile = messages.find(m => m.phase === "compile");
    assert.deepEqual([compile.loaded, compile.total, compile.bar.hidden, compile.bar.value, compile.bar.max],
      [0, 0, false, undefined, undefined]);
    if (total) {
      const suffix = canUseLength ? "" : ", uncompressed";
      assert.equal(progress[0].bar.max, total);
      assert.equal(progress[0].bar.value, total / 2);
      assert.equal(progress[0].message, `Downloading WebAssembly… 1.0 MB / 2.0 MB (50%${suffix})`);
      assert.equal(progress.at(-1).message, `Downloading WebAssembly… 2.0 MB / 2.0 MB (100%${suffix})`);
    } else {
      assert.equal(progress.at(-1).bar.value, undefined);
      assert.equal(progress.at(-1).bar.max, undefined);
      const suffix = canUseLength ? "" : " \\(uncompressed\\)";
      assert.match(progress.at(-1).message, new RegExp(`^Downloading WebAssembly… [12][.]0 MB${suffix}$`));
    }
  });
}

test("storage notices can clear after recovery and never cover a fatal error", async () => {
  const { status, saveStatus, setSaveStatus, showError } = await harness();
  setSaveStatus("Settings are still loading.");
  assert.equal(saveStatus.hidden, false);
  assert.equal(saveStatus.textContent, "Settings are still loading.");
  assert.equal(status.hidden, true);
  setSaveStatus("");
  assert.equal(saveStatus.hidden, true);
  setSaveStatus("Save storage is session-only.");
  showError("Fatal error");
  setSaveStatus("Save storage is session-only.");
  assert.equal(saveStatus.hidden, true);
  assert.equal(status.hidden, false);
  assert.equal(status.textContent, "Fatal error");
});

test("initializes hooks in order and only fetches the second scene on its first request", async () => {
  const result = await harness();
  assert.equal(result.status.dataset.state, undefined);
  assert.deepEqual(result.calls, ["beforeInit", "import game", "init game", "async start", "afterInit"]);
  assert.deepEqual(result.gets, [["./assets.manifest", null], ["./game_bg.wasm", null], [packUrl(0), null]]);
  assert.deepEqual(result.received, [1]);
  assert.equal(result.boot.manifest, undefined);
  await result.requestProduct(2);
  assert.deepEqual(result.gets.at(-1), [packUrl(1), null]);
  assert.deepEqual(result.received, [1, 2]);
});

test("loads and bounds the optional pipeline manifest beside the asset manifest", async () => {
  const pso = Uint8Array.of(78, 80, 83, 79);
  const present = await harness({ pso });
  assert.deepEqual(Buffer.from(await present.boot.loadPsoManifest(4)), Buffer.from(pso));
  assert.deepEqual(present.gets.at(-1), ["https://example.test/relay/pso_manifest.npso", null]);
  await assert.rejects(present.boot.loadPsoManifest(3), /Byte limit exceeded/);
  const absent = await harness();
  assert.equal(await absent.boot.loadPsoManifest(4), null);
});

for (const mode of ["partial", "ignored", "unsupported"]) {
  test(`optional Range uses the full GET contract when ${mode}`, async () => {
    const { gets, status } = await harness({ mode });
    assert.equal(status.dataset.state, undefined);
    assert.deepEqual(gets.filter(([url]) => url.endsWith(".npak")), [
      [packUrl(0), `bytes=0-${packs[0].length - 1}`],
      ...(mode === "unsupported" ? [[packUrl(0), null]] : []),
    ]);
  });
}

for (const [mode, error] of [["invalid-range", /Invalid Content-Range/], ["truncated", /Truncated stream/]]) {
  test(`rejects ${mode} HTTP responses and cleans up startup`, async () => {
    const result = await harness({ mode });
    assert.equal(result.status.dataset.state, "error");
    assert.match(result.status.textContent, error);
    assert.equal(result.boot, undefined);
    assert.equal(result.bootRef.manifest, undefined);
    assert.ok(result.signals.every((signal) => signal.aborted));
    assert.deepEqual(result.received, []);
  });
}

for (const defaultReader of ["oversized", "subarray"]) {
  test(`bounds the transfer when a non-BYOB reader provides ${defaultReader} chunks`, async () => {
    const result = await harness({ defaultReader });
    assert.equal(result.status.dataset.state, undefined);
    assert.deepEqual(result.received, [1]);
    assert.ok(result.reads.every(([, , backing]) => backing > 16));
    assert.equal(result.reads.some(([, size]) => size > 16), defaultReader === "oversized");
  });
}

test("cancels midway through an oversized default-reader chunk and drops pending slices", async () => {
  const { boot, reads, cancels, signals } = await harness({ defaultReader: "oversized" });
  const second = boot.openSegment(packs[1].path, 16, packs[1].length);
  const chunk = await second.next();
  assert.equal(chunk.length, 16);
  assert.equal(chunk.buffer.byteLength, 16);
  second.cancel();
  await assert.rejects(second.next(), { name: "AbortError" });
  assert.equal(signals.at(-1).aborted, true);
  assert.deepEqual(cancels, [packUrl(1)]);
  assert.equal(reads.filter(([url]) => url === packUrl(1)).length, 1);
});

test("failure on a second startup pack leaves no pack or manifest references on the global", async () => {
  const { boot, bootRef, received, status } = await harness({ failSecond: true });
  assert.equal(status.dataset.state, "error");
  assert.match(status.textContent, /Truncated stream/);
  assert.deepEqual(received, [1]);
  assert.equal(boot, undefined);
  assert.deepEqual(Object.keys(bootRef).sort(), ["canvasId", "loadPsoManifest", "openSegment", "plugins", "preferRange"]);
});

test("fatal WASM initialization skips startup and afterInit", async () => {
  const { calls, status, boot } = await harness({ fatal: true });
  assert.equal(status.textContent, "fatal startup");
  assert.equal(boot, undefined);
  assert.deepEqual(calls, ["beforeInit", "import game", "init game"]);
});

test("Web delivery rejects a game missing the asynchronous entry point", async () => {
  const { calls, gets, status } = await harness({ missingStart: true });
  assert.deepEqual(calls, ["beforeInit", "import game"]);
  assert.equal(gets.some(([url]) => url.endsWith(".npak")), false);
  assert.match(status.textContent, /must export nara_segmented_start/);
});

test("progress hook, double-rAF yield, elapsed timer, and ready gating", async () => {
  let clock = 500;
  let intervalFn = null;
  let rafCount = 0;
  let rafAtStart = -1;
  const result = await harness({
    onStart() { rafAtStart = rafCount; },
    extraContext: {
      Date: { now: () => clock },
      requestAnimationFrame(fn) {
        rafCount += 1;
        queueMicrotask(fn);
      },
      setInterval(fn, ms) {
        assert.equal(ms, 1000);
        intervalFn = fn;
        return 7;
      },
      clearInterval(id) {
        if (id === 7) intervalFn = null;
      },
    },
  });
  assert.equal(rafAtStart, 2, "must double-rAF yield before nara_segmented_start");
  assert.equal(result.phases.at(-1), "init");
  assert.equal(result.download.hidden, false);
  assert.equal(result.download.value, undefined);
  assert.equal(result.download.max, undefined);
  result.onProgress("shaders", "Compiling shaders… 1 / 4", 1.8, 4.2);
  assert.equal(result.download.hidden, false);
  assert.equal(result.download.value, 1);
  assert.equal(result.download.max, 4);
  result.onProgress(" ", "", -3, Infinity);
  const coerced = result.messages.at(-1);
  assert.equal(coerced.phase, "shaders");
  assert.equal(coerced.message, "Initializing WebGPU…");
  assert.equal(coerced.loaded, 0);
  assert.equal(coerced.total, 0);
  assert.equal(result.download.value, undefined);
  clock += 1999;
  intervalFn();
  assert.equal(result.elapsed.hidden, true);
  clock += 1;
  intervalFn();
  assert.equal(result.elapsed.hidden, false);
  assert.equal(result.elapsed.textContent, "2s");
  clock += 63000;
  intervalFn();
  assert.equal(result.elapsed.textContent, "1m 05s");
  const beforeReady = result.messages.length;
  result.onReady();
  assert.equal(result.elapsed.hidden, true);
  assert.equal(intervalFn, null);
  result.onProgress("shaders", "late", 2, 4);
  assert.equal(result.messages.length, beforeReady + 1, "late progress after ready must be ignored");
});
