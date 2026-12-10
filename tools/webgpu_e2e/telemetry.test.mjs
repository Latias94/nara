import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";
import {
  BASELINE_FRAME, EXPOSURE_END_FRAME, LIGHT_STEP_FRAME, adapterEvidence, frameComplete, isExternalRequest,
  launchOverrides, measureExposure, redactDiagnostics, verifyCameraHistory, verifyCloudHistory, verifyDefaultSandbox,
  verifySteadyEffects, verifyWave11, verifyWave11Pixels, wave11FrameComplete,
  WAVE11_BEFORE_FRAME, WAVE11_REBASE_FRAME, WAVE11_NEUTRAL_FRAME, WAVE11_FINAL_FRAME,
} from "./checks.mjs";
import { compare } from "./pixels.mjs";
import { installTelemetry } from "./telemetry.mjs";

const wave11Limits = { maxSampledTexturesPerShaderStage: 16, maxSamplersPerShaderStage: 16,
  maxStorageBuffersPerShaderStage: 8, maxBindGroups: 4 };

function page(scenario = "first_game") {
  class GPUBuffer {
    constructor({ label, size, usage }) {
      this.label = label;
      this.usage = usage;
      this.bytes = new ArrayBuffer(size);
      this.reads = 0;
    }
    async mapAsync() {}
    getMappedRange() {
      this.reads += 1;
      return this.bytes;
    }
    unmap() {}
    destroy() {}
  }
  class GPUQueue { submit() {} }
  class GPUTexture {
    width = 1;
    height = 1;
    format = "rgba32float";
    bytes = new ArrayBuffer(16);
    createView() { return {}; }
  }
  class GPUCommandEncoder {
    constructor({ label } = {}) { this.label = label; }
    beginRenderPass() { return new GPURenderPassEncoder(); }
    copyBufferToBuffer(source, from, destination, to, size) {
      new Uint8Array(destination.bytes, to, size).set(new Uint8Array(source.bytes, from, size));
    }
    copyTextureToBuffer({ texture }, { buffer, offset }) {
      new Uint8Array(buffer.bytes, offset, 16).set(new Uint8Array(texture.bytes));
    }
    finish() { return {}; }
  }
  class GPURenderPassEncoder {
    setPipeline() {}
    setBindGroup() {}
    draw() {}
    drawIndexed() {}
    drawIndirect() {}
  }
  class GPUComputePassEncoder {
    setPipeline() {}
    setBindGroup() {}
    dispatchWorkgroups() {}
  }
  class GPUDevice {
    limits = Object.create(wave11Limits);
    queue = new GPUQueue();
    lost = new Promise(() => {});
    addEventListener() {}
    createBuffer(descriptor) { return new GPUBuffer(descriptor); }
    createTexture() { return new GPUTexture(); }
    createBindGroup() { return {}; }
    createCommandEncoder(descriptor) { return new GPUCommandEncoder(descriptor); }
    createComputePipeline({ label }) { return { label }; }
    async createComputePipelineAsync({ label }) { return { label }; }
    createRenderPipeline({ label }) { return { label }; }
  }
  class GPUAdapter {
    limits = {};
    constructor(info) { this.info = info; }
    async requestDevice() { return new GPUDevice(); }
  }
  class GPUCanvasContext {
    constructor(id = "nara-canvas") { this.canvas = { id }; }
    configure() {}
    getCurrentTexture() { return { width: 1280, height: 720 }; }
  }
  const browser = { GPUAdapter, GPUDevice, GPUCanvasContext, GPUQueue, GPUBuffer, GPUTexture,
    GPUCommandEncoder, GPUComputePassEncoder, GPURenderPassEncoder, GPUMapMode: { READ: 1 },
    GPUBufferUsage: { MAP_READ: 1, COPY_SRC: 4, COPY_DST: 8, INDIRECT: 256 }, performance, addEventListener() {} };
  runInNewContext(`(${installTelemetry.toString()})(${JSON.stringify(scenario)}, 64)`, browser);
  return { ...browser, api: browser.__nara_e2e };
}

async function submitProof(marker) {
  const { GPUAdapter, GPUCanvasContext, api } = page();
  const device = await new GPUAdapter({ vendor: "test", isFallbackAdapter: false }).requestDevice();
  const canvas = new GPUCanvasContext();
  canvas.configure({ device });
  canvas.getCurrentTexture();
  const proof = device.createBuffer({ label: "nara_submission_proof", size: 4 });
  const initial = proof.getMappedRange(0, 4);
  new Uint8Array(initial).fill(1);
  proof.unmap();
  device.queue.submit([]);
  new Uint8Array(proof.bytes).set(marker);
  await proof.mapAsync(1);
  assert.equal(api.state.gpu.submitted, 1);
  assert.equal(api.state.gpu.completed, 0, "mapAsync alone is not submission evidence");
  assert.equal(proof.reads, 1, "telemetry never reads a mapped range on its own");
  assert.equal(proof.getMappedRange(0, 4), proof.bytes, "wgpu receives the original ArrayBuffer");
  assert.equal(proof.reads, 2);
  return api.state;
}

