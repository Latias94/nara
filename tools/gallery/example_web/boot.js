const overlay = document.getElementById("nara-status");
const statusText = document.getElementById("nara-status-text") ?? overlay;
const progressTrack = document.getElementById("nara-progress");
const progressBar = document.getElementById("nara-progress-bar");
const statusElapsed = document.getElementById("nara-status-elapsed");
const canvas = document.getElementById("nara-canvas");
canvas.addEventListener("pointerdown", () => canvas.focus({ preventScroll: true }));
let startupReady = false;
let elapsedTimer;
const wallStart = Date.now();
const performanceStart = performanceNow();
let lastElapsed = 0;
let displayedSeconds = 0;

function performanceNow() {
  try {
    const now = globalThis.performance?.now?.();
    if (Number.isFinite(now)) return now;
  } catch { /* Timing APIs can be disabled by the embedder. */ }
  return null;
}

function elapsedMs(hostElapsed = 0) {
  const now = performanceNow();
  const elapsed = now === null || performanceStart === null
    ? Date.now() - wallStart : now - performanceStart;
  lastElapsed = Math.max(lastElapsed, nonNegInt(hostElapsed), nonNegInt(elapsed));
  return lastElapsed;
}

function markPhase(phase) {
  try {
    globalThis.performance?.mark?.("nara.startup." + phase);
  } catch { /* Optional diagnostics must never interrupt startup. */ }
}

function notify(state, message, extra = {}) {
  if (window.parent === window || window.location.origin === "null") return;
  try {
    window.parent.postMessage({ type: "nara-demo-status", state, message, ...extra }, window.location.origin);
  } catch { /* The embedder may have navigated away. */ }
}

function formatMb(bytes) {
  return (bytes / (1024 * 1024)).toFixed(1) + " MB";
}

function formatElapsed(seconds) {
  const total = Math.max(0, Math.floor(seconds));
  if (total < 60) return `${total}s`;
  return `${Math.floor(total / 60)}m ${String(total % 60).padStart(2, "0")}s`;
}

function updateElapsed() {
  if (!statusElapsed || startupReady || overlay.dataset.state === "error") return;
  // Include time spent suspended on browsers whose high-resolution clock pauses.
  displayedSeconds = Math.max(displayedSeconds, Math.floor(Math.max(elapsedMs(), Date.now() - wallStart) / 1000));
  const seconds = displayedSeconds;
  if (seconds >= 2) {
    statusElapsed.textContent = formatElapsed(seconds);
    statusElapsed.hidden = false;
  }
}

function startElapsed() {
  if (!statusElapsed || elapsedTimer !== undefined) return;
  statusElapsed.hidden = true;
  statusElapsed.textContent = "";
  if (typeof setInterval === "function") elapsedTimer = setInterval(updateElapsed, 1000);
}

function stopElapsed() {
  if (elapsedTimer !== undefined && typeof clearInterval === "function") clearInterval(elapsedTimer);
  elapsedTimer = undefined;
  if (statusElapsed) {
    statusElapsed.hidden = true;
    statusElapsed.textContent = "";
  }
}

function nonNegInt(value) {
  const n = Math.trunc(Number(value));
  return Number.isFinite(n) && n > 0 ? n : 0;
}

function yieldToPaint() {
  if (typeof requestAnimationFrame !== "function") return Promise.resolve();
  return new Promise((resolve) => {
    let settled = false;
    let timer;
    const finish = () => {
      if (settled) return;
      settled = true;
      if (timer !== undefined && typeof clearTimeout === "function") clearTimeout(timer);
      resolve();
    };
    if (typeof setTimeout === "function") timer = setTimeout(finish, 100);
    requestAnimationFrame(() => { if (!settled) requestAnimationFrame(finish); });
  });
}

