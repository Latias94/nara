const overlay = document.getElementById("nara-status");
const canvas = document.getElementById("nara-canvas");
canvas.addEventListener("pointerdown", () => canvas.focus({ preventScroll: true }));

function notify(state, message) {
  if (window.parent === window || window.location.origin === "null") return;
  try {
    window.parent.postMessage({ type: "nara-demo-status", state, message }, window.location.origin);
  } catch { /* The embedder may have navigated away. */ }
}

globalThis.__nara_on_error = (error) => {
  if (overlay.dataset.state === "error") return;
  overlay.dataset.state = "error";
  overlay.setAttribute("role", "alert");
  overlay.textContent = error instanceof Error ? error.message : String(error);
  overlay.hidden = false;
  notify("error", overlay.textContent);
};
globalThis.__nara_on_ready = () => {
  if (overlay.dataset.state === "error" || overlay.hidden) return;
  overlay.hidden = true;
  notify("ready", "");
};
window.addEventListener("error", (event) => globalThis.__nara_on_error(event.error ?? event.message));
window.addEventListener("unhandledrejection", (event) => globalThis.__nara_on_error(event.reason));

async function start() {
  if (!navigator.gpu) {
    throw new Error("WebGPU unavailable. Use a WebGPU-capable browser with hardware acceleration over HTTPS or localhost.");
  }
  const [game, wasm] = await Promise.all([import("./game.js"), fetch("./game_bg.wasm")]);
  if (!wasm.ok) throw new Error("Could not load game_bg.wasm (HTTP " + wasm.status + ").");
  await game.default({ module_or_path: wasm });
  if (typeof game.nara_example_start !== "function") {
    throw new Error("Missing nara_example_start. Rebuild the example for WebGPU.");
  }
  await game.nara_example_start();
  globalThis.__nara_on_ready();
}

start().catch(globalThis.__nara_on_error);