test("a resolved proof map with any non-zero marker byte fails without counting completion", async () => {
  for (const index of [0, 1, 2, 3]) {
    const marker = new Uint8Array(4);
    marker[index] = 1;
    const { gpu, errors } = await submitProof(marker);
    assert.equal(gpu.completed, 0);
    assert.equal(errors.length, 1);
    assert.equal(errors[0].source, "frame proof");
    assert.equal(errors[0].message, "non-zero proof marker");
  }
});

test("wgpu's read of a zero proof marker counts one completion", async () => {
  const { gpu, errors } = await submitProof([0, 0, 0, 0]);
  assert.equal(gpu.completed, 1);
  assert.equal(errors.length, 0);
});

test("binds the canvas to the adapter that created its configured device", async () => {
  const { GPUAdapter, GPUCanvasContext, api } = page();
  const actual = { vendor: "gpu maker", architecture: "architecture", device: "gpu-id",
    description: "Main adapter", isFallbackAdapter: false };
  const device = await new GPUAdapter(actual).requestDevice();
  const other = await new GPUAdapter({ description: "Second adapter", isFallbackAdapter: true }).requestDevice();
  new GPUCanvasContext().configure({ device });
  new GPUCanvasContext("other").configure({ device: other });
  assert.equal(api.state.gpu.adapters.length, 2);
  assert.equal(api.state.gpu.canvasAdapter.device, actual.device);
  assert.equal(api.state.gpu.canvasAdapter.isFallbackAdapter, false);
  assert.equal(adapterEvidence(api.state.gpu.canvasAdapter, "MAIN ADAPTER").adapterModelVerified, true);
  assert.equal(adapterEvidence(api.state.gpu.canvasAdapter, "Second adapter").adapterExpectation.status, "mismatch");
});

test("redacted canvas adapter info does not verify an expected model", () => {
  const adapter = { vendor: "nvidia", architecture: "ada", device: "", description: "" };
  assert.deepEqual(adapterEvidence(adapter, "RTX 4090"), { adapterModelVerified: false,
    adapterExpectation: { expected: "RTX 4090", status: "model-redacted" } });
  assert.deepEqual(adapterEvidence(adapter, "NVIDIA"), { adapterModelVerified: false,
    adapterExpectation: { expected: "NVIDIA", status: "matched" } });
});

test("tracks sync and async compute pipelines by entry point and per-frame dispatch size", async () => {
  const { GPUDevice, GPUComputePassEncoder, api } = page("waves_10b_10e");
  const device = new GPUDevice();
  const descriptor = (label, entryPoint) => ({ label, compute: { entryPoint } });
  const label = "nara_gpu_particles_3d";
  const begin = device.createComputePipeline(descriptor(label, "cs_begin"));
  const simulate = await device.createComputePipelineAsync(descriptor(label, "cs_simulate"));
  const ocean = device.createComputePipeline(descriptor("ifft_rows", "ifft_rows"));
  const pass = new GPUComputePassEncoder();
  api.beginFrame(0, 0);
  pass.setPipeline(begin);
  pass.dispatchWorkgroups(1, 1);
  pass.setPipeline(simulate);
  pass.dispatchWorkgroups(64, 1, 1);
  pass.setPipeline(ocean);
  pass.dispatchWorkgroups(256, 1, 3);
  const { gpu } = api.state;
  assert.equal(gpu.compute[label].dispatches, 2);
  assert.equal(gpu.computeEntries[`${label}:cs_begin`].dispatches, 1);
  assert.equal(gpu.computeEntries[`${label}:cs_simulate`].dispatches, 1);
  assert.equal(gpu.frames[0].dispatchZ["ifft_rows:ifft_rows"][0], 3);
});

