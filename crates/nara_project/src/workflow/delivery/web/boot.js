const status = document.getElementById("nara-status");
let startupFailed = false;

globalThis.__nara_on_error = (error) => {
  startupFailed = true;
  if (status.dataset.state === "error") return;
  status.dataset.state = "error";
  status.setAttribute("role", "alert");
  status.hidden = false;
  status.textContent = error instanceof Error ? error.message : String(error);
};
globalThis.__nara_on_ready = () => {
  if (status.dataset.state !== "error") status.hidden = true;
};

window.addEventListener("error", (event) => {
  globalThis.__nara_on_error(event.error ?? event.message);
});
window.addEventListener("unhandledrejection", (event) => {
  globalThis.__nara_on_error(event.reason);
});

async function fetchFile(url) {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`Could not load ${url} (HTTP ${response.status}).`);
  }
  return response;
}

try {
  if (!navigator.gpu) {
    throw new Error("WebGPU is unavailable. Use a browser with WebGPU and open the game over HTTPS or localhost.");
  }
  const bootModule = document.querySelector('meta[name="nara-boot-module"]')?.content;
  const [gameModule, npak, wasm] = await Promise.all([
    bootModule ? undefined : import("./game.js"),
    fetchFile("./game.npak").then(async (file) => new Uint8Array(await file.arrayBuffer())),
    fetchFile("./game_bg.wasm"),
  ]);
  const boot = { npak, canvasId: "nara-canvas", plugins: Object.create(null) };
  globalThis.__nara_boot = boot;
  if (gameModule) {
    await gameModule.default({ module_or_path: wasm });
  } else {
    const hook = await import(bootModule);
    if (typeof hook?.beforeInit === "function") {
      await hook.beforeInit(boot);
    }
    const game = await import("./game.js");
    const wasmInstance = await game.default({ module_or_path: wasm });
    if (!startupFailed && typeof hook?.afterInit === "function") {
      await hook.afterInit({ ...boot, game, wasm: wasmInstance });
    }
  }
} catch (error) {
  globalThis.__nara_on_error(error);
}
