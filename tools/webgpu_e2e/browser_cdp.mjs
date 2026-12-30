import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { constants, createReadStream, createWriteStream } from "node:fs";
import { access, mkdir, mkdtemp, readFile, realpath, rm, stat, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import path from "node:path";
import { finished } from "node:stream/promises";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";
import {
  BASELINE_FRAME, EXPOSURE_END_FRAME, GRADED_FRAME, adapterEvidence, frameComplete, isExternalRequest,
  isTransientProfileRemovalError, launchOverrides, measureExposure, redactDiagnostics, sanitizeReport,
  verifyCameraHistory, verifyCloudHistory, verifyDefaultSandbox, verifySteadyEffects, verifyWave11, verifyWave11Allocations,
  verifyWave11Pixels, wave11FrameComplete, FONT_FRAME_LIMIT, verifyFontPhase0, verifyFontPixels,
  WAVE11_BEFORE_FRAME, WAVE11_REBASE_FRAME, WAVE11_NEUTRAL_FRAME, WAVE11_FINAL_FRAME, WAVE11_REPORT_VERSION,
} from "./checks.mjs";
import { liveScenarios, startHost, endpoints, installLive, workerEvents, qualifyLive } from "./dw5.mjs";
import { installTelemetry } from "./telemetry.mjs";
import { compare, countPixels, decodePng, firstGamePixels, fontPixels, measureStripeDisplacement, richness } from "./pixels.mjs";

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
      const readOptions = range ?? (file.size > 0 ? { start: 0, end: file.size - 1 } : undefined);
      const stream = createReadStream(filename, readOptions);
      let recorded = false;
      let sentBytes = 0;
      const record = () => {
        if (!recorded) {
          recorded = true;
          requests.push({ path: pathname, status, bytes: headers["Content-Length"] });
        }
      };
      stream.on("data", (chunk) => {
        sentBytes += chunk.length;
      });
      res.once("close", () => {
        if (sentBytes >= headers["Content-Length"]) record();
        stream.destroy();
      });
      stream.once("end", record);
      res.once("finish", record);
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

async function deadline(promise, milliseconds, label) {
  let timer;
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`Timed out waiting for ${label}`)), milliseconds);
  });
  try { return await Promise.race([promise, expired]); }
  finally { clearTimeout(timer); }
}