test("reads the cloud resolve parameters through the encoded upload copies", () => {
  const { GPUDevice, GPUCommandEncoder, GPUComputePassEncoder, api } = page("waves_10b_10e");
  const device = new GPUDevice();
  api.beginFrame(0, 0);
  const size = 560;
  const staging = device.createBuffer({ label: "nara_frame_upload", size });
  // Frame-ring reuse can give the intermediate buffer another feature's label.
  const upload = device.createBuffer({ label: "pooled", size });
  const uniform = device.createBuffer({ label: "nara_volumetric_clouds", size });
  const bytes = new DataView(staging.getMappedRange());
  bytes.setFloat32(128, 640, true);
  bytes.setFloat32(324, 0.875, true);
  bytes.setUint32(336, 50, true);
  bytes.setUint32(340, 1, true);
  staging.unmap();
  const encoder = new GPUCommandEncoder();
  encoder.copyBufferToBuffer(staging, 0, upload, 0, size);
  encoder.copyBufferToBuffer(upload, 0, uniform, 0, size);
  const group = device.createBindGroup({ label: "nara_volumetric_clouds",
    entries: [{ binding: 0, resource: { buffer: uniform } }, ...[2, 3, 7, 8, 9].map((binding) => ({ binding, resource: {} }))] });
  const pass = new GPUComputePassEncoder();
  pass.setPipeline(device.createComputePipeline({ label: "resolve_history", compute: { entryPoint: "resolve_history" } }));
  pass.setBindGroup(0, group);
  pass.dispatchWorkgroups(80, 90, 1);
  const [sample] = api.state.gpu.frames[0].clouds;
  assert.equal(sample.viewportX, 640);
  assert.equal(sample.frame, 50);
  assert.equal(sample.historyValid, 1);
  assert.equal(sample.historyWeight, 0.875);
  assert.notEqual(sample.current, sample.previous);
  assert.equal(api.state.errors.length, 0);
});

test("decodes exposure texels and the live args from the particle buffer used in the submitted draw", async () => {
  const { GPUAdapter, GPUTexture, GPUComputePassEncoder, GPURenderPassEncoder, GPUCanvasContext, GPUBufferUsage, api } = page("waves_10b_10e");
  const device = await new GPUAdapter({ isFallbackAdapter: false }).requestDevice();
  const canvas = new GPUCanvasContext();
  canvas.configure({ device });
  api.beginFrame(0, 0);
  canvas.getCurrentTexture();
  const encoder = device.createCommandEncoder({ label: "nara_frame" });
  const compute = new GPUComputePassEncoder();
  compute.setPipeline(device.createComputePipeline({ label: "adapt_exposure", compute: { entryPoint: "adapt_exposure" } }));
  for (const ev of [2, -1]) {
    const texel = new GPUTexture();
    const bytes = new DataView(texel.bytes);
    bytes.setFloat32(0, 2 ** -ev, true);
    bytes.setFloat32(4, ev, true);
    const group = device.createBindGroup({ label: "nara_auto_exposure", entries: [{ binding: 4, resource: texel.createView() }] });
    compute.setBindGroup(0, group);
    compute.dispatchWorkgroups(1, 1, 1);
  }
  const indirect = device.createBuffer({ label: "nara_gpu_particles_3d", size: 48, usage: GPUBufferUsage.INDIRECT });
  assert.ok(indirect.usage & GPUBufferUsage.COPY_SRC);
  const args = new DataView(indirect.bytes);
  for (const [offset, value] of [[0, 6], [4, 317], [16, 1], [20, 322], [24, 6]]) args.setUint32(offset, value, true);
  const draw = new GPURenderPassEncoder();
  draw.setPipeline({ label: "nara_gpu_particles_3d" });
  draw.drawIndirect(indirect, 0);
  const proof = device.createBuffer({ label: "nara_submission_proof", size: 4 });
  device.queue.submit([encoder.finish()]);
  api.presented(0, 1n, 1n, 11n, 42n, false);
  await proof.mapAsync(1);
  proof.getMappedRange(0, 4);
  api.submission(0, 42n, "complete");
  await setImmediate();
  const { gpu, errors } = api.state;
  assert.equal(errors.length, 0);
  assert.equal(gpu.engineCompleted, 1);
  assert.ok(frameComplete(gpu.frames[0]));
  const { exposure, particleOutput } = JSON.parse(JSON.stringify(gpu.frames[0]));
  assert.deepEqual(exposure, [{ multiplier: 0.25, ev: 2 }, { multiplier: 2, ev: -1 }]);
  assert.deepEqual(particleOutput, { vertices: 6, live: 317, virtualFrame: 1, emitted: 322, spawned: 6 });
});

test("a screenshot frame needs its own presented, verified engine ticket", () => {
  const frame = { proofVerified: true, exposure: [], particleOutput: {}, presentation: { serial: "42" },
    engine: { serial: "42", status: "complete" } };
  assert.ok(frameComplete(frame));
  assert.ok(!frameComplete({ ...frame, engine: { ...frame.engine, serial: "41" } }));
  assert.ok(!frameComplete({ ...frame, engine: { ...frame.engine, status: "cancelled" } }));
  assert.ok(!frameComplete({ ...frame, proofVerified: false }));
});

