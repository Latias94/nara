const status = document.getElementById("nara-status");

globalThis.__nara_on_error = (error) => {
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
  const [{ default: init }, npak, wasm] = await Promise.all([
    import("./game.js"),
    fetchFile("./game.npak").then(async (file) => new Uint8Array(await file.arrayBuffer())),
    fetchFile("./game_bg.wasm"),
  ]);
  globalThis.__nara_boot = { npak, canvasId: "nara-canvas" };
  await init({ module_or_path: wasm });
} catch (error) {
  globalThis.__nara_on_error(error);
}
