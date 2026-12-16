const overlay = document.getElementById("nara-status");
const statusText = document.getElementById("nara-status-text") ?? overlay;
const progressTrack = document.getElementById("nara-progress");
const progressBar = document.getElementById("nara-progress-bar");
const canvas = document.getElementById("nara-canvas");
canvas.addEventListener("pointerdown", () => canvas.focus({ preventScroll: true }));

function notify(state, message, extra = {}) {
  if (window.parent === window || window.location.origin === "null") return;
  try {
    window.parent.postMessage({ type: "nara-demo-status", state, message, ...extra }, window.location.origin);
  } catch { /* The embedder may have navigated away. */ }
}

function formatMb(bytes) {
  return (bytes / (1024 * 1024)).toFixed(1) + " MB";
}

function setProgress(phase, text, loaded = 0, total = 0) {
  if (overlay.dataset.state === "error") return;
  statusText.textContent = text;
  if (progressTrack && progressBar) {
    progressTrack.hidden = false;
    if (phase === "download" && total > 0 && loaded <= total) {
      progressBar.classList.remove("indeterminate");
      progressBar.style.width = Math.min(100, Math.round((loaded / total) * 100)) + "%";
    } else {
      progressBar.classList.add("indeterminate");
      progressBar.style.width = "";
    }
  }
  notify("progress", text, { phase, loaded, total });
}

globalThis.__nara_on_error = (error) => {
  if (overlay.dataset.state === "error") return;
  overlay.dataset.state = "error";
  overlay.setAttribute("role", "alert");
  if (progressTrack) progressTrack.hidden = true;
  statusText.textContent = error instanceof Error ? error.message : String(error);
  overlay.hidden = false;
  notify("error", statusText.textContent);
};
globalThis.__nara_on_ready = () => {
  if (overlay.dataset.state === "error" || overlay.hidden) return;
  overlay.hidden = true;
  notify("ready", "");
};
window.addEventListener("error", (event) => globalThis.__nara_on_error(event.error ?? event.message));
window.addEventListener("unhandledrejection", (event) => globalThis.__nara_on_error(event.reason));

function wrapStreamingProgress(response) {
  if (!response.body || typeof response.body.getReader !== "function" || typeof Response !== "function") {
    return response;
  }
  const encoded = Boolean(response.headers.get("content-encoding"));
  const rawLength = Number(response.headers.get("content-length") || 0);
  const total = !encoded && Number.isFinite(rawLength) && rawLength > 0 ? rawLength : 0;
  const reader = response.body.getReader();
  let loaded = 0;
  let lastReport = 0;
  const stream = new ReadableStream({
    async pull(controller) {
      const { done, value } = await reader.read();
      if (done) {
        setProgress("compile", "Compiling WebAssembly…", loaded, total);
        controller.close();
        return;
      }
      loaded += value.byteLength;
      const now = performance.now();
      if (now - lastReport >= 60 || (total > 0 && loaded >= total)) {
        lastReport = now;
        const label = total > 0
          ? `Downloading WebAssembly… ${formatMb(loaded)} / ${formatMb(total)} (${Math.min(100, Math.round((loaded / total) * 100))}%)`
          : `Downloading WebAssembly… ${formatMb(loaded)}`;
        setProgress("download", label, loaded, total);
      }
      controller.enqueue(value);
    },
    cancel(reason) {
      return reader.cancel(reason);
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
  setProgress("shaders", "Initializing WebGPU & compiling shaders…");
  await game.nara_example_start();
}

start().catch(globalThis.__nara_on_error);