test("camera verification rejects swapped previous poses and an unintended right cut", () => {
  const matrix = (side, frame) => Array(16).fill(200 * side + frame);
  const frames = Array.from({ length: 65 }, (_, frame) => ({ raf: frame, views: [0, 1].map((side) => {
    const reset = frame === 0 || (frame === 30 && side === 0);
    return { frame, reset, shadow: true, wind: true, worldToClip: matrix(side, frame),
      prevWorldToClip: matrix(side, reset ? frame : frame - 1) };
  }) }));
  assert.deepEqual(verifyCameraHistory(frames).resets, [[0, 30], [0]]);
  frames[30].views[1].reset = true;
  assert.throws(() => verifyCameraHistory(frames), /Unexpected camera reset/);
  frames[30].views[1].reset = false;
  frames[50].views[0].prevWorldToClip = frames[49].views[1].worldToClip;
  assert.throws(() => verifyCameraHistory(frames), /Previous camera matrix/);
});

test("cloud verification rejects a bypassed blend and cross-view texture reads during overlap", () => {
  const ids = (frame, side) => {
    const base = 1000 * side + 3 * frame;
    return { raw: base, current: base + 1, geometry: base + 2 };
  };
  const paired = [30, 50];
  const frames = Array.from({ length: 65 }, (_, frame) => ({ raf: frame - Number(paired.includes(frame)),
    pendingBefore: Number(paired.includes(frame)), clouds: [0, 1].map((side) => {
      const current = ids(frame, side), previous = ids(frame - 1, side);
      const reset = frame === 0 || (frame === 30 && side === 0);
      return { ...current, frame, viewportX: side * 640, historyValid: Number(!reset), historyWeight: 0.88,
        previous: reset ? current.raw : previous.current, previousGeometry: reset ? current.geometry : previous.geometry };
    }) }));
  assert.deepEqual(verifyCloudHistory(frames, 640).validFrames, [63, 64]);
  frames[50].clouds[0].historyValid = 0;
  assert.throws(() => verifyCloudHistory(frames, 640), /Cloud history validity/);
  frames[50].clouds[0].historyValid = 1;
  frames[50].clouds[0].historyWeight = 0;
  assert.throws(() => verifyCloudHistory(frames, 640), /Cloud history blend/);
  frames[50].clouds[0].historyWeight = 0.88;
  frames[50].clouds[0].previousGeometry = frames[49].clouds[1].geometry;
  assert.throws(() => verifyCloudHistory(frames, 640), /Cloud geometry did not follow its own view/);
});

test("steady effects reject a missing particle dispatch or ocean cascade after the lighting step", () => {
  const particleLabel = "nara_gpu_particles_3d";
  const compute = Object.fromEntries(["build_histogram", "adapt_exposure", "project_atmospheric_sky", "generate_noise",
    "project_shadow", "raymarch", "update_foam"].map((label) => [label, { dispatches: 1 }]));
  compute.init_h0 = { maxZ: 3 };
  const frames = Array.from({ length: EXPOSURE_END_FRAME + 1 }, (_, frame) => ({
    frame,
    dispatchZ: Object.fromEntries([
      ...["cs_begin", "cs_rank_dead", "cs_prefix_dead", "cs_simulate"].map((entry) => [`${particleLabel}:${entry}`, [1, 1]]),
      ...["evolve_spectrum", "ifft_rows", "ifft_cols", "pack_ocean_maps"].map((entry) => [`${entry}:${entry}`, [3]]),
    ]),
    indirect: { [particleLabel]: 2 },
    emitter: { enabled: true, rate: 360, capacity: 4096, current: 6, total: 300 + frame * 6 },
    particleOutput: { vertices: 6, live: 200, virtualFrame: frame + 1, spawned: 6, emitted: 300 + frame * 6 },
    presentation: { virtualFrame: frame + 1 },
  }));
  const gpu = { compute, frames, indirect: { nara_foliage3d: 2 } };
  assert.equal(verifySteadyEffects(gpu).minLive, 200);
  frames[EXPOSURE_END_FRAME].dispatchZ["ifft_cols:ifft_cols"] = [1];
  assert.throws(() => verifySteadyEffects(gpu), /Expected three cascades for ifft_cols/);
  frames[EXPOSURE_END_FRAME].dispatchZ["ifft_cols:ifft_cols"] = [3];
  delete frames[EXPOSURE_END_FRAME].dispatchZ[`${particleLabel}:cs_simulate`];
  assert.throws(() => verifySteadyEffects(gpu), /Missing particle entry cs_simulate/);
});

