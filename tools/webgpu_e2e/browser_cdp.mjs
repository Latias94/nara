import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { constants, createReadStream } from "node:fs";
import { access, mkdir, mkdtemp, readFile, realpath, rm, stat, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";
import { installTelemetry } from "./telemetry.mjs";
import { compare, decodePng, firstGamePixels, richness } from "./pixels.mjs";

const MIME = {
  ".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8", ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm", ".json": "application/json", ".png": "image/png",
  ".manifest": "application/octet-stream", ".npak": "application/octet-stream", ".npso": "application/octet-stream",
};
const WIDTH = 1280, HEIGHT = 720;
const abort = new AbortController();
for (const signal of ["SIGINT", "SIGTERM"]) process.once(signal, () => abort.abort(new Error(signal)));

function inside(root, filename) {
  const relative = path.relative(root, filename);
  return relative && !path.isAbsolute(relative) && relative !== ".." && !relative.startsWith(`..${path.sep}`);
}

async function findBrowser(explicit) {
  const { env, platform } = process;
  const supplied = explicit || env.NARA_WEBGPU_BROWSER;
  const windowsNames = ["msedge.exe", "chrome.exe", "chromium.exe"];
  const names = platform === "win32" ? windowsNames : ["microsoft-edge", "google-chrome", "chromium", "chromium-browser"];
  const candidates = supplied ? [supplied] : [];
  if (!supplied && platform === "win32") {
    for (const install of ["Microsoft/Edge/Application/msedge.exe", "Google/Chrome/Application/chrome.exe",
      "Chromium/Application/chromium.exe"]) {
      for (const root of [env["ProgramFiles(x86)"], env.ProgramFiles, env.LOCALAPPDATA].filter(Boolean)) {
        candidates.push(path.join(root, install));
      }
    }
  }
  if (!supplied && platform === "darwin") {
    for (const app of ["Microsoft Edge", "Google Chrome", "Chromium"]) {
      candidates.push(path.join("/Applications", `${app}.app`, "Contents/MacOS", app));
    }
  }
  for (const directory of (env.PATH ?? "").split(path.delimiter).filter(Boolean)) {
    for (const name of supplied ? [supplied] : names) {
      if (path.basename(name) === name) {
        candidates.push(path.join(directory, platform === "win32" && !path.extname(name) ? `${name}.exe` : name));
      }
    }
  }
  for (const filename of candidates) {
    try {
      await access(filename, constants.X_OK);
      if ((await stat(filename)).isFile()) return path.resolve(filename);
    } catch {}
  }
  throw new Error(`Could not find ${supplied ?? "Edge, Chrome, or Chromium"}. Set --browser or NARA_WEBGPU_BROWSER.`);
}

function byteRange(header, size) {
  const match = /^bytes=(\d*)-(\d*)$/.exec(header);
  if (!match || (!match[1] && !match[2]) || !size) return null;
  const start = match[1] ? Number(match[1]) : Math.max(0, size - Number(match[2]));
  const end = match[1] && match[2] ? Math.min(size - 1, Number(match[2])) : size - 1;
  return Number.isSafeInteger(start) && start <= end ? { start, end } : null;
}

async function serve(directory, requests) {
  const root = await realpath(directory);
  const server = createServer(async (req, res) => {
    try {
      const url = new URL(req.url, "http://127.0.0.1");
      const pathname = decodeURIComponent(url.pathname);
      if (req.method !== "GET") return res.writeHead(405, { Allow: "GET" }).end();
      if (pathname === "/favicon.ico") return res.writeHead(204).end();
      const candidate = path.resolve(root, pathname === "/" ? "index.html" : `.${pathname}`);
      if (!inside(root, candidate)) return res.writeHead(403).end();
      const filename = await realpath(candidate);
      if (!inside(root, filename)) return res.writeHead(403).end();
      const file = await stat(filename);
      if (!file.isFile()) return res.writeHead(404).end();
      const headers = {
        "Content-Type": MIME[path.extname(filename).toLowerCase()] ?? "application/octet-stream",
        "Accept-Ranges": "bytes", "Cache-Control": "no-store", "Content-Length": file.size,
      };
      let range;
      if (req.headers.range) {
        range = byteRange(req.headers.range, file.size);
        if (!range) return res.writeHead(416, { "Content-Range": `bytes */${file.size}` }).end();
        headers["Content-Range"] = `bytes ${range.start}-${range.end}/${file.size}`;
        headers["Content-Length"] = range.end - range.start + 1;
      }
      const status = range ? 206 : 200;
      const stream = createReadStream(filename, range);
      res.once("close", () => stream.destroy());
      res.once("finish", () => requests.push({ path: pathname, status, bytes: headers["Content-Length"] }));
      stream.on("error", (error) => res.destroy(error));
      stream.pipe(res.writeHead(status, headers));
    } catch (error) {
      const status = { ENOENT: 404, ENOTDIR: 404, EACCES: 403, ERR_INVALID_ARG_VALUE: 400 }[error.code];
      res.writeHead(status ?? (error instanceof URIError ? 400 : 500)).end();
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server;
}

async function connect(url, onEvent = () => {}) {
  const socket = new WebSocket(url);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", () => reject(new Error("Could not open the CDP WebSocket")), { once: true });
    abort.signal.addEventListener("abort", () => reject(abort.signal.reason), { once: true });
  });
  const pending = new Map();
  let id = 0;
  socket.addEventListener("message", ({ data }) => {
    const message = JSON.parse(data);
    if (message.id) pending.get(message.id)?.(message);
    else onEvent(message);
  });
  socket.addEventListener("close", () => {
    for (const finish of pending.values()) finish({ error: { message: "CDP disconnected" } });
  });
  return {
    close: () => socket.close(),
    call(method, params = {}) {
      return new Promise((resolve, reject) => {
        const request = ++id;
        const timeout = setTimeout(() => pending.get(request)?.({ error: { message: "CDP timed out" } }), 30_000);
        pending.set(request, ({ result, error }) => {
          clearTimeout(timeout);
          pending.delete(request);
          if (error) reject(new Error(`${method}: ${error.message}`));
          else resolve(result);
        });
        try { socket.send(JSON.stringify({ id: request, method, params })); }
        catch (error) { pending.get(request)({ error }); }
      });
    },
  };
}

async function until(read, accept, label, seconds = 90) {
  const end = performance.now() + seconds * 1000;
  while (performance.now() < end) {
    abort.signal.throwIfAborted();
    const result = await read();
    if (accept(result)) return result;
    await sleep(40, undefined, { signal: abort.signal });
  }
  throw new Error(`Timed out waiting for ${label}`);
}

function launch(executable, profile) {
  const flags = ["--headless=new", "--disable-gpu-sandbox", "--enable-unsafe-webgpu",
    "--ignore-gpu-blocklist", "--no-first-run", "--no-default-browser-check", "--disable-background-networking",
    "--disable-extensions", `--window-size=${WIDTH},${HEIGHT}`, `--user-data-dir=${profile}`,
    "--remote-debugging-address=127.0.0.1", "--remote-debugging-port=0"];
  if (process.env.NARA_WEBGPU_NO_SANDBOX === "1") flags.push("--no-sandbox");
  const child = spawn(executable, [...flags, "about:blank"],
    { stdio: ["ignore", "ignore", "pipe"], windowsHide: true });
  let stderr = "", spawnError;
  child.stderr.on("data", (bytes) => { stderr = (stderr + bytes).slice(-12_000); });
  child.on("error", (error) => { spawnError = error; });
  const exited = new Promise((resolve) => child.once("close", resolve));
  return {
    async cdp() {
      const port = await until(async () => {
        if (spawnError) throw spawnError;
        if (child.exitCode !== null) throw new Error(`Browser exited (${child.exitCode})\n${stderr}`);
        try {
          return (await readFile(path.join(profile, "DevToolsActivePort"), "utf8")).split(/\r?\n/)[0];
        } catch (error) { if (error.code !== "ENOENT") throw error; }
      }, (value) => /^\d+$/.test(value), "browser DevTools", 15);
      return `http://127.0.0.1:${port}`;
    },
    stderr: () => stderr,
    async stop(browser) {
      if (browser) {
        await Promise.race([browser.call("Browser.close").catch(() => {}), sleep(1500)]);
        browser.close();
      }
      const stopped = await Promise.race([exited.then(() => true), sleep(1500, false)]);
      if (!stopped) {
        if (process.platform === "win32" && child.pid) {
          const killer = spawn("taskkill.exe", ["/PID", String(child.pid), "/T", "/F"], { windowsHide: true, stdio: "ignore" });
          await once(killer, "close").catch(() => child.kill());
        } else child.kill("SIGKILL");
        await exited;
      }
    },
  };
}

async function json(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
  if (!response.ok) throw new Error(`${url} returned HTTP ${response.status}`);
  return response.json();
}

function handleEvent(errors, { method, params }) {
  if (method === "Runtime.consoleAPICalled" && ["error", "assert"].includes(params.type)) {
    errors.push({ source: "console", type: params.type,
      message: params.args.map((arg) => arg.description ?? arg.value ?? arg.type).join(" ") });
  } else if (method === "Runtime.exceptionThrown") {
    const { exception, text, url, lineNumber } = params.exceptionDetails;
    errors.push({ source: "Runtime.exceptionThrown", type: exception?.className ?? "exception",
      message: exception?.description ?? `${text} at ${url}:${lineNumber}` });
  } else if (method === "Log.entryAdded" && params.entry.level === "error") {
    const { source, text } = params.entry;
    errors.push({ source: `browser log (${source})`, type: "error", message: text });
  }
}

function assertRich(metrics, colors, variance, label) {
  assert.ok(metrics.uniqueRgb >= colors && metrics.lumaVariance >= variance,
    `${label} is blank or lacks detail: ${JSON.stringify(metrics)}`);
}

function assertFirstGame(metrics) {
  assert.ok(metrics.playerPixels > 100 && metrics.wallPixels > 100 && metrics.hudTextPixels > 50,
    `Expected player, red wall, and Fret text: ${JSON.stringify(metrics)}`);
  const [even, odd] = metrics.checkerColors;
  assert.ok(even.length === 1 && odd.length === 1 && even[0] !== odd[0], "Expected a checkered tilemap");
}

function verifyCloudHistory(frames) {
  assert.equal(frames.length, 65);
  for (const [frame, { views }] of frames.entries()) {
    assert.equal(views.length, 2, `Expected two cloud reprojection dispatches on frame ${frame}`);
    assert.notEqual(views[0].current, views[1].current, "Split views shared a writable cloud history");
    for (const [side, history] of views.entries()) {
      const last = frames[frame - 1]?.views[side];
      assert.notEqual(history.current, history.previous, `Cloud history aliases on frame ${frame}, view ${side}`);
      if (frame === 0 || frame === 30) {
        assert.equal(history.previous, history.raw, `Expected cloud color reset on frame ${frame}`);
        assert.equal(history.previousGeometry, history.geometry, `Expected cloud geometry reset on frame ${frame}`);
      } else {
        assert.equal(history.previous, last.current, `Cloud color did not follow frame ${frame - 1}, view ${side}`);
        assert.equal(history.previousGeometry, last.geometry, `Cloud geometry did not follow frame ${frame - 1}, view ${side}`);
      }
    }
  }
  const overlappingFrames = frames.filter(({ pendingBefore }) => pendingBefore > 0).length;
  const pairedFrames = [30, 50];
  for (const frame of pairedFrames) {
    assert.equal(frames[frame].raf, frames[frame - 1].raf, `Expected back-to-back frames ${frame - 1} and ${frame}`);
    assert.ok(frames[frame].pendingBefore > 0, `Expected pending GPU work at frame ${frame}`);
  }
  return { frames: frames.length, overlappingFrames, pairedFrames };
}

const BOOT_TRACE = ["beforeInit:start", "companion_wasm:42:1312903745", "beforeInit:done",
  "nara_segmented_start", "afterInit"];

async function qualify(page, args, report) {
  const call = page.call;
  const wave = args.scenario === "waves_10b_10e";
  const evaluate = async (expression) => {
    const result = await call("Runtime.evaluate", { expression, returnByValue: true });
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    return result.result.value;
  };
  const sample = async () => {
    const state = await evaluate(`globalThis.__nara_e2e?.state`);
    if (state) report.state = state;
    const errors = [...report.errors, ...(state?.errors ?? [])];
    if (errors.length) throw new Error(JSON.stringify(errors.slice(0, 8), null, 2));
    return state;
  };
  const wait = (condition, label) => until(sample, (state) => state && condition(state), label);
  const screenshot = async (filename) => {
    const { data } = await call("Page.captureScreenshot", { format: "png", fromSurface: true });
    const png = Buffer.from(data, "base64");
    await writeFile(filename, png);
    const image = decodePng(png);
    assert.equal(image.width, WIDTH);
    assert.equal(image.height, HEIGHT);
    return image;
  };
  const beforeFile = args.screenshot.replace(/\.png$/i, "_before.png");
  const initial = await wait((state) => state.ready && state.gpu.completed >= (wave ? 10 : 6),
    "Nara ready and completed canvas frames");
  assert.deepEqual(initial.gpu.surface, [WIDTH, HEIGHT], "Unexpected WebGPU surface extent");
  assert.equal(await evaluate("crossOriginIsolated"), false);
  assert.ok(initial.gpu.adapters.length, "No WebGPU device request observed");
  for (const adapter of initial.gpu.adapters) assert.equal(adapter.isFallbackAdapter, false, "Expected hardware WebGPU");

  if (args.scenario === "first_game") {
    const before = await screenshot(beforeFile);
    const initialPixels = firstGamePixels(before);
    assertFirstGame(initialPixels);
    assert.ok(Math.abs(initial.playerX + 135) < 0.1, `Unexpected starting position: ${initial.playerX}`);
    const x = WIDTH / 2, y = HEIGHT / 2;
    const mouse = { x, y, button: "left", clickCount: 1 };
    await call("Input.dispatchMouseEvent", { ...mouse, type: "mousePressed", buttons: 1 });
    await call("Input.dispatchMouseEvent", { ...mouse, type: "mouseReleased", buttons: 0 });
    await wait((state) => state.audio.gestures > 0 && state.audio.worklets > 0, "trusted click and AudioWorklet unlock");
    const key = { code: "KeyD", key: "d", windowsVirtualKeyCode: 68, nativeVirtualKeyCode: 68 };
    await call("Input.dispatchKeyEvent", { ...key, type: "keyDown" });
    let collision;
    try {
      collision = await wait((state) => state.collisions > 0 && state.audio.audibleChunks > 0,
        "wall collision and consumed non-silent PCM");
    } finally {
      await call("Input.dispatchKeyEvent", { ...key, type: "keyUp" });
    }
    const stopped = await wait((state) => state.gpu.completed >= collision.gpu.completed + 3, "frames after collision");
    assert.ok(stopped.playerX > 56 && stopped.playerX <= 60.1, `Player did not stop at the wall: ${stopped.playerX}`);
    const after = await screenshot(args.screenshot);
    const pixels = firstGamePixels(after);
    const difference = compare(before, after, 0, 0, WIDTH);
    report.firstGame = { initialPixels, pixels, difference, initialX: initial.playerX, finalX: stopped.playerX };
    assertFirstGame(pixels);
    assert.ok(pixels.playerCenterX - initialPixels.playerCenterX > 200 && difference.meanAbsoluteRgb > 0.4,
      "Player did not visibly move right");
    report.pixels = richness(after);
    assertRich(report.pixels, 32, 15, "first_game");
  } else if (args.scenario === "multi_wasm") {
    const bootModule = await evaluate(`document.querySelector('meta[name="nara-boot-module"]')?.content`);
    assert.equal(bootModule, "./scripts/guest_boot.js");
    await until(async () => {
      await sample();
      return evaluate("globalThis.__nara_boot_trace");
    }, (trace) => trace?.includes("afterInit"), "multi-Wasm afterInit");
    report.bootTrace = await evaluate("globalThis.__nara_boot_trace");
    assert.deepEqual(report.bootTrace, BOOT_TRACE);
    const image = await screenshot(args.screenshot);
    assertFirstGame(firstGamePixels(image));
    report.pixels = richness(image);
    assertRich(report.pixels, 32, 15, "multi-Wasm canvas");
    assert.ok(report.requests.some((request) => request.path === "/wasm/companion.wasm" && request.status === 200));
    assert.ok(report.requests.some((request) => request.path.endsWith(".npak") && request.status === 206),
      "Expected a boot pack loaded through HTTP Range");
  } else {
    const before = await screenshot(beforeFile);
    await evaluate("globalThis.__nara_e2e.grade = true");
    const rendered = await wait((state) => state.gpu.completed >= 65 && state.raf >= 60, "65 completed 3D frames");
    const image = await screenshot(args.screenshot);
    const half = image.width / 2;
    const ungraded = compare(before, before, 0, half, half);
    const graded = compare(image, image, 0, half, half);
    report.split = { ungraded, graded, left: richness(image, 0, half), right: richness(image, half) };
    assertRich(report.split.left, 1000, 50, "graded left view");
    assertRich(report.split.right, 1000, 50, "ungraded right view");
    const warmth = ({ signedRgb }) => signedRgb[0] - signedRgb[2];
    assert.ok(Math.abs(warmth(ungraded)) < 6 && warmth(graded) > 15 && graded.warmerPixelRatio > 0.5,
      `AfterBloom did not warm only the left view: ${JSON.stringify(report.split)}`);
    assert.ok(rendered.gpu.peakInFlight >= 2, "Expected overlapping, uncompleted browser GPU submissions");
    for (const label of ["build_histogram", "adapt_exposure", "project_atmospheric_sky", "generate_noise",
      "project_shadow", "raymarch", "update_foam", "nara_gpu_particles_3d"]) {
      assert.ok(rendered.gpu.compute[label]?.dispatches > 0, `No compute dispatch for ${label}`);
    }
    for (const label of ["init_h0", "evolve_spectrum", "ifft_rows", "ifft_cols", "pack_ocean_maps"]) {
      assert.equal(rendered.gpu.compute[label]?.maxZ, 3, `Expected three cascades for ${label}`);
    }
    assert.ok(rendered.gpu.indirect.nara_gpu_particles_3d > 0, "No GPU particle indirect draw");
    assert.ok(rendered.gpu.indirect.nara_foliage3d > 0, "No foliage indirect draw");
    report.history = rendered.views.map((frames) => {
      const observed = frames.slice(0, 65);
      assert.equal(observed.length, 65);
      const resets = observed.filter(({ reset }) => reset).map(({ frame }) => frame);
      assert.deepEqual(resets, [0, 30], "Expected initial and scripted cut resets only");
      assert.ok(observed.every(({ frame, follows, shadow, wind }, index) =>
        frame === index && (resets.includes(frame) || follows) && shadow && wind),
      "Expected FIFO previous camera pose, cloud shadow bus, and wind field for both views");
      return { frames: observed.length, rafTicks: new Set(observed.map(({ raf }) => raf)).size, resets };
    });
    assert.ok(report.history.every(({ rafTicks }) => rafTicks >= 60), "Expected 60 separate live RAF ticks");
    report.cloudHistory = verifyCloudHistory(rendered.gpu.cloudFrames.slice(0, 65));
  }

  for (const filename of ["index.html", "assets.manifest", "game.js", "game_bg.wasm", "boot.js"]) {
    assert.ok(report.requests.some((request) => request.path === `/${filename}` && request.status === 200),
      `Web export did not load ${filename}`);
  }
  assert.ok(report.requests.some((request) => /^\/packs\/.+\.npak$/.test(request.path)), "No streamed boot pack");
  const queueTarget = (await sample()).gpu.submitted;
  await wait((state) => state.gpu.completed >= queueTarget, "GPU completion through screenshot capture");
}

async function run(args) {
  const waves = args.scenario === "waves_10b_10e";
  const report = { scenario: args.scenario, browserSandbox: process.env.NARA_WEBGPU_NO_SANDBOX !== "1",
    errors: [], requests: [] };
  const executable = await findBrowser(args.browser);
  const scratch = await realpath(args["scratch-dir"] ?? path.dirname(path.resolve(args.dir)));
  const profile = await mkdtemp(path.join(scratch, "nara-browser-"));
  let server, child, browser, page;
  try {
    await mkdir(path.dirname(path.resolve(args.screenshot)), { recursive: true });
    server = await serve(args.dir, report.requests);
    child = launch(executable, profile);
    const cdpUrl = await child.cdp();
    const version = await json(`${cdpUrl}/json/version`);
    report.browser = version.Browser;
    browser = await connect(version.webSocketDebuggerUrl);
    const { gpu } = await browser.call("SystemInfo.getInfo");
    report.browserGpu = gpu.devices;
    report.renderer = gpu.auxAttributes?.glRenderer;
    const expected = process.env.NARA_WEBGPU_EXPECT_ADAPTER;
    if (expected) assert.ok(report.renderer?.includes(expected), `Expected ${expected} but got ${report.renderer}`);
    const tabs = await json(`${cdpUrl}/json/list`);
    page = await connect(tabs.find(({ type }) => type === "page").webSocketDebuggerUrl,
      (event) => handleEvent(report.errors, event));
    await Promise.all([page.call("Page.enable"), page.call("Runtime.enable"), page.call("Log.enable")]);
    await page.call("Emulation.setDeviceMetricsOverride", {
      width: WIDTH, height: HEIGHT, deviceScaleFactor: 1, mobile: false,
    });
    await page.call("Page.addScriptToEvaluateOnNewDocument", { source: `(${installTelemetry.toString()})(${waves});` });
    const navigation = await page.call("Page.navigate", { url: `http://127.0.0.1:${server.address().port}/index.html` });
    if (navigation.errorText) throw new Error(navigation.errorText);
    await qualify(page, args, report);
    report.passed = true;
  } catch (error) {
    report.passed = false;
    report.failure = error.message;
    if (child) report.browserStderr = child.stderr();
    throw error;
  } finally {
    page?.close();
    try { if (child) await child.stop(browser); }
    finally {
      if (server) { server.close(); server.closeAllConnections(); }
      if (path.dirname(await realpath(profile)) === scratch) {
        await rm(profile, { recursive: true, force: true, maxRetries: 15, retryDelay: 100 });
      }
      if (args.report) await writeFile(args.report, `${JSON.stringify(report, null, 2)}\n`);
    }
  }
  const { state, pixels, split, bootTrace, history, cloudHistory } = report;
  console.log(JSON.stringify({ scenario: args.scenario, browser: report.browser, adapter: state.gpu.adapters,
    renderer: report.renderer, raf: state.raf, submitted: state.gpu.submitted, completed: state.gpu.completed,
    peakInFlight: state.gpu.peakInFlight, pixels, split, bootTrace, history, cloudHistory, errors: 0 }));
}

try {
  const { values } = parseArgs({ options: Object.fromEntries(
    ["dir", "scenario", "screenshot", "report", "scratch-dir", "browser"].map((name) => [name, { type: "string" }])) });
  if (!values.dir || !values.screenshot?.toLowerCase().endsWith(".png") ||
      !["first_game", "multi_wasm", "waves_10b_10e"].includes(values.scenario)) {
    throw new Error("Usage: node browser_cdp.mjs --dir EXPORT --scenario SCENARIO --screenshot IMAGE.png [--report REPORT.json] [--browser BROWSER] [--scratch-dir DIR]");
  }
  await run(values);
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