// Preserve the parent gallery's watchdog categories alongside precise milestones.
const stages = {
  Download: ["download", "Downloading WebAssembly…"],
  WasmInstantiate: ["compile", "Compiling and instantiating WebAssembly…"],
  AppSetup: ["init", "Setting up application…"],
  AssetManifest: ["init", "Reading asset manifest…"],
  AssetDecode: ["init", "Decoding assets…"],
  SceneBuild: ["init", "Building scene…"],
  AdapterRequest: ["gpu", "Requesting WebGPU adapter…"],
  DeviceRequest: ["gpu", "Creating WebGPU device…"],
  ResourceUpload: ["gpu", "Preparing and uploading GPU resources…"],
  PipelinePrewarm: ["shaders", "Warming up pipelines…"],
  FirstFrame: ["frame", "Rendering first frame…"],
  Interactive: ["frame", "Ready"],
};
const order = Object.keys(stages);
let lastStage = -1;
let lastProgress;

function stage({ phase, completed = 0, total, elapsed_ms, message }) {
  const index = order.indexOf(phase);
  if (startupReady || overlay.dataset.state === "error" || index < 0 || index < lastStage) return;
  if (!Number.isSafeInteger(completed) || completed < 0) return;
  if (index === lastStage && completed < lastProgress.completed) return;
  if (index !== lastStage) markPhase(phase);
  lastStage = index;
  const [category, label] = stages[phase];
  const known = Number.isSafeInteger(total) && total > 0 && completed <= total;
  const counts = known ? " " + completed + " / " + total : "";
  // The browser timer includes download and instantiation before the host clock starts.
  lastProgress = {
    phase, completed, total: known ? total : null,
    elapsed_ms: elapsedMs(elapsed_ms),
  };
  setProgress(category, message || label + counts, completed, known ? total : 0, lastProgress);
}

function setProgress(phase, text, loaded = 0, total = 0, progress = null) {
  if (startupReady || overlay.dataset.state === "error") return;
  startElapsed();
  statusText.textContent = text;
  if (progressTrack && progressBar) {
    progressTrack.hidden = false;
    if ((progress || phase === "download" || phase === "shaders") && total > 0 && loaded >= 0 && loaded <= total) {
      progressBar.classList.remove("indeterminate");
      progressBar.style.width = Math.floor((loaded / total) * 100) + "%";
    } else {
      progressBar.classList.add("indeterminate");
      progressBar.style.width = "";
    }
  }
  notify("progress", text, { phase, loaded, total, progress });
}

globalThis.__nara_on_startup_progress = stage;
globalThis.__nara_on_progress = (category, text, done = 0, total = 0) => {
  if (category && typeof category === "object") return stage(category);
  const kind = typeof category === "string" ? category.trim() : "";
  if (text === undefined) {
    if (kind && lastProgress) stage({ ...lastProgress, message: kind });
    return;
  }
  const message = typeof text === "string" && text.trim() ? text : "Initializing WebGPU…";
  if (!kind) {
    // Untagged legacy diagnostics carry no progress sample or phase transition.
    if (lastProgress) setProgress(stages[lastProgress.phase][0], message);
    return;
  }
  // Older hosts group several phases together. Prefer an exact known label when possible.
  const candidates = order.filter(name => stages[name][0] === kind);
  const phase = candidates.find(name => message.startsWith(stages[name][1]))
    ?? (candidates.includes(lastProgress?.phase) ? lastProgress.phase : candidates[0]);
  if (!phase) return;
  const counted = kind !== "frame";
  stage({ phase, message, completed: counted ? nonNegInt(done) : 0, total: counted ? nonNegInt(total) : null });
};
globalThis.__nara_on_error = (error) => {
  if (overlay.dataset.state === "error") return;
  overlay.dataset.state = "error";
  stopElapsed();
  overlay.setAttribute("role", "alert");
  if (progressTrack) progressTrack.hidden = true;
  statusText.textContent = error instanceof Error ? error.message : String(error);
  overlay.hidden = false;
  notify("error", statusText.textContent);
};
globalThis.__nara_on_ready = () => {
  if (overlay.dataset.state === "error" || overlay.hidden || startupReady) return;
  if (lastStage < order.indexOf("Interactive")) markPhase("Interactive");
  startupReady = true;
  stopElapsed();
  overlay.hidden = true;
  notify("ready", "");
};
window.addEventListener("error", (event) => globalThis.__nara_on_error(event.error ?? event.message));
window.addEventListener("unhandledrejection", (event) => globalThis.__nara_on_error(event.reason));