test("reports the individual EV and gain changes after the programmed luminance step", () => {
  const frames = [];
  for (const [frame, hours, sunElevation, evs] of [
    [BASELINE_FRAME, 16.1, 0.4, [2, 3]],
    [LIGHT_STEP_FRAME, 22, -0.7, [1.75, 2.75]],
    [EXPOSURE_END_FRAME, 22, -0.7, [1, 1.5]],
  ]) {
    frames[frame] = { frame, light: { hours, sunElevation }, exposure: evs.map((ev) => ({ ev, multiplier: 2 ** -ev })) };
  }
  const { views } = measureExposure(frames);
  assert.deepEqual(views.map(({ deltaEv, adaptationDeltaEv }) => [deltaEv, adaptationDeltaEv]), [[-1, -0.75], [-1.5, -1.25]]);
  frames[EXPOSURE_END_FRAME].exposure[0].ev = NaN;
  assert.throws(() => measureExposure(frames), /Invalid exposure/);
});

test("keeps browser and GPU launch overrides off by default and independent when opted in", () => {
  const defaults = { browserSandbox: true, gpuSandboxDisabled: false, ignoreGpuBlocklist: false, enableUnsafeWebGpu: false };
  assert.deepEqual(launchOverrides({}), defaults);
  const switches = {
    NARA_WEBGPU_NO_SANDBOX: "browserSandbox", NARA_WEBGPU_DISABLE_GPU_SANDBOX: "gpuSandboxDisabled",
    NARA_WEBGPU_IGNORE_GPU_BLOCKLIST: "ignoreGpuBlocklist", NARA_WEBGPU_UNSAFE: "enableUnsafeWebGpu",
  };
  for (const [variable, key] of Object.entries(switches)) {
    assert.deepEqual(launchOverrides({ [variable]: "1" }), { ...defaults, [key]: !defaults[key] });
    assert.deepEqual(launchOverrides({ [variable]: "0" }), defaults);
  }
  assert.deepEqual(launchOverrides({ NARA_WEBGPU_DIAGNOSTIC_FLAGS: "1" }),
    { browserSandbox: true, gpuSandboxDisabled: true, ignoreGpuBlocklist: true, enableUnsafeWebGpu: true });
});

test("allows HTTP(S) requests to the fixture origin, blob and data, but no WebSockets", () => {
  const origin = "http://127.0.0.1:54321";
  for (const allowed of [`${origin}/index.html`, `blob:${origin}/worklet`, "data:text/javascript,void%200"]) {
    assert.equal(isExternalRequest(allowed, origin), false, allowed);
  }
  for (const rejected of ["https://example.invalid/asset", "http://127.0.0.1:54322/asset",
    `${origin}@example.invalid/asset`, "https://127.0.0.1:54321/asset", "http://localhost:54321/asset",
    "wss://example.invalid/socket"]) {
    assert.equal(isExternalRequest(rejected, origin), true, rejected);
  }
});

test("redacts DevTools ports and Windows and POSIX paths in stderr", () => {
  const windows = String.raw`Q:\Program Files\Browser\profile\trace.log`;
  const mac = ["", "Users", "test-user", "profile", "log.txt"].join("/");
  const linux = ["", "home", "test-user", "profile", "log.txt"].join("/");
  const fileUri = ["file:", "", "", "Q:", "profile", "file.log"].join("/");
  const stderr = `DevTools listening on ws://127.0.0.1:61512/devtools/browser/session\n` +
    `Locked file "${windows}"\nSandbox (${mac})\nRead ${linux}\nRead ${fileUri}\nDevice lost`;
  assert.equal(redactDiagnostics(stderr), `DevTools listening on ws://127.0.0.1:<redacted>/devtools/browser/session\n` +
    'Locked file "<redacted-path>"\nSandbox (<redacted-path>)\nRead <redacted-path>\nRead <redacted-path>\nDevice lost');
});