async function connect(url, onEvent = () => {}) {
  const socket = new WebSocket(url);
  try {
    await deadline(new Promise((resolve, reject) => {
      socket.addEventListener("open", resolve, { once: true });
      socket.addEventListener("error", () => reject(new Error("Could not open the CDP WebSocket")), { once: true });
    }), 5000, "CDP WebSocket");
  } catch (error) {
    socket.close();
    throw error;
  }
  const pending = new Map();
  let id = 0;
  const disconnected = () => {
    for (const finish of pending.values()) finish({ error: { message: "CDP disconnected" } });
  };
  socket.addEventListener("message", ({ data }) => {
    const message = JSON.parse(data);
    if (message.id) pending.get(message.id)?.(message);
    else onEvent(message);
  });
  socket.addEventListener("close", disconnected);
  return {
    close() {
      disconnected();
      socket.close();
    },
    call(method, params = {}, sessionId) {
      return new Promise((resolve, reject) => {
        const request = ++id;
        const timeout = setTimeout(() => pending.get(request)?.({ error: { message: "CDP timed out" } }), 30_000);
        pending.set(request, ({ result, error }) => {
          clearTimeout(timeout);
          pending.delete(request);
          if (error) reject(new Error(`${method}: ${error.message}`));
          else resolve(result);
        });
        try { socket.send(JSON.stringify({ id: request, method, params, sessionId })); }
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

function launch(executable, profile, overrides, stderrFile) {
  const windows = process.platform === "win32";
  const flags = ["--headless=new", "--no-first-run", "--no-default-browser-check",
    "--disable-crash-reporter", "--disable-background-networking",
    "--disable-background-mode", "--disable-extensions", "--disable-component-update",
    `--window-size=${WIDTH},${HEIGHT}`, `--user-data-dir=${profile}`, "--remote-debugging-port=0"];
  if (!overrides.browserSandbox) flags.push("--no-sandbox");
  if (overrides.gpuSandboxDisabled) flags.push("--disable-gpu-sandbox");
  if (overrides.ignoreGpuBlocklist) flags.push("--ignore-gpu-blocklist");
  if (overrides.enableUnsafeWebGpu) flags.push("--enable-unsafe-webgpu");
  const child = spawn(executable, [...flags, "about:blank"],
    { stdio: ["ignore", "ignore", "pipe"], windowsHide: true, detached: !windows });
  let stderr = "", stderrTruncated = false, spawnError;
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => {
    stderr += chunk;
    if (stderr.length > 12_000) {
      stderr = stderr.slice(-12_000);
      stderrTruncated = true;
    }
  });
  const exited = new Promise((resolve) => {
    child.once("exit", resolve);
    child.on("error", (error) => {
      spawnError = error;
      if (!child.pid) resolve();
    });
  });
  // Edge subprocesses can inherit stderr and hold the pipe after the browser PID exits.
  const stderrDrained = finished(child.stderr, { cleanup: true }).catch(() => {});
  const windowsPidExited = () => {
    if (!windows || !child.pid) return false;
    try { process.kill(child.pid, 0); }
    catch (error) { return error.code === "ESRCH"; }
    return false;
  };
  const exitedWithinGracePeriod = () =>
    deadline(exited, 10_000, "graceful browser exit").then(() => true, windowsPidExited);
  const raw = stderrFile && createWriteStream(stderrFile, { flags: "wx" });
  const rawFinished = raw && finished(raw).then(() => null, (error) => error);
  if (raw) child.stderr.pipe(raw);
  let windowsDescendants = [];
  const captureWindowsDescendants = async () => {
    if (!windows || !child.pid) return;
    const proc = spawn(
      "powershell.exe",
      [
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$root=[int]$env:NARA_E2E_ROOT_PID; $all=Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name; $byParent=@{}; foreach($p in $all){ $k=[int]$p.ParentProcessId; if(-not $byParent.ContainsKey($k)){ $byParent[$k]=@() }; $byParent[$k]+=$p }; $q=[System.Collections.Queue]::new(); $q.Enqueue($root); $out=@(); while($q.Count -gt 0){ $cur=$q.Dequeue(); if($byParent.ContainsKey($cur)){ foreach($c in $byParent[$cur]){ $out+=\"$($c.ProcessId):$($c.Name)\"; $q.Enqueue([int]$c.ProcessId) } } }; $out -join ','",
      ],
      { windowsHide: true, stdio: ["ignore", "pipe", "ignore"], env: { ...process.env, NARA_E2E_ROOT_PID: String(child.pid) } },
    );
    let out = "";
    proc.stdout.setEncoding("utf8");
    proc.stdout.on("data", (chunk) => { out += chunk; });
    await deadline(once(proc, "exit"), 4000, "capture browser descendants").catch(() => {});
    if (proc.pid && proc.exitCode === null && proc.signalCode === null) proc.kill();
    proc.unref();
    windowsDescendants = out.trim().split(",").filter(Boolean).map((item) => {
      const [pid, ...name] = item.split(":");
      return { pid: Number(pid), name: name.join(":") };
    }).filter((item) => Number.isInteger(item.pid) && item.pid > 0 && item.name);
  };
  const reapWindowsDescendants = async () => {
    if (!windows) return;
    const specs = windowsDescendants.map((item) => `${item.pid}:${item.name}`).join(",");
    const reaper = spawn(
      "powershell.exe",
      [
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$wantDir=$env:NARA_E2E_PROFILE_DIR; $byId=@{}; foreach($pair in ($env:NARA_E2E_DESCENDANTS -split ',')){ $parts=$pair -split ':',2; if($parts.Count -eq 2){ $byId[[int]$parts[0]]=$parts[1] } }; foreach($p in (Get-CimInstance Win32_Process | Select-Object ProcessId,Name,CommandLine)){ $id=[int]$p.ProcessId; $hit=($byId.ContainsKey($id) -and $p.Name -eq $byId[$id]) -or ($wantDir -and $p.CommandLine -and $p.CommandLine.IndexOf($wantDir, [System.StringComparison]::OrdinalIgnoreCase) -ge 0); if($hit){ Stop-Process -Id $id -Force -ErrorAction SilentlyContinue } }",
      ],
      { windowsHide: true, stdio: "ignore", env: { ...process.env, NARA_E2E_DESCENDANTS: specs, NARA_E2E_PROFILE_DIR: profile } },
    );
    await deadline(once(reaper, "exit"), 4000, "reap browser descendants").catch(() => {});
    if (reaper.pid && reaper.exitCode === null && reaper.signalCode === null) reaper.kill();
    reaper.unref();
  };
  return {
    reapWindowsDescendants,
    async cdp() {
      const port = await until(async () => {
        if (spawnError) throw spawnError;
        if (child.exitCode !== null || child.signalCode !== null) {
          throw new Error(`Browser exited (${child.exitCode ?? child.signalCode})`);
        }
        try {
          return (await readFile(path.join(profile, "DevToolsActivePort"), "utf8")).split(/\r?\n/)[0];
        } catch (error) {
          if (error.code !== "ENOENT" && error.code !== "EBUSY") throw error;
        }
      }, (value) => /^\d+$/.test(value), "browser DevTools", 15);
      return `http://127.0.0.1:${port}`;
    },
    stderr: () => {
      if (!stderrTruncated) return stderr;
      const firstLineEnd = stderr.indexOf("\n");
      return firstLineEnd < 0 ? "" : stderr.slice(firstLineEnd + 1);
    },
    async stop(browser, pageTargetId) {
      try {
        await captureWindowsDescendants();
        if (browser) {
          if (pageTargetId) {
            await deadline(
              browser.call("Target.closeTarget", { targetId: pageTargetId }),
              2000,
              "Target.closeTarget",
            ).catch(() => {});
          }
          await deadline(browser.call("Browser.close"), 5000, "Browser.close").catch(() => {});
          browser.close();
        }
        if (await exitedWithinGracePeriod()) return;
        if (child.pid && windows) {
          const killer = spawn("taskkill.exe", ["/PID", String(child.pid), "/T", "/F"], { windowsHide: true, stdio: "ignore" });
          let taskkillError;
          try {
            const [code, signal] = await deadline(once(killer, "exit"), 5000, "taskkill");
            if (code !== 0) throw new Error(`taskkill exited with ${code ?? signal}`);
            await deadline(exited, 5000, "browser exit after taskkill");
          } catch (error) {
            taskkillError = error;
          } finally {
            if (killer.pid && killer.exitCode === null && killer.signalCode === null) killer.kill();
            killer.unref();
          }
          // Browser.close can finish while taskkill is looking up the PID. If it is
          // still alive, terminate our child directly and wait for its process handle.
          if (taskkillError && !await exitedWithinGracePeriod()) {
            child.kill();
            await deadline(exited, 10_000, "browser exit after direct termination").catch((error) => {
              if (!windowsPidExited()) {
                throw new Error(`${taskkillError.message}; ${error.message}`, { cause: taskkillError });
              }
            });
          }
        } else if (child.pid) {
          try { process.kill(-child.pid, "SIGKILL"); }
          catch (error) { if (error.code !== "ESRCH") throw error; }
          await deadline(exited, 5000, "browser process group exit");
        }
      } finally {
        await deadline(stderrDrained, 1000, "browser stderr drain").catch(() => {});
        child.stderr.destroy();
        child.unref();
        if (raw) {
          raw.end();
          try {
            const error = await deadline(rawFinished, 5000, "browser stderr log");
            if (error) throw error;
          } finally {
            raw.destroy();
          }
        }
      }
    },
  };
}

async function json(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
  if (!response.ok) throw new Error(`${url} returned HTTP ${response.status}`);
  return response.json();
}

function handleEvent(report, origin, { method, params, sessionId }, allowed) {
  const { errors, networkRequestUrls, externalRequests } = report;
  if (report.scenario === "font_phase0" && method === "Network.responseReceived") {
    const headers = Object.keys(params.response.headers).filter((name) =>
      /^cross-origin-(opener|embedder)-policy$/i.test(name));
    report.isolationHeaders.push(...headers);
    if (headers.length) errors.push({ source: "network", message: "Unexpected COOP/COEP headers" });
  }
  if (method === "Network.requestWillBeSent" || method === "Network.webSocketCreated" || method === "Network.webTransportCreated") {
    const url = params.request?.url ?? params.url;
    networkRequestUrls.push(url);
    if (isExternalRequest(url, origin, allowed)) externalRequests.push(url);
  } else if (method === "Network.loadingFailed") {
    errors.push({ source: "network", type: params.type, message: params.errorText });
  } else if (method === "Runtime.consoleAPICalled" && ["error", "assert"].includes(params.type)) {
    // The platform bridge requests recovery once while the initial sink awaits a gesture.
    // Keep that request visible in the report. Never excuse worker or post-gesture errors.
    if (allowed && !sessionId && !report.audioRecoveryRequests && !report.state?.audio.gestures &&
        params.type === "error" && params.args.length === 1 && params.args[0].value === "WebAudio output recovery requested") {
      report.audioRecoveryRequests = 1;
      return;
    }
    errors.push({ source: sessionId ? "worker console" : "console", type: params.type,
      message: params.args.map((arg) => arg.description ?? arg.value ?? arg.type).join(" ") });
  } else if (method === "Runtime.exceptionThrown") {
    const { exception, text, url, lineNumber } = params.exceptionDetails;
    errors.push({ source: sessionId ? "worker exception" : "Runtime.exceptionThrown", type: exception?.className ?? "exception",
      message: exception?.description ?? `${text} at ${url}:${lineNumber}` });
  } else if (method === "Log.entryAdded" && params.entry.level === "error") {
    const { source, text } = params.entry;
    if (allowed && source === "network" && !report.pinRejection &&
        [...allowed].some((url) => url.startsWith("https:") && text.startsWith("Failed to establish a connection to " + url + ": ")) &&
        text.includes("QUIC_TLS_CERTIFICATE_UNKNOWN") && text.includes("CERTIFICATE_VERIFY_FAILED")) {
      report.pinRejection = "QUIC_TLS_CERTIFICATE_UNKNOWN";
      return;
    }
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

const BOOT_TRACE = ["beforeInit:start", "companion_wasm:42:1312903745", "beforeInit:done",
  "nara_segmented_start:enter", "nara_segmented_start:done", "afterInit"];

async function qualifyWave11({ evaluate, sample, wait, screenshot }, filename, report) {
  const capture = async (frame, output) => {
    await wait(({ gpu }) => gpu.lastPresented === frame && wave11FrameComplete(gpu.frames[frame]),
      `presented and engine-verified Wave 11 frame ${frame}`);
    const image = await screenshot(output);
    assert.equal((await sample()).gpu.lastPresented, frame, "Canvas advanced during the screenshot");
    return image;
  };
  const file = (suffix) => filename.replace(/\.png$/i, `${suffix}.png`);
  const before = await capture(WAVE11_BEFORE_FRAME, file("_before"));
  await evaluate(`Object.assign(globalThis.__nara_e2e, {rebase: true, lastFrame: ${WAVE11_REBASE_FRAME}}); void 0`);
  const after = await capture(WAVE11_REBASE_FRAME, file("_after"));
  await evaluate(`Object.assign(globalThis.__nara_e2e, {neutralIor: true, lastFrame: ${WAVE11_NEUTRAL_FRAME}}); void 0`);
  const neutral = await capture(WAVE11_NEUTRAL_FRAME, file("_ior1"));
  await evaluate(`Object.assign(globalThis.__nara_e2e, {neutralIor: false, lastFrame: ${WAVE11_FINAL_FRAME}}); void 0`);
  const final = await capture(WAVE11_FINAL_FRAME, filename);

  const gallery = WIDTH * 3 / 4;
  const particleLeft = gallery + 52, particleRight = WIDTH - 52, particleTop = 385, particleBottom = 630;
  const pixelChecks = {
    rebase: compare(after, before, 0, 0, gallery),
    fullCanvasRebase: compare(after, before, 0, 0, WIDTH),
    refraction: { ...compare(final, neutral, 384, 384, 192, 176, 292),
      ...measureStripeDisplacement(neutral, final, 392, 292, 176, 94) },
    outsideCrystal: compare(final, neutral, 0, 0, 240),
    ribbonMotion: compare(final, after, gallery + 30, gallery + 30, 260, 52, 260),
    ribbonPixels: countPixels(final, gallery, 40, WIDTH, 330,
      (red, green, blue) => red >= 170 && red > green + 28 && red > blue + 60),
    particleMotion: compare(final, after, particleLeft, particleLeft, particleRight - particleLeft,
      particleTop, particleBottom - particleTop),
    particlePixels: countPixels(final, particleLeft, particleTop, particleRight, particleBottom,
      (red, green, blue) => blue >= 125 && (blue > red + 35 || green > red + 40)),
  };
  Object.assign(report.wave11, { pixelChecks, screenshots: {
    before: path.basename(file("_before")), after: path.basename(file("_after")),
    neutralIor: path.basename(file("_ior1")), final: path.basename(filename),
  } });
  report.pixels = { gallery: richness(final, 0, gallery), panel: richness(final, gallery) };
  Object.assign(report.wave11, verifyWave11((await sample()).gpu));
  assertRich(report.pixels.gallery, 1000, 50, "Wave 11 gallery");
  assertRich(report.pixels.panel, 128, 15, "Wave 11 panel");
  verifyWave11Pixels(pixelChecks);
}

async function qualifyFont({ evaluate, sample, wait, screenshot }, args, report) {
  let initialImage;
  const capture = async (filename, switched) => {
    const state = await wait(({ gpu, font_phase0: font }) =>
      (font.settled && font.locale_switched === switched || gpu.lastPresented === FONT_FRAME_LIMIT) &&
      gpu.engineCompleted === gpu.lastPresented + 1, "settled font presentation");
    const frame = state.gpu.lastPresented;
    assert.ok(state.font_phase0.settled, "Font convergence exceeded the frame limit");
    const image = await screenshot(filename);
    assert.equal((await sample()).gpu.lastPresented, frame, "Font frame advanced during screenshot");
    const pixels = fontPixels(image, initialImage);
    if (!switched) initialImage = image;
    report.pixels[switched ? "after" : "before"] = pixels;
    verifyFontPixels(pixels);
    return frame;
  };
  report.pixels = {};
  const before = await capture(args.screenshot.replace(/\.png$/i, "_before.png"), false);
  await evaluate(`Object.assign(globalThis.__nara_e2e, {switchLocale: true, lastFrame: ${FONT_FRAME_LIMIT}}); void 0`);
  await capture(args.screenshot, true);
  report.font_phase0 = verifyFontPhase0(await sample(), before);
  assert.deepEqual(report.isolationHeaders, []);
  assert.ok(report.requests.some(({ path, status, bytes }) =>
    path.endsWith(".npak") && [200, 206].includes(status) && bytes > 0), "Expected a nonempty boot pack");
}

async function qualify(page, args, report, browser) {
  const call = page.call;
  const wave = args.scenario === "waves_10b_10e";
  const wave11 = args.scenario === "wave11";
  const evaluate = async (expression) => {
    const result = await call("Runtime.evaluate", { expression, returnByValue: true });
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    return result.result.value;
  };
  const sample = async () => {
    const state = await evaluate(`globalThis.__nara_e2e?.state`);
    if (state) report.state = state;
    assert.deepEqual(report.externalRequests, [], "Browser requested URLs outside the fixture origin");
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
  const initial = await wait((state) => state.ready && (args.scenario === "font_phase0" ? state.gpu.engineCompleted >= 1 :
    wave || wave11 ? state.gpu.engineCompleted >= 10 : state.gpu.completed >= 6),
    "Nara ready and verified canvas frames");
  assert.deepEqual(initial.gpu.surface, [WIDTH, HEIGHT], "Unexpected WebGPU surface extent");
  assert.equal(await evaluate("crossOriginIsolated"), false);
  report.canvasAdapter = initial.gpu.canvasAdapter;
  assert.ok(report.canvasAdapter, "No adapter was associated with the Nara canvas");
  Object.assign(report, adapterEvidence(report.canvasAdapter, process.env.NARA_WEBGPU_EXPECT_ADAPTER));
  assert.equal(report.canvasAdapter.isFallbackAdapter, false, "Expected hardware WebGPU on the Nara canvas");
  assert.notEqual(report.adapterExpectation.status, "mismatch",
    `Expected canvas adapter ${report.adapterExpectation.expected}, got ${JSON.stringify(report.canvasAdapter)}`);

  if (liveScenarios.includes(args.scenario)) {
    await qualifyLive({ call, evaluate, sample, wait, screenshot, browser, until }, args, report);
  } else if (args.scenario === "font_phase0") {
    await qualifyFont({ evaluate, sample, wait, screenshot }, args, report);
  } else if (args.scenario === "first_game") {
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
  } else if (wave11) {
    await qualifyWave11({ evaluate, sample, wait, screenshot }, args.screenshot, report);
  } else {
    const capture = async (frame, graded, filename) => {
      const { gpu } = await wait(({ gpu }) => gpu.lastPresented === frame && gpu.engineCompleted >= frame + 1 &&
        frameComplete(gpu.frames[frame]), `presented and engine-verified frame ${frame}`);
      const { presentation, views } = gpu.frames[frame];
      assert.equal(presentation.graded, graded, `Unexpected AfterBloom state on frame ${frame}`);
      const image = await screenshot(filename);
      assert.equal((await sample()).gpu.lastPresented, frame, "Canvas advanced during the screenshot");
      return { image, presentation, views };
    };
    const baseline = await capture(BASELINE_FRAME, false, beforeFile);
    await evaluate(`Object.assign(globalThis.__nara_e2e, {grade: true, freeze: true, lastFrame: ${GRADED_FRAME}}); void 0`);
    const graded = await capture(GRADED_FRAME, true, args.screenshot);
    assert.equal(graded.presentation.tick, baseline.presentation.tick, "Grade comparison changed fixed tick");
    assert.equal(graded.presentation.virtualFrame, baseline.presentation.virtualFrame, "Grade comparison advanced simulation");
    assert.notEqual(graded.presentation.stamp, baseline.presentation.stamp, "Grade comparison reused a presentation");
    assert.notEqual(graded.presentation.serial, baseline.presentation.serial, "Grade comparison reused a GPU submission");
    assert.deepEqual(graded.views.map(({ worldToClip }) => worldToClip), baseline.views.map(({ worldToClip }) => worldToClip),
      "Grade comparison moved a camera");
    const image = graded.image;
    const half = image.width / 2;
    const left = compare(image, baseline.image, 0, 0, half);
    const right = compare(image, baseline.image, half, half, half);
    report.split = { baseline: baseline.presentation, graded: graded.presentation,
      leftBaselineDelta: left.meanAbsoluteRgb, rightBaselineDelta: right.meanAbsoluteRgb,
      left: { ...richness(image, 0, half), difference: left }, right: { ...richness(image, half), difference: right } };
    assertRich(report.split.left, 1000, 50, "graded left view");
    assertRich(report.split.right, 1000, 50, "ungraded right view");
    assert.ok(left.meanAbsoluteRgb >= 8 && left.signedRgb[0] - left.signedRgb[2] > 15,
      `AfterBloom did not warm the left view: ${JSON.stringify(left)}`);
    assert.ok(right.meanAbsoluteRgb <= 1.5, `AfterBloom changed the right view: ${JSON.stringify(right)}`);

    await evaluate(`Object.assign(globalThis.__nara_e2e, {grade: false, freeze: false, lastFrame: ${EXPOSURE_END_FRAME}}); void 0`);
    const targetFrames = EXPOSURE_END_FRAME + 1;
    const { gpu } = await wait(({ gpu }) => gpu.engineCompleted >= targetFrames && frameComplete(gpu.frames[EXPOSURE_END_FRAME]),
      "engine-verified coastal frames through the exposure step");
    assert.equal(gpu.frames.length, targetFrames);
    assert.equal(gpu.engineFailed, 0);
    assert.ok(gpu.frames.every(frameComplete), "Missing a verified coastal frame or its output readback");
    assert.ok(gpu.peakInFlight >= 2, "Expected overlapping, uncompleted browser GPU submissions");
    report.exposure = measureExposure(gpu.frames);
    for (const [side, reading] of report.exposure.views.entries()) {
      assert.ok(reading.deltaEv <= -0.35 && reading.adaptationDeltaEv <= -0.2 && reading.night.multiplier > reading.day.multiplier,
        `Auto exposure did not adapt to lower luminance in view ${side}: ${JSON.stringify(reading)}`);
    }
    report.particles = verifySteadyEffects(gpu);
    report.history = verifyCameraHistory(gpu.frames);
    const movingTicks = new Set(gpu.frames.slice(0, BASELINE_FRAME + 1).map(({ raf }) => raf)).size;
    assert.ok(movingTicks >= 60, "Expected 60 separate live RAF ticks before the grade comparison");
    report.cloudHistory = verifyCloudHistory(gpu.frames, half);
  }

  for (const filename of ["index.html", "assets.manifest", "game.js", "game_bg.wasm", "boot.js"]) {
    assert.ok(report.requests.some((request) => request.path === `/${filename}` && request.status === 200),
      `Web export did not load ${filename}`);
  }
  assert.ok(report.requests.some((request) => /^\/packs\/.+\.npak$/.test(request.path)), "No streamed boot pack");
  const queueTarget = (await sample()).gpu.submitted;
  await wait((state) => state.gpu.completed >= queueTarget, "GPU completion through screenshot capture");
  if (wave11) verifyWave11Allocations((await sample()).gpu);
}

async function run(args) {
  const wave11 = args.scenario === "wave11";
  const report = { scenario: args.scenario, launchOverrides: launchOverrides(process.env),
    errors: [], requests: [], networkRequestUrls: [], externalRequests: [] };
  if (wave11) report.wave11 = { schemaVersion: WAVE11_REPORT_VERSION };
  if (args.scenario === "font_phase0") report.isolationHeaders = [];
  const reportFile = path.resolve(args.report ?? args.screenshot.replace(/\.png$/i, ".json"));
  let scratch, profile, server, child, browser, page, pageTargetId, failure, host, config, allowed;
  const cleanupErrors = [];
  const cleanup = async (step, operation) => {
    try { await operation(); }
    catch (error) { cleanupErrors.push(`${step}: ${error.message}`); }
  };
  try {
    if (wave11) verifyDefaultSandbox(report.launchOverrides);
    await mkdir(path.dirname(path.resolve(args.screenshot)), { recursive: true });
    const executable = await findBrowser(args.browser);
    if (args["scratch-dir"]) await mkdir(args["scratch-dir"], { recursive: true });
    scratch = await realpath(args["scratch-dir"] ?? path.dirname(path.resolve(args.dir)));
    profile = await mkdtemp(path.join(scratch, "nara-browser-"));
    const stderrFile = args["scratch-dir"] && `${profile}.stderr.log`;
    server = await serve(args.dir, report.requests);
    const origin = `http://127.0.0.1:${server.address().port}`;
    child = launch(executable, profile, report.launchOverrides, stderrFile);
    const cdpUrl = await child.cdp();
    const version = await json(`${cdpUrl}/json/version`);
    report.browser = version.Browser;
    browser = await connect(version.webSocketDebuggerUrl);
    const { gpu, commandLine } = await browser.call("SystemInfo.getInfo");
    report.browserGpu = gpu.devices;
    report.compositorRenderer = gpu.auxAttributes?.glRenderer;
    if (wave11) {
      verifyDefaultSandbox(report.launchOverrides, commandLine);
      report.webGpuFeatureStatus = gpu.featureStatus?.webgpu;
    }
    const tabs = await json(`${cdpUrl}/json/list`);
    if (liveScenarios.includes(args.scenario)) {
      report.transports = [];
      host = startHost(args, report, deadline);
      config = await host.ready;
      allowed = endpoints(args.scenario, config.url);
      report.workers = { attached: 0, detached: 0, console: 0, sessions: Object.create(null) };
    }
    const pageTarget = tabs.find(({ type }) => type === "page");
    pageTargetId = pageTarget?.id;
    page = await connect(pageTarget.webSocketDebuggerUrl,
      (event) => {
        if (config) workerEvents(page, report, event, allowed);
        handleEvent(report, origin, event, allowed);
      });
    if (config) {
      await page.call("Target.setAutoAttach", { autoAttach: true, waitForDebuggerOnStart: true, flatten: true,
        filter: [{ type: "worker" }, { type: "worklet" }] });
      await page.call("Page.addScriptToEvaluateOnNewDocument", {
        source: "(" + installLive.toString() + ")(" + JSON.stringify(config) + ");",
      });
    }
    await Promise.all([page.call("Page.enable"), page.call("Runtime.enable"), page.call("Log.enable"), page.call("Network.enable")]);
    await page.call("Emulation.setDeviceMetricsOverride", {
      width: WIDTH, height: HEIGHT, deviceScaleFactor: 1, mobile: false,
    });
    const lastFrame = args.scenario === "font_phase0" ? FONT_FRAME_LIMIT : wave11 ? WAVE11_BEFORE_FRAME : BASELINE_FRAME;
    await page.call("Page.addScriptToEvaluateOnNewDocument", {
      source: `(${installTelemetry.toString()})(${JSON.stringify(args.scenario)}, ${lastFrame});`,
    });
    const navigation = await page.call("Page.navigate", { url: `${origin}/index.html` });
    if (navigation.errorText) throw new Error(navigation.errorText);
    await qualify(page, args, report, browser);
  } catch (error) {
    failure = error;
  } finally {
    try {
      if (host) await cleanup("Stop native host", () => host.stop());
      await cleanup("Close page CDP", () => page?.close());
      await cleanup("Stop browser", () => child?.stop(browser, pageTargetId));
      if (server) {
        server.close();
        server.closeAllConnections();
      }
      if (profile) await cleanup("Remove browser profile", async () => {
        const resolved = await realpath(profile);
        if (path.dirname(resolved) !== scratch) throw new Error("Browser profile escaped scratch directory");
        const removeEnd = performance.now() + 20_000;
        let reapAttempts = 0;
        while (true) {
          try {
            await deadline(rm(resolved, { recursive: true, force: true }), 5000, "browser profile removal");
            return;
          } catch (error) {
            if (!isTransientProfileRemovalError(error.code) || performance.now() >= removeEnd) throw error;
            if (process.platform === "win32" && reapAttempts < 3) {
              reapAttempts++;
              await child?.reapWindowsDescendants?.();
            }
            await sleep(300);
          }
        }
      });
    } finally {
      report.networkRequests = report.networkRequestUrls.length;
      if (report.externalRequests.length) failure ??= new Error("Browser requested URLs outside the fixture origin");
      if (report.errors.length) failure ??= new Error(report.errors[0].message);
      if (report.state?.errors?.length) failure ??= new Error(report.state.errors[0].message);
      if (cleanupErrors.length) {
        report.cleanupErrors = cleanupErrors;
        failure ??= new Error(cleanupErrors.join("\n"));
      }
      report.passed = !failure;
      if (failure) report.failure = failure.message;
      if (child) report.browserStderr = child.stderr();
      await mkdir(path.dirname(reportFile), { recursive: true });
      await writeFile(reportFile, `${JSON.stringify(sanitizeReport(report), null, 2)}\n`);
    }
  }
  if (failure) throw failure;
  const { state, pixels, split, bootTrace, history, cloudHistory, particles, exposure } = report;
  console.log(JSON.stringify({ scenario: args.scenario, browser: report.browser, adapter: report.canvasAdapter,
    adapterModelVerified: report.adapterModelVerified, compositorRenderer: report.compositorRenderer,
    raf: state.raf, submitted: state.gpu.submitted, completed: state.gpu.completed, engineCompleted: state.gpu.engineCompleted,
    peakInFlight: state.gpu.peakInFlight, networkRequests: report.networkRequests,
    pixels, split, bootTrace, history, cloudHistory, particles, exposure, wave11: report.wave11,
    font_phase0: report.font_phase0, errors: 0 }));
}

try {
  const { values } = parseArgs({ options: Object.fromEntries(
    ["dir", "scenario", "screenshot", "report", "scratch-dir", "browser", "host"].map((name) => [name, { type: "string" }])) });
  if (!values.dir || !values.screenshot?.toLowerCase().endsWith(".png") ||
      !["first_game", "multi_wasm", "waves_10b_10e", "wave11", "font_phase0", ...liveScenarios].includes(values.scenario) ||
      (liveScenarios.includes(values.scenario) && !values.host)) {
    throw new Error("Usage: node browser_cdp.mjs --dir EXPORT --scenario SCENARIO --screenshot IMAGE.png [--report REPORT.json] [--browser BROWSER] [--scratch-dir DIR]");
  }
  await run(values);
} catch (error) {
  console.error(redactDiagnostics(error.message));
  process.exitCode = 1;
  // A disconnected browser may leave a CDP socket closing after the report is written.
  setTimeout(() => process.exit(1), 5000).unref();
}