function wrapStreamingProgress(response) {
  if (!response.body || typeof response.body.getReader !== "function" || typeof Response !== "function") {
    return response;
  }
  // Fetch decodes the stream, but Content-Length counts bytes on the wire.
  const encoding = response.headers.get("content-encoding")?.trim().toLowerCase();
  const length = Number(response.headers.get("content-length"));
  const wasmBytes = Number(document.documentElement?.dataset.wasmBytes);
  let total = Number.isSafeInteger(wasmBytes) && wasmBytes > 0 ? wasmBytes : 0;
  // Cross-origin responses can expose Content-Length while hiding Content-Encoding.
  const canUseContentLength = encoding === "identity" || (!encoding && response.type !== "cors");
  if (canUseContentLength && Number.isSafeInteger(length) && length > 0) {
    total = length;
  }
  const reader = response.body.getReader();
  let cancelled = false;
  let loaded = 0;
  let lastReport = -Infinity;
  const stream = new ReadableStream({
    async pull(controller) {
      let chunk;
      try {
        chunk = await reader.read();
      } catch (error) {
        if (cancelled) return;
        reader.releaseLock();
        throw error;
      }
      // Cancelling a pending read also resolves it with done=true.
      if (cancelled) return;
      const { done, value } = chunk;
      if (done) {
        reader.releaseLock();
        stage({ phase: "WasmInstantiate" });
        controller.close();
        return;
      }
      loaded += value.byteLength;
      const overrun = total > 0 && loaded > total;
      if (overrun) total = 0;
      const now = elapsedMs();
      if (overrun || now - lastReport >= 60 || loaded === total) {
        lastReport = now;
        const pct = total > 0 ? Math.floor((loaded / total) * 100) : 0;
        const label = total > 0
          ? `Downloading WebAssembly… ${formatMb(loaded)} / ${formatMb(total)} (${pct}%${canUseContentLength ? "" : ", uncompressed"})`
          : `Downloading WebAssembly… ${formatMb(loaded)}${canUseContentLength ? "" : " (uncompressed)"}`;
        stage({ phase: "Download", message: label, completed: loaded, total });
      }
      controller.enqueue(value);
    },
    async cancel(reason) {
      cancelled = true;
      try {
        await reader.cancel(reason);
      } finally {
        reader.releaseLock();
      }
    },
  });
  const headers = new Headers(response.headers);
  headers.set("content-type", "application/wasm");
  headers.delete("content-encoding");
  headers.delete("content-length");
  return new Response(stream, { status: response.status, statusText: response.statusText, headers });
}

async function start() {
  if (!navigator.gpu) {
    throw new Error("WebGPU unavailable. Use a WebGPU-capable browser with hardware acceleration over HTTPS or localhost.");
  }
  stage({ phase: "Download" });
  const [game, wasm] = await Promise.all([import("./game.js"), fetch("./game_bg.wasm")]);
  if (!wasm.ok) throw new Error("Could not load game_bg.wasm (HTTP " + wasm.status + ").");
  const tracked = wrapStreamingProgress(wasm);
  if (tracked === wasm) {
    // Without a readable stream, the download boundary is observable only after buffering.
    const bytes = await wasm.arrayBuffer();
    stage({ phase: "WasmInstantiate" });
    await game.default({ module_or_path: bytes });
  } else {
    await game.default({ module_or_path: tracked });
  }
  if (typeof game.nara_example_start !== "function") {
    throw new Error("Missing nara_example_start. Rebuild the example for WebGPU.");
  }
  stage({ phase: "AppSetup" });
  await yieldToPaint();
  if (overlay.dataset.state === "error") return;
  await game.nara_example_start();
}

start().catch(globalThis.__nara_on_error);