test("Wave 11 collects presented scene, GPU draws, bound light data and actual 2D indirect args", async () => {
  const { GPUAdapter, GPUCanvasContext, GPUBufferUsage, api } = page("wave11");
  const device = await new GPUAdapter({ vendor: "nvidia", architecture: "lovelace", isFallbackAdapter: false }).requestDevice();
  const canvas = new GPUCanvasContext();
  canvas.configure({ device });
  device.createTexture({ label: "gallery texture" });
  const intermediate = device.createBuffer({ label: "pooled", size: 448 });
  const indirect = device.createBuffer({ label: "nara_gpu_particles_2d_indirect", size: 32, usage: GPUBufferUsage.INDIRECT });
  assert.ok(indirect.usage & GPUBufferUsage.COPY_SRC, "The readback must have legal copy-source usage");
  const data = new DataView(indirect.bytes);
  data.setUint32(0, 6, true);
  const taaPipeline = device.createRenderPipeline({ fragment: { entryPoint: "fs_taa" } });
  const fogPipeline = device.createRenderPipeline({ label: "froxel lighting" });
  const skinPipeline = device.createRenderPipeline({ vertex: { module: { label: "nara_skin_2d_vertex" } } });
  const scene = {}, history = [{}, {}];
  for (const frame of [0, 1]) {
    api.beginFrame(frame, 0);
    canvas.getCurrentTexture();
    const encoder = device.createCommandEncoder({ label: "nara_frame" });
    const upload = device.createBuffer({ label: "nara_frame_upload", size: 448 });
    const mapped = new DataView(upload.getMappedRange());
    mapped.setFloat32(32, 2.5, true);
    mapped.setUint32(60, 1, true);
    mapped.setFloat32(76, 0.8, true);
    mapped.setUint32(120, 16, true);
    mapped.setUint32(124, 16, true);
    mapped.setFloat32(144 + 32, 61.0, true);
    mapped.setUint32(144 + 44, 1, true);
    mapped.setUint32(144 + 52, 1, true);
    mapped.setFloat32(288 + 36, 4.0, true);
    mapped.setUint32(288 + 44, 3, true);
    [2, 4, 1, 2].forEach((value, word) => mapped.setUint32(432 + 4 * word, value, true));
    upload.unmap();
    encoder.copyBufferToBuffer(upload, 0, intermediate, 0, 448);
    const fog = encoder.beginRenderPass({ colorAttachments: [{ view: {} }] });
    fog.setPipeline(fogPipeline);
    fog.setBindGroup(0, device.createBindGroup({ label: "nara_3d_view", entries: [
      { binding: 1, resource: { buffer: intermediate, offset: 0, size: 432 } },
      { binding: 13, resource: { buffer: intermediate, offset: 432, size: 16 } },
      { binding: 4, resource: {} }, { binding: 15, resource: {} },
    ] }));
    fog.draw(3, 1);
    const taa = encoder.beginRenderPass({ colorAttachments: [{ view: history[frame] }] });
    taa.setPipeline(taaPipeline);
    taa.setBindGroup(0, device.createBindGroup({ label: "nara_camera_post", entries: [
      { binding: 1, resource: scene }, { binding: 5, resource: history[frame - 1] ?? scene },
    ] }));
    taa.draw(3);
    const glass = encoder.beginRenderPass({ label: "nara_3d_transparent", colorAttachments: [{ view: scene }] });
    glass.setPipeline(device.createRenderPipeline({ label: "nara_3d_pbr" }));
    glass.setBindGroup(3, device.createBindGroup({ label: "nara_3d_material_custom",
      layout: { label: "nara_3d_stock_scene_color" }, entries: [{ binding: 2, resource: {} }] }));
    glass.drawIndexed(96, 1);
    const motion = encoder.beginRenderPass({ label: "nara_3d_motion_vectors", colorAttachments: [{ view: {} }] });
    motion.setPipeline(device.createRenderPipeline({ label: "nara_3d_pbr" }));
    motion.drawIndexed(72, 19);
    for (const view of [{}, {}, {}]) {
      encoder.beginRenderPass({ label: "nara_3d_shadow_cascade", colorAttachments: [], depthStencilAttachment: { view } });
    }
    const targetEncoder = device.createCommandEncoder();
    const skin = targetEncoder.beginRenderPass({ colorAttachments: [{ view: scene }] });
    skin.setPipeline(skinPipeline);
    skin.setBindGroup(1, device.createBindGroup({ label: "nara_skin_2d_palette",
      entries: [{ binding: 0, resource: { buffer: { size: 64 } } }] }));
    skin.drawIndexed(42, 1);
    skin.setPipeline({ label: "nara_sprite_tile" });
    data.setUint32(4, 100 + frame, true);
    skin.drawIndirect(indirect, 0);
    api.wave11View(frame, frame === 0, [10_000, 3, 11], [10_000, 3, 11], [], [], [0, -1 / 6], [0, -1 / 6], true);
    api.wave11Scene("3d.velocity,nara.3d.taa", 2, 24, 0n, 0n, 0n, [0, 0, 0], [0, 0, 0], 1.55, [0, 0, 0, 1]);
    const proof = device.createBuffer({ label: "nara_submission_proof", size: 4 });
    device.queue.submit([targetEncoder.finish(), encoder.finish()]);
    api.presented(frame, 1n, 1n, 11n, 42n, false);
    api.submission(frame, 42n, "complete");
    assert.ok(!wave11FrameComplete(api.state.gpu.frames[frame]));
    await proof.mapAsync(1);
    proof.getMappedRange(0, 4);
    await setImmediate();
    assert.equal(api.state.gpu.readbackPending, false);
  }
  const { gpu, errors } = JSON.parse(JSON.stringify(api.state));
  const [first, second] = gpu.frames.map(({ wave11 }) => wave11);
  assert.deepEqual(errors, []);
  assert.deepEqual(gpu.deviceLimits, wave11Limits);
  assert.deepEqual(gpu.allocations, { buffers: 4, textures: 1, submissionProofBuffers: 2, readbackBuffers: 1 });
  assert.equal(second.taa.previous, first.taa.current);
  assert.equal(second.skinJoints, 2);
  assert.equal(second.draws.transmission, 1);
  assert.equal(second.draws.motionVectors, 1);
  assert.equal(second.csmLayers, 3);
  assert.equal(second.lighting.clusterWords, 4);
  assert.deepEqual(second.lighting.clusteredKinds, [1, 3]);
  assert.deepEqual(second.lighting.records.map(({ kind }) => kind), [0, 1, 3]);
  assert.deepEqual(second.lighting.records[0].cookieExtent, [16, 16]);
  assert.deepEqual(second.particleOutput, { vertices: 6, live: 101 });
  assert.equal(second.scene.origin.generation, 0);
  assert.ok(gpu.frames.every(wave11FrameComplete));
});

