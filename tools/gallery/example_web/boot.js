const overlay = document.getElementById("nara-status");
const statusText = document.getElementById("nara-status-text") ?? overlay;
const progressTrack = document.getElementById("nara-progress");
const progressBar = document.getElementById("nara-progress-bar");
const statusElapsed = document.getElementById("nara-status-elapsed");
const canvas = document.getElementById("nara-canvas");
canvas.addEventListener("pointerdown", () => canvas.focus({ preventScroll: true }));
let startupReady = false;
let elapsedTimer;
let elapsedStarted = null;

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
  if (!statusElapsed || elapsedStarted === null) return;
  const seconds = Math.floor((Date.now() - elapsedStarted) / 1000);
  if (seconds >= 2) {
    statusElapsed.textContent = formatElapsed(seconds);
    statusElapsed.hidden = false;
  }
}

function startElapsed() {
  if (!statusElapsed || elapsedStarted !== null) return;
  elapsedStarted = Date.now();
  statusElapsed.hidden = true;
  statusElapsed.textContent = "";
  if (typeof setInterval === "function") elapsedTimer = setInterval(updateElapsed, 1000);
}

function stopElapsed() {
  if (elapsedTimer !== undefined && typeof clearInterval === "function") clearInterval(elapsedTimer);
  elapsedTimer = undefined;
  elapsedStarted = null;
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

function setProgress(phase, text, loaded = 0, total = 0) {
  if (startupReady || overlay.dataset.state === "error") return;
  startElapsed();
  statusText.textContent = text;
  if (progressTrack && progressBar) {
    progressTrack.hidden = false;
    if ((phase === "download" || phase === "shaders") && total > 0 && loaded >= 0 && loaded <= total) {
      progressBar.classList.remove("indeterminate");
      progressBar.style.width = Math.floor((loaded / total) * 100) + "%";
    } else {
      progressBar.classList.add("indeterminate");
      progressBar.style.width = "";
    }
  }
  notify("progress", text, { phase, loaded, total });
}

globalThis.__nara_on_progress = (phase, text, done = 0, total = 0) => {
  const kind = typeof phase === "string" && phase.trim() ? phase.trim() : "shaders";
  const label = typeof text === "string" && text.trim() ? text : "Initializing WebGPU…";
  setProgress(kind, label, nonNegInt(done), nonNegInt(total));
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
        setProgress("compile", "Compiling WebAssembly…", 0, 0);
        controller.close();
        return;
      }
      loaded += value.byteLength;
      const overrun = total > 0 && loaded > total;
      if (overrun) total = 0;
      const now = performance.now();
      if (overrun || now - lastReport >= 60 || loaded === total) {
        lastReport = now;
        const pct = total > 0 ? Math.floor((loaded / total) * 100) : 0;
        const label = total > 0
          ? `Downloading WebAssembly… ${formatMb(loaded)} / ${formatMb(total)} (${pct}%${canUseContentLength ? "" : ", uncompressed"})`
          : `Downloading WebAssembly… ${formatMb(loaded)}${canUseContentLength ? "" : " (uncompressed)"}`;
        setProgress("download", label, loaded, total);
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
  setProgress("download", "Downloading WebAssembly…");
  const [game, wasm] = await Promise.all([import("./game.js"), fetch("./game_bg.wasm")]);
  if (!wasm.ok) throw new Error("Could not load game_bg.wasm (HTTP " + wasm.status + ").");
  const tracked = wrapStreamingProgress(wasm);
  await game.default({ module_or_path: tracked });
  if (typeof game.nara_example_start !== "function") {
    throw new Error("Missing nara_example_start. Rebuild the example for WebGPU.");
  }
  setProgress("init", "Initializing WebGPU…");
  await yieldToPaint();
  if (overlay.dataset.state === "error") return;
  await game.nara_example_start();
}

start().catch(globalThis.__nara_on_error);
