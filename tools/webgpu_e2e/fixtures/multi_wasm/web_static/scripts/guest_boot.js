export async function beforeInit(boot) {
  const trace = globalThis.__nara_boot_trace = ["beforeInit:start"];
  const response = await fetch("./wasm/companion.wasm");
  if (!response.ok) throw new Error(`Companion Wasm returned HTTP ${response.status}`);
  const { instance } = await WebAssembly.instantiateStreaming(response);
  const { add, magic } = instance.exports;
  if (add(19, 23) !== 42 || magic() !== 0x4E415241) {
    throw new Error("Companion Wasm returned incorrect values");
  }
  boot.plugins.companion = instance;
  trace.push(`companion_wasm:${add(19, 23)}:${magic()}`);
  boot.preferRange = true;
  trace.push("beforeInit:done");
}

export async function afterInit(ctx) {
  if (ctx.plugins.companion !== globalThis.__nara_boot.plugins.companion ||
      ctx.plugins.companion.exports.magic() !== 0x4E415241 ||
      !ctx.wasm || typeof ctx.game?.nara_segmented_start !== "function") {
    throw new Error("afterInit did not receive the initialized game and companion Wasm");
  }
  globalThis.__nara_boot_trace.push("afterInit");
}