function wave11Run() {
  const jitters = [[0, -1 / 6], [-0.25, 1 / 6], [0.25, -7 / 18], [-0.375, -1 / 18],
    [0.125, 5 / 18], [-0.125, -5 / 18], [0.375, 1 / 18], [-0.4375, 7 / 18]];
  const frames = Array.from({ length: WAVE11_FINAL_FRAME + 1 }, (_, frame) => {
    const generation = Number(frame >= WAVE11_REBASE_FRAME), serial = String(frame + 1);
    const eye = [10_000 * (1 - generation), 3.4, 11.5];
    const shift = [10_000 * generation, 0, 0];
    return { frame, raf: frame + 1, proofVerified: true, engine: { status: "complete", serial },
      presentation: { frame, tick: frame + 1, virtualFrame: frame + 1, stamp: serial, serial },
      dispatchZ: { "froxel injection": [[16, 12, 12]], "froxel integration": [[8, 6, 1]],
        "nara_gpu_particles_2d:cs_advance": [[8, 1, 1]], "nara_gpu_particles_2d:cs_plan": [[1, 1, 1]],
        "nara_gpu_particles_2d:cs_compact": [[8, 1, 1]] },
      indirect: { nara_sprite_tile: 1 },
      wave11: {
        scene: { views: 2, instances: 42, passes: ["3d.velocity", "3d.csm", "3d.opaque_composite",
          "3d.scene_color_mips", "nara.3d.ssr", "nara.3d.taa", "nara.2d.sprites"],
        spinner: [Math.min(frame, 32), 0, 0, 1], origin: { generation, offset: shift, delta: shift },
        engineAllocations: { buffers: 0, textures: 0 }, ior: frame === WAVE11_NEUTRAL_FRAME ? 1 : 1.55 },
        view: { index: frame, reset: !frame, eye, prevEye: eye, clip: Array(16).fill(frame % 8),
          prevClip: Array(16).fill(Math.max(0, frame - 1) % 8), csm: true,
          jitter: jitters[frame % 8], prevJitter: jitters[Math.max(0, frame - 1) % 8] },
        taa: { input: 800, previous: frame % 2 + 1, current: (frame + 1) % 2 + 1 },
        draws: { motionVectors: 1, fs_ssr: 1, fs_taa: 1, fs_sharpen: 1, csm: 9,
          froxelLighting: 1, froxelComposite: 1, transmission: 1, skin2d: 1 },
        csmLayers: 3,
        lighting: { clusterWords: 83, clusteredKinds: [1, 3], shadow: true, cookieAtlas: true, records: [
          { kind: 0, cookieIntensity: 0.8, cookieLayer: 1, cookieExtent: [16, 16], radiance: [3, 3, 3] },
          { kind: 1, shadowTile: 1, radiance: [2, 8, 21] }, { kind: 3, radiance: [6, 3, 1] },
        ] },
        allocations: { buffers: 4, textures: 2, submissionProofBuffers: frame + 1, readbackBuffers: 1 },
        instancedDraws: [{ indices: 72, instances: 22 }],
        localFogBytes: 96, skinJoints: 2, particleOutput: { vertices: 6, live: 100 + frame },
      },
    };
  });
  return { frames, submitted: frames.length, completed: frames.length, engineCompleted: frames.length,
    engineFailed: 0, deviceLimits: { ...wave11Limits }, allocations: { ...frames.at(-1).wave11.allocations } };
}

