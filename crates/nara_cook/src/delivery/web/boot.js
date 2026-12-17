const status = document.getElementById("nara-status");
const statusText = document.getElementById("nara-status-text") ?? status;
const download = document.getElementById("nara-progress");
const statusElapsed = document.getElementById("nara-status-elapsed");
const saveStatus = document.getElementById("nara-save-status");
let startupFailed = false;
let startupReady = false;
let elapsedTimer;
let elapsedStarted = null;

function notifyParent(state, message, extra = {}) {
  if (!window.parent || window.parent === window || !window.location || window.location.origin === "null") return;
  try {
    window.parent.postMessage({ type: "nara-demo-status", state, message, ...extra }, window.location.origin);
  } catch { /* Embedder may have navigated away. */ }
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

function setLoadingStatus(phase, text, loaded = 0, total = 0) {
  if (startupFailed || startupReady || status.dataset.state === "error") return;
  startElapsed();
  statusText.textContent = text;
  if (download) {
    download.hidden = false;
    if ((phase === "download" || phase === "shaders") && total > 0 && loaded >= 0 && loaded <= total) {
      download.max = total;
      download.value = loaded;
    } else {
      download.removeAttribute("value");
      download.removeAttribute("max");
    }
  }
  notifyParent("progress", text, { phase, loaded, total });
}

globalThis.__nara_on_progress = (phase, text, done = 0, total = 0) => {
  const kind = typeof phase === "string" && phase.trim() ? phase.trim() : "shaders";
  const label = typeof text === "string" && text.trim() ? text : "Initializing WebGPU…";
  setLoadingStatus(kind, label, nonNegInt(done), nonNegInt(total));
};
globalThis.__nara_on_error = (error) => {
  startupFailed = true;
  stopElapsed();
  if (status.dataset.state === "error") return;
  status.dataset.state = "error";
  status.setAttribute("role", "alert");
  status.hidden = false;
  if (saveStatus) saveStatus.hidden = true;
  if (download) download.hidden = true;
  statusText.textContent = error instanceof Error ? error.message : String(error);
  notifyParent("error", statusText.textContent);
};
globalThis.__nara_on_ready = () => {
  if (startupFailed || startupReady || status.dataset.state === "error") return;
  startupReady = true;
  stopElapsed();
  status.hidden = true;
  notifyParent("ready", "");
};
globalThis.__nara_on_save_status = (message) => {
  if (!saveStatus || startupFailed) return;
  saveStatus.textContent = message;
  saveStatus.hidden = !message;
};

window.addEventListener("error", (event) => {
  globalThis.__nara_on_error(event.error ?? event.message);
});
window.addEventListener("unhandledrejection", (event) => {
  globalThis.__nara_on_error(event.reason);
});

function trackWasmProgress(response) {
  if (typeof Response !== "function" || typeof ReadableStream !== "function" ||
      !response?.body || typeof response.body.getReader !== "function") {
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
  const fmtMb = (b) => (b / (1024 * 1024)).toFixed(1) + " MB";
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
        setLoadingStatus("compile", "Compiling WebAssembly…", 0, 0);
        controller.close();
        return;
      }
      loaded += value.byteLength;
      const overrun = total > 0 && loaded > total;
      if (overrun) total = 0;
      const now = typeof performance !== "undefined" ? performance.now() : Date.now();
      if (overrun || now - lastReport >= 60 || loaded === total) {
        lastReport = now;
        const pct = total > 0 ? Math.floor((loaded / total) * 100) : 0;
        const label = total > 0
          ? `Downloading WebAssembly… ${fmtMb(loaded)} / ${fmtMb(total)} (${pct}%${canUseContentLength ? "" : ", uncompressed"})`
          : `Downloading WebAssembly… ${fmtMb(loaded)}${canUseContentLength ? "" : " (uncompressed)"}`;
        setLoadingStatus("download", label, loaded, total);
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

async function fetchFile(url) {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`Could not load ${url} (HTTP ${response.status}).`);
  }
  return response;
}

const WINDOW = 64 * 1024;
const MANIFEST_LIMIT = 16 * 1024 * 1024;

function openStream(url, windowBytes, expectedLength = 0, preferRange = false, optional = false) {
  if (!Number.isSafeInteger(windowBytes) || windowBytes <= 0) {
    throw new Error(`Invalid transfer window for ${url}.`);
  }
  const controller = new AbortController();
  let reader;
  let byob = true;
  let pending;
  let offset = 0;
  let delivered = 0;
  let ended = false;
  function close() {
    pending = undefined;
    ended = true;
    if (reader) {
      void reader.cancel().catch(() => {});
      reader.releaseLock();
      reader = undefined;
    }
  }
  const ready = (async () => {
    const plain = () => fetch(url, { method: "GET", signal: controller.signal });
    let response;
    if (preferRange && expectedLength) {
      try {
        response = await fetch(url, {
          method: "GET",
          headers: { Range: `bytes=0-${expectedLength - 1}` },
          signal: controller.signal,
        });
      } catch (error) {
        if (controller.signal.aborted) throw error;
      }
      if (response && ![200, 206].includes(response.status)) {
        await response.body?.cancel();
        response = undefined;
      }
    }
    response ??= await plain();
    try {
      controller.signal.throwIfAborted();
      let range = null;
      if (response.status === 206 && preferRange && expectedLength) {
        const header = response.headers.get("Content-Range");
        const match = /^bytes 0-(\d+)\/(\d+)$/.exec(header);
        if (!match || Number(match[1]) !== expectedLength - 1 || Number(match[2]) !== expectedLength) {
          throw new Error(`Invalid Content-Range for ${url}.`);
        }
        range = expectedLength;
      } else if (response.status === 404 && optional) {
        await response.body?.cancel();
        ended = true;
        return false;
      } else if (response.status !== 200) {
        throw new Error(`Could not load ${url} (HTTP ${response.status}).`);
      }
      if (!response.body) throw new Error(`Missing response stream for ${url}.`);
      try {
        reader = response.body.getReader({ mode: "byob" });
      } catch {
        reader = response.body.getReader();
        byob = false;
      }
      return range;
    } catch (error) {
      await response.body?.cancel().catch(() => {});
      throw error;
    }
  })();
  return {
    ready,
    async next() {
      await ready;
      controller.signal.throwIfAborted();
      if (ended) return null;
      try {
        while (!pending) {
          const { done, value } = byob
            ? await reader.read(new Uint8Array(windowBytes))
            : await reader.read();
          controller.signal.throwIfAborted();
          if (done) {
            reader.releaseLock();
            reader = undefined;
            ended = true;
            if (expectedLength && delivered !== expectedLength) throw new Error(`Truncated stream for ${url}.`);
            return null;
          }
          if (!value.byteLength) continue;
          if (expectedLength && delivered + value.byteLength > expectedLength) {
            throw new Error(`Byte limit exceeded for ${url}.`);
          }
          pending = value;
          offset = 0;
        }
        const end = Math.min(offset + windowBytes, pending.byteLength);
        // A default reader owns the source chunk until its last slice is handed off. A bounded
        // copy also avoids sending a small view that retains a much larger backing buffer.
        const chunk = pending.buffer.byteLength <= windowBytes
          ? pending
          : pending.slice(offset, end);
        offset = end;
        if (end === pending.byteLength) pending = undefined;
        delivered += chunk.byteLength;
        return chunk;
      } catch (error) {
        close();
        throw error;
      }
    },
    cancel() {
      controller.abort();
      close();
    },
  };
}

async function collectStream(url, limit, optional = false) {
  const stream = openStream(url, WINDOW, 0, false, optional);
  const chunks = [];
  let length = 0;
  let block;
  let filled = 0;
  try {
    if (await stream.ready === false) return null;
    for (let chunk; (chunk = await stream.next()) !== null;) {
      if (length + chunk.byteLength > limit) throw new Error(`Byte limit exceeded for ${url}.`);
      for (let offset = 0; offset < chunk.byteLength;) {
        block ??= new Uint8Array(Math.min(WINDOW, limit - length));
        const copied = Math.min(block.byteLength - filled, chunk.byteLength - offset);
        block.set(chunk.subarray(offset, offset + copied), filled);
        offset += copied;
        filled += copied;
        length += copied;
        if (filled === block.byteLength) {
          chunks.push(block);
          block = undefined;
          filled = 0;
        }
      }
    }
    if (filled) chunks.push(block.subarray(0, filled));
    return { chunks, length };
  } finally {
    stream.cancel();
  }
}

async function readManifest(url, limit = MANIFEST_LIMIT, optional = false) {
  const collected = await collectStream(url, limit, optional);
  if (collected === null) return null;
  const { chunks, length } = collected;
  const bytes = new Uint8Array(length);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return bytes;
}

let boot;
let started = false;
const activeStreams = new Set();
try {
  if (!navigator.gpu) {
    throw new Error("WebGPU is unavailable. Use a browser with WebGPU and open the game over HTTPS or localhost.");
  }
  const bootModule = document.querySelector('meta[name="nara-boot-module"]')?.content;
  const manifestUrl = document.querySelector('meta[name="nara-asset-manifest"]')?.content ?? "./assets.manifest";
  setLoadingStatus("download", "Downloading WebAssembly…");
  const [gameModule, bootstrap, wasm] = await Promise.all([
    bootModule ? undefined : import("./game.js"),
    readManifest(manifestUrl).then((manifest) => ({
      manifest,
      canvasId: "nara-canvas",
      plugins: Object.create(null),
      loadPsoManifest(limit) {
        const url = new URL("pso_manifest.npso", new URL(manifestUrl, document.baseURI));
        return readManifest(url, limit, true);
      },
      openSegment(path, windowBytes, expectedLength) {
        const stream = openStream(`./${path}`, windowBytes, expectedLength, this.preferRange);
        const cancel = stream.cancel;
        stream.cancel = () => {
          activeStreams.delete(stream);
          cancel();
        };
        activeStreams.add(stream);
        return stream;
      },
    })),
    fetchFile("./game_bg.wasm"),
  ]);
  boot = bootstrap;
  globalThis.__nara_boot = boot;
  const hook = bootModule ? await import(bootModule) : undefined;
  if (typeof hook?.beforeInit === "function") await hook.beforeInit(boot);
  const game = gameModule ?? await import("./game.js");
  if (typeof game.nara_segmented_start !== "function") {
    throw new Error("The game must export nara_segmented_start for Web delivery.");
  }
  const wasmInstance = await game.default({ module_or_path: trackWasmProgress(wasm) });
  if (!startupFailed) {
    setLoadingStatus("init", "Initializing WebGPU…");
    await yieldToPaint();
  }
  if (!startupFailed) {
    await game.nara_segmented_start();
  }
  if (!startupFailed && typeof hook?.afterInit === "function") {
    await hook.afterInit({ ...boot, game, wasm: wasmInstance });
  }
  started = !startupFailed;
} catch (error) {
  globalThis.__nara_on_error(error);
} finally {
  if (boot) delete boot.manifest;
  if (!started) {
    for (const stream of activeStreams) stream.cancel();
    delete globalThis.__nara_boot;
  }
}