test("Wave 11 qualifies a 10 km shift, separate live frames, steady allocation counts and draw receipts", () => {
  const report = verifyWave11(wave11Run());
  assert.equal(report.schemaVersion, 1);
  assert.equal(report.frames, 97);
  assert.equal(report.steadyFrames, 65);
  assert.equal(report.csmLayers, 3);
  assert.deepEqual(report.allocations, {
    renderBuffers: 0, textures: 0, submissionProofBuffers: 65, readbackBuffers: 0, totalBuffers: 65,
  });
  assert.deepEqual(report.particles2d, { minLive: 132, maxLive: 196 });
  assert.equal(report.rebase.beforeFrame, WAVE11_BEFORE_FRAME);
  assert.equal(report.rebase.afterFrame, WAVE11_REBASE_FRAME);
  assert.equal(report.rebase.meters, 10_000);
  assert.equal(report.rebase.historyReset, false);
});

test("Wave 11 rejects false positives for rebase, history, effects, allocations and hardware policy", () => {
  for (const [mutate, expected] of [
    [(record) => { record.engine.serial = "wrong"; }, /Missing Wave 11 frame/],
    [(record) => { record.wave11.scene.origin.generation = 0; }, /Unexpected origin generation/],
    [(record) => { record.wave11.view.reset = true; }, /Unexpected camera history reset/],
    [(record) => { record.wave11.view.prevClip = record.wave11.view.clip; }, /dropped the previous jittered camera matrix/],
    [(record) => { record.wave11.taa.previous = record.wave11.taa.input; }, /did not read the preceding history texture/],
    [(record) => { record.wave11.scene.engineAllocations.buffers = 1; }, /Nara allocated GPU resources/],
    [(record) => { record.wave11.allocations.textures += 1; }, /WebGPU allocated textures/],
    [(record) => { record.wave11.csmLayers = 2; }, /Expected three encoded directional shadow cascades/],
    [(record) => { record.wave11.lighting.records.pop(); }, /Missing clustered, shadowed or cookie lighting/],
    [(record) => { record.wave11.instancedDraws.length = 0; }, /No MultiMesh3d pillar batch/],
    [(record) => { record.wave11.skinJoints = 0; }, /Missing two-joint GPU skin palette/],
    [(record) => { record.dispatchZ["nara_gpu_particles_2d:cs_compact"] = [[1, 1, 1]]; }, /Wrong nara_gpu_particles_2d:cs_compact/],
    [(record) => { record.wave11.particleOutput.live = 0; }, /Invalid live GPU particle args/],
  ]) {
    const gpu = wave11Run();
    mutate(gpu.frames[WAVE11_REBASE_FRAME]);
    assert.throws(() => verifyWave11(gpu), expected);
  }
  const gpu = wave11Run();
  gpu.deviceLimits.maxStorageBuffersPerShaderStage = 16;
  assert.throws(() => verifyWave11(gpu), /WebGPU core binding budget/);
  const shiftedControl = wave11Run();
  shiftedControl.frames[WAVE11_NEUTRAL_FRAME].wave11.view.eye[0] += 1;
  assert.throws(() => verifyWave11(shiftedControl), /moved during the refraction control/);
  assert.doesNotThrow(() => verifyDefaultSandbox(launchOverrides({})));
  assert.throws(() => verifyDefaultSandbox(launchOverrides({ NARA_WEBGPU_UNSAFE: "1" })), /requires default browser sandbox/);
  assert.throws(() => verifyDefaultSandbox(launchOverrides({}), "edge --headless=new --disable-gpu-sandbox"), /prohibited/);
});

test("Wave 11 pixel checks reject a flash, color displacement, absent refraction or a static 2D panel", () => {
  const image = (...rows) => ({ width: 1, height: rows.length, channels: 3, data: Buffer.from(rows.flat()) });
  const warm = [210, 130, 30], cool = [30, 130, 210];
  const control = image(warm, warm);
  const same = compare(control, control, 0, 0, 1);
  const moved = compare(image(cool, warm), control, 0, 0, 1, 0, 1);
  assert.equal(moved.warmCoolSwapRatio, 1);
  assert.equal(moved.outlierRatio, 1);
  const visible = { rebase: same, fullCanvasRebase: same, refraction: moved, outsideCrystal: same,
    ribbonMotion: moved, ribbonPixels: 2000, particlePixels: 1000 };
  assert.doesNotThrow(() => verifyWave11Pixels(visible));
  assert.throws(() => verifyWave11Pixels({ ...visible, rebase: moved }), /rebase visibly changed/);
  assert.throws(() => verifyWave11Pixels({ ...visible, rebase: { ...same, signedLuma: 0.6 } }), /rebase visibly changed/);
  assert.throws(() => verifyWave11Pixels({ ...visible, refraction: same }), /crystal did not shift/);
  assert.throws(() => verifyWave11Pixels({ ...visible, ribbonMotion: same }), /Missing visible live 2D/);
});
