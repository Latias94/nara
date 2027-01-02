import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";
import {
  BASELINE_FRAME, EXPOSURE_END_FRAME, LIGHT_STEP_FRAME, adapterEvidence, frameComplete, isExternalRequest,
  isTransientProfileRemovalError, launchOverrides, measureExposure, redactDiagnostics, sanitizeReport,
  verifyCameraHistory, verifyCloudHistory, verifyDefaultSandbox, verifySteadyEffects, verifyWave11,
  verifyWave11Allocations, verifyWave11Pixels, wave11FrameComplete,
  verifyFontPhase0, verifyFontPixels,
  WAVE11_BEFORE_FRAME, WAVE11_REBASE_FRAME, WAVE11_NEUTRAL_FRAME, WAVE11_FINAL_FRAME,
} from "./checks.mjs";
import { compare, fontPixels, measureStripeDisplacement } from "./pixels.mjs";
import { installTelemetry } from "./telemetry.mjs";

const wave11Limits = { maxSampledTexturesPerShaderStage: 16, maxSamplersPerShaderStage: 16,
  maxStorageBuffersPerShaderStage: 8, maxBindGroups: 4 };

function page(scenario = "first_game") {
  class GPUBuffer {
    constructor({ label, size, usage }) {
      this.label = label;
      this.size = size;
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
  class GPUQueue { submit(commands) { Array.from(commands); } }
  class GPUTexture {
    format = "rgba32float";
    bytes = new ArrayBuffer(16);
    constructor({ size = [1, 1, 1], mipLevelCount = 1, dimension = "2d" } = {}) {
      [this.width, this.height, this.depthOrArrayLayers = 1] = size;
      this.mipLevelCount = mipLevelCount;
      this.dimension = dimension;
    }
    createView() { return {}; }
  }
  class GPUCommandEncoder {
    constructor({ label } = {}) { this.label = label; }
    beginComputePass() { return new GPUComputePassEncoder(); }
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
    createTexture(descriptor) { return new GPUTexture(descriptor); }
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

test("font qualification requires actual throttling, two settled presentations and stable namespaces", async () => {
  const { GPUAdapter, GPUCanvasContext, api, __naraWebgpuTelemetry: font } = page("font_phase0");
  const device = await new GPUAdapter({ vendor: "test" }).requestDevice();
  const canvas = new GPUCanvasContext();
  canvas.configure({ device });
  api.fontBudget({ transfer: 1048576, decode: 100663296, resident: 134217728, staging: 16777216 });
  for (let frame = 0; frame < 3; frame++) {
    api.beginFrame(frame, 0);
    canvas.getCurrentTexture();
    const proof = device.createBuffer({ label: "nara_submission_proof", size: 4 });
    device.queue.submit([]);
    await proof.mapAsync(1);
    proof.getMappedRange();
    const panel = { locale: frame < 2 ? "ja-JP" : "zh-Hans", namespace: "1", revision: frame < 2 ? "2" : "3",
      face_signature: frame < 2 ? "Fira Sans" : "Inter Variable", glyphs: 12,
      draws: 2, rasters: 1, has_deferred_glyphs: false, pending: 0, pressure: "None" };
    api.fontPanel("screen", frame ? panel : { ...panel, has_deferred_glyphs: true, pending: 9, pressure: "WorkQuota" });
    api.fontPanel("world", { ...panel, namespace: "2" });
    api.presented(frame, frame, frame, frame, frame, false);
    api.submission(frame, frame, "complete");
    assert.equal(font.settled, frame !== 0);
    assert.equal(api.lastFrame, frame || 64);
  }
  const state = structuredClone(api.state);
  assert.equal(verifyFontPhase0(state, 1).initial_pending, 9);
  for (const mutate of [
    (s) => { s.gpu.frames[0].screen.pressure = "None"; },
    (s) => { s.gpu.frames[1].screen.revision = "3"; },
    (s) => { s.gpu.frames[2].world.namespace = "3"; },
    (s) => { s.gpu.frames[2].screen.revision = "2"; },
    (s) => { s.gpu.frames[2].world.face_signature = "Fira Sans"; },
    (s) => {
      for (const name of ["screen", "world"]) {
        s.gpu.frames[2][name] = { ...s.gpu.frames[1][name], locale: "zh-Hans" };
        s.font_phase0.face_signatures[name] = "Fira Sans";
      }
    },
    (s) => { s.gpu.frames[2].world.glyphs = 0; },
    (s) => { s.gpu.frames[2].screen.has_deferred_glyphs = true; },
    (s) => { s.gpu.frames[2].proofVerified = false; },
    (s) => { s.font_phase0.opfs_calls++; },
  ]) {
    const broken = structuredClone(state);
    mutate(broken);
    assert.throws(() => verifyFontPhase0(broken, 1));
  }
});

test("font pixels require multi-row strokes and a changed title on each panel", () => {
  const image = { width: 1280, height: 720, channels: 3, data: Buffer.alloc(1280 * 720 * 3) };
  const rect = (left, top, width, height, value = 255) => {
    for (let y = top; y < top + height; y++) {
      const i = (y * image.width + left) * 3;
      image.data.fill(value, i, i + width * 3);
    }
  };
  // Seven-row bitmap letters with stems, diagonals and crossbars.
  const letters = [
    ["10001", "11001", "11001", "10101", "10011", "10011", "10001"],
    ["01110", "10001", "10001", "11111", "10001", "10001", "10001"],
    ["11110", "10001", "10001", "11110", "10100", "10010", "10001"],
  ];
  const line = (left, top, scale) => {
    for (let n = 0; n < 9; n++) {
      letters[n % letters.length].forEach((row, y) => {
        for (let x = 0; x < row.length; x++) {
          if (row[x] === "1") rect(left + (n * 6 + x) * scale, top + y * scale, scale, scale);
        }
      });
    }
  };
  const panel = (left) => {
    line(left, 270, 3);
    line(left, 315, 5);
    line(left, 375, 4);
  };
  panel(150);
  assert.throws(() => verifyFontPixels(fontPixels(image)), /world/);
  panel(750);
  assert.throws(() => verifyFontPixels(fontPixels(image)), /keycap/);
  rect(190, 433, 10, 10);
  verifyFontPixels(fontPixels(image));
  const before = structuredClone(image);
  assert.throws(() => verifyFontPixels(fontPixels(image, before)), /screen unchanged title/);
  for (const left of [150, 750]) {
    rect(left, 315, 270, 35, 0);
    line(left, 315, 4);
    if (left === 150) assert.throws(() => verifyFontPixels(fontPixels(image, before)), /world unchanged title/);
  }
  verifyFontPixels(fontPixels(image, before));
  for (const [left, name] of [[150, "screen"], [750, "world"]]) {
    rect(left, 265, 270, 152, 0);
    for (let x = left; x < left + 160; x += 4) rect(x, 270, 1, 135);
    assert.throws(() => verifyFontPixels(fontPixels(image)), new RegExp(name));
    rect(left, 270, 160, 135);
    assert.throws(() => verifyFontPixels(fontPixels(image)), new RegExp(name));
    rect(left, 265, 270, 152, 0);
    panel(left);
  }
});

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
  for (const [offset, value] of [[0, 6], [4, 317], [20, 1], [24, 322], [28, 6]]) args.setUint32(offset, value, true);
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
      ...["cs_begin", "cs_rank_dead", "cs_prefix_dead", "cs_simulate"].map((entry) => [`${particleLabel}:${entry}`, [1]]),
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
  frames[EXPOSURE_END_FRAME].dispatchZ[`${particleLabel}:cs_simulate`] = [1, 1];
  assert.throws(() => verifySteadyEffects(gpu), /Expected one driver particle entry cs_simulate/);
  delete frames[EXPOSURE_END_FRAME].dispatchZ[`${particleLabel}:cs_simulate`];
  assert.throws(() => verifySteadyEffects(gpu), /Expected one driver particle entry cs_simulate/);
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

test("redacts DevTools ports on all loopback hosts and Windows and POSIX paths in stderr", () => {
  const windows = String.raw`Q:\Program Files\Browser\profile\trace.log`;
  const mac = ["", "Users", "test-user", "profile", "log.txt"].join("/");
  const linux = ["", "home", "test-user", "profile", "log.txt"].join("/");
  const fileUri = ["file:", "", "", "Q:", "profile", "file.log"].join("/");
  const stderr = `DevTools listening on ws://127.0.0.1:61512/devtools/browser/session\n` +
    "Seen ws://localhost:61513 and wss://[::1]:61514/devtools\n" +
    `Locked file "${windows}"\nSandbox (${mac})\nRead ${linux}\nRead ${fileUri}\nDevice lost`;
  assert.equal(redactDiagnostics(stderr), `DevTools listening on ws://127.0.0.1:<redacted>/devtools/browser/session\n` +
    "Seen ws://localhost:<redacted> and wss://[::1]:<redacted>/devtools\n" +
    'Locked file "<redacted-path>"\nSandbox (<redacted-path>)\nRead <redacted-path>\nRead <redacted-path>\nDevice lost');
});

test("report serialization redacts keys and values without dropping colliding allocation labels", () => {
  const source = { allocationLabels: { buffers: {
    [String.raw`Q:\profile\first`]: 1, [String.raw`Q:\profile\second`]: 2, "ws://localhost:61513": 3,
  } }, errors: [{ "wss://[::1]:61514": "ws://localhost:61513/devtools" }] };
  assert.deepEqual(JSON.parse(JSON.stringify(sanitizeReport(source))), {
    allocationLabels: { buffers: { "<redacted-path>": 1, "<redacted-path> (2)": 2, "ws://localhost:<redacted>": 3 } },
    errors: [{ "wss://[::1]:<redacted>": "ws://localhost:<redacted>/devtools" }],
  });
  assert.equal(source.allocationLabels.buffers["ws://localhost:61513"], 3);
});

test("profile removal retries descriptor exhaustion and existing transient errors only", () => {
  for (const code of ["EBUSY", "EPERM", "ENOTEMPTY", "EACCES", "EMFILE", "ENFILE"]) {
    assert.equal(isTransientProfileRemovalError(code), true, code);
  }
  for (const code of ["EINVAL", "ENOENT", undefined]) assert.equal(isTransientProfileRemovalError(code), false, code);
});

async function wave11Canvas() {
  const browser = page("wave11");
  const { GPUAdapter, GPUCanvasContext } = browser;
  const device = await new GPUAdapter({ vendor: "nvidia", architecture: "lovelace", isFallbackAdapter: false }).requestDevice();
  const canvas = new GPUCanvasContext();
  canvas.configure({ device });
  return { ...browser, canvas, device };
}

function drawTaa(device, encoder, input, previous, current, entryPoint = "fs_tier1") {
  const taa = encoder.beginRenderPass({ colorAttachments: [{ view: current }] });
  taa.setPipeline(device.createRenderPipeline({ fragment: { entryPoint } }));
  taa.setBindGroup(0, device.createBindGroup({ label: entryPoint, entries: [
    { binding: 2, resource: input }, { binding: 7, resource: previous },
  ] }));
  taa.draw(3);
}

function drawSkin(device, encoder, view) {
  const skin = encoder.beginRenderPass({ colorAttachments: [{ view }] });
  skin.setPipeline(device.createRenderPipeline({ vertex: { module: { label: "nara_skin_2d_vertex" } } }));
  skin.setBindGroup(1, device.createBindGroup({ label: "nara_skin_2d_palette",
    entries: [{ binding: 0, resource: { buffer: { size: 96 }, offset: 32 } }] }));
  skin.drawIndexed(42, 1);
  return skin;
}

function encodeWave11Work(device, encoder) {
  const compute = encoder.beginComputePass();
  compute.setPipeline(device.createComputePipeline({ label: "nara_gpu_particles_2d", compute: { entryPoint: "cs_advance" } }));
  compute.dispatchWorkgroups(8, 1, 1);
  const render = drawSkin(device, encoder, device.createTexture({}).createView());
  render.setPipeline({ label: "nara_sprite_tile" });
  render.drawIndirect(device.createBuffer({ label: "unrelated indirect", size: 32 }), 0);
}

test("Wave 11 credits only submitted encoders, even when another encoder was finished", async () => {
  const { api, device } = await wave11Canvas();
  api.beginFrame(0, 0);
  for (const finish of [false, true]) {
    const discarded = device.createCommandEncoder();
    encodeWave11Work(device, discarded);
    if (finish) discarded.finish();
  }
  const { gpu } = api.state;
  const frame = gpu.frames[0];
  assert.equal(frame.wave11.draws.skin2d, undefined);
  assert.equal(frame.dispatchZ["nara_gpu_particles_2d:cs_advance"], undefined);
  assert.equal(frame.indirect.nara_sprite_tile, undefined);
  const encoder = device.createCommandEncoder();
  encodeWave11Work(device, encoder);
  const command = encoder.finish();
  device.queue.submit((function* () { yield command; })());
  assert.equal(frame.wave11.draws.skin2d, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(frame.dispatchZ)), { "nara_gpu_particles_2d:cs_advance": [[8, 1, 1]] });
  assert.equal(frame.indirect.nara_sprite_tile, 1);
});

test("Wave 11 ignores non-canvas queues and foreign-device command buffers", async () => {
  const { api, device, GPUAdapter, GPUCanvasContext } = await wave11Canvas();
  const other = await new GPUAdapter({ isFallbackAdapter: false }).requestDevice();
  const otherCanvas = new GPUCanvasContext("other");
  otherCanvas.configure({ device: other });
  api.beginFrame(0, 0);
  const deviceEncoder = device.createCommandEncoder();
  const otherEncoder = other.createCommandEncoder();
  encodeWave11Work(device, deviceEncoder);
  encodeWave11Work(other, otherEncoder);
  const deviceCommand = deviceEncoder.finish();
  const otherCommand = otherEncoder.finish();
  other.queue.submit([otherCommand, deviceCommand]);
  device.queue.submit([otherCommand]);
  const { gpu } = api.state;
  const frame = gpu.frames[0];
  assert.deepEqual(Object.keys(frame.wave11.draws), []);
  assert.deepEqual(Object.keys(frame.dispatchZ), []);
  assert.deepEqual(Object.keys(frame.indirect), []);
  assert.deepEqual(Object.keys(gpu.indirect), []);
  device.queue.submit([deviceCommand]);
  assert.equal(frame.wave11.draws.skin2d, 1);
});

test("Wave 11 collects presented scene, GPU draws, disjoint light uploads and actual 2D indirect args", async () => {
  const { canvas, device, GPUBufferUsage, api } = await wave11Canvas();
  const scene = device.createTexture({ label: "gallery texture" });
  const history = device.createTexture({ size: [1, 1, 2] });
  const csm = device.createTexture({ size: [1, 1, 3] });
  const intermediate = device.createBuffer({ label: "pooled", size: 516 });
  const indirect = device.createBuffer({ label: "nara_gpu_particles_2d_indirect", size: 32, usage: GPUBufferUsage.INDIRECT });
  assert.ok(indirect.usage & GPUBufferUsage.COPY_SRC, "The readback must have legal copy-source usage");
  const data = new DataView(indirect.bytes);
  data.setUint32(0, 6, true);
  const fogPipeline = device.createRenderPipeline({ label: "froxel lighting" });
  const historyLayer = (layer) => history.createView({ dimension: "2d", baseArrayLayer: layer });
  const sceneView = scene.createView();
  for (const frame of [0, 1]) {
    api.beginFrame(frame, 0);
    canvas.getCurrentTexture();
    const encoder = device.createCommandEncoder({ label: "nara_frame" });
    const upload = device.createBuffer({ label: "nara_frame_upload", size: 516 });
    const mapped = new DataView(upload.getMappedRange());
    mapped.setFloat32(32, 2.5, true);
    mapped.setUint32(60, 1, true);
    mapped.setFloat32(76, 0.8, true);
    mapped.setUint32(120, 16, true);
    mapped.setUint32(124, 16, true);
    mapped.setFloat32(160 + 32, 61.0, true);
    mapped.setUint32(160 + 44, 1, true);
    mapped.setUint32(160 + 52, 1, true);
    mapped.setFloat32(320 + 36, 4.0, true);
    mapped.setUint32(320 + 44, 3, true);
    const clusterWords = [2, 4, 1, 2, 2, 5, 0, 1, 3]; // Light table followed by a probe table.
    clusterWords.forEach((value, word) => mapped.setUint32(480 + 4 * word, value, true));
    upload.unmap();
    encoder.copyBufferToBuffer(upload, 0, intermediate, 0, 480);
    encoder.copyBufferToBuffer(upload, 480, intermediate, 480, clusterWords.length * 4);
    const fog = encoder.beginRenderPass({ colorAttachments: [{ view: {} }] });
    fog.setPipeline(fogPipeline);
    fog.setBindGroup(0, device.createBindGroup({ label: "nara_3d_pbr_view", entries: [
      { binding: 1, resource: { buffer: intermediate, offset: 0, size: 480 } },
      { binding: 13, resource: { buffer: intermediate, offset: 480 } },
      { binding: 4, resource: {} }, { binding: 15, resource: {} },
    ] }));
    fog.draw(3, 1);
    drawTaa(device, encoder, sceneView, frame ? historyLayer(frame - 1) : sceneView, historyLayer(frame));
    const glass = encoder.beginRenderPass({ label: "nara_3d_transparent", colorAttachments: [{ view: sceneView }] });
    glass.setPipeline(device.createRenderPipeline({ label: "nara_3d_pbr" }));
    glass.setBindGroup(3, device.createBindGroup({ label: "nara_3d_material_custom",
      layout: { label: "nara_3d_stock_scene_color" }, entries: [{ binding: 2, resource: {} }] }));
    glass.drawIndexed(96, 1);
    const motion = encoder.beginRenderPass({ label: "nara_3d_motion_vectors", colorAttachments: [{ view: {} }] });
    motion.setPipeline(device.createRenderPipeline({ label: "nara_3d_pbr" }));
    motion.drawIndexed(72, 19);
    for (const baseArrayLayer of [0, 1, 2]) {
      const view = csm.createView({ dimension: "2d", baseArrayLayer });
      encoder.beginRenderPass({ label: "nara_3d_shadow_cascade", colorAttachments: [], depthStencilAttachment: { view } });
    }
    const targetEncoder = device.createCommandEncoder();
    const skin = drawSkin(device, targetEncoder, sceneView);
    skin.setPipeline({ label: "nara_sprite_tile" });
    data.setUint32(4, 100 + frame, true);
    skin.drawIndirect(indirect, 0);
    api.wave11View(frame, frame === 0, [10_000, 3, 11], [10_000, 3, 11], [], [], [0, -1 / 6], [0, -1 / 6], true);
    api.wave11Scene("3d.velocity,nara.reconstruct", 2, 24, 0n, 0n, 0n, [0, 0, 0], [0, 0, 0], 1.55, [0, 0, 0, 1]);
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
  assert.deepEqual(gpu.allocations, { buffers: 4, textures: 3, submissionProofBuffers: 2, readbackBuffers: 1 });
  assert.equal(second.taa.previous, first.taa.current);
  assert.equal(second.skinJoints, 2);
  assert.equal(second.draws.transmission, 1);
  assert.equal(second.draws.motionVectors, 1);
  assert.equal(second.csmLayers, 3);
  assert.equal(second.lighting.clusterWords, 9);
  assert.deepEqual(second.lighting.clusteredKinds, [1, 3]);
  assert.deepEqual(second.lighting.records.map(({ kind }) => kind), [0, 1, 3]);
  assert.deepEqual(second.lighting.records[0].cookieExtent, [16, 16]);
  assert.deepEqual(second.particleOutput, { vertices: 6, live: 101 });
  assert.equal(second.scene.origin.generation, 0);
  assert.ok(gpu.frames.every(wave11FrameComplete));
});

test("Wave 11 rejects TAA aliasing through distinct views of the same subresource", async () => {
  const { api, device } = await wave11Canvas();
  const texture = device.createTexture({ size: [4, 4, 2], mipLevelCount: 2 });
  const view = (baseMipLevel, baseArrayLayer) => texture.createView({ dimension: "2d", baseMipLevel, baseArrayLayer });
  const previous = view(1, 1);
  const input = texture.createView({ dimension: "2d", baseMipLevel: 1, baseArrayLayer: 1,
    mipLevelCount: 1, arrayLayerCount: 1 });
  assert.notEqual(previous, input);
  api.beginFrame(0, 0);
  const encoder = device.createCommandEncoder();
  drawTaa(device, encoder, input, previous, view(0, 1), "fs_tier0");
  device.queue.submit([encoder.finish()]);
  const { taa } = api.state.gpu.frames[0].wave11;
  assert.equal(taa.input, taa.previous);
  assert.notEqual(taa.previous, taa.current);
  const gpu = wave11Run();
  gpu.frames[WAVE11_BEFORE_FRAME].wave11.taa.current = taa.previous;
  gpu.frames[WAVE11_REBASE_FRAME].wave11.taa = taa;
  assert.throws(() => verifyWave11(gpu), /did not read the preceding history texture/);
});

test("Wave 11 rejects repeated CSM depth layers across submitted command buffers", async () => {
  const { api, device } = await wave11Canvas();
  const texture = device.createTexture({ size: [4, 4, 3] });
  api.beginFrame(0, 0);
  const commands = [0, 1, 0].map((baseArrayLayer) => {
    const encoder = device.createCommandEncoder();
    const view = texture.createView({ dimension: "2d", baseArrayLayer });
    encoder.beginRenderPass({ label: "nara_3d_shadow_cascade", colorAttachments: [], depthStencilAttachment: { view } });
    return encoder.finish();
  });
  device.queue.submit(commands);
  const { csmLayers } = api.state.gpu.frames[0].wave11;
  assert.equal(csmLayers, 2);
  const gpu = wave11Run();
  gpu.frames[WAVE11_REBASE_FRAME].wave11.csmLayers = csmLayers;
  assert.throws(() => verifyWave11(gpu), /Expected three distinct directional shadow cascades/);
});

const froxelStages = ["froxel injection", "froxel lighting", "froxel integration", "froxel composite"];

test("Wave 11 records froxel order from submitted commands, not encoder creation order", async () => {
  const { api, device } = await wave11Canvas();
  api.beginFrame(0, 0);
  const commands = [...froxelStages].reverse().map((label) => {
    const encoder = device.createCommandEncoder();
    if (label === "froxel injection" || label === "froxel integration") {
      const pass = encoder.beginComputePass();
      pass.setPipeline(device.createComputePipeline({ label, compute: { module: { label } } }));
      pass.dispatchWorkgroups(...(label === "froxel injection" ? [16, 12, 12] : [8, 6, 1]));
    } else {
      const pass = encoder.beginRenderPass({ colorAttachments: [] });
      pass.setPipeline(device.createRenderPipeline({ label }));
      pass.draw(3);
    }
    return encoder.finish();
  });
  device.queue.submit(commands.reverse());
  const { wave11, dispatchZ } = JSON.parse(JSON.stringify(api.state.gpu.frames[0]));
  assert.deepEqual(wave11.froxelStages, froxelStages);
  assert.deepEqual(dispatchZ, { "froxel injection": [[16, 12, 12]], "froxel integration": [[8, 6, 1]] });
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
          "3d.scene_color_mips", "nara.3d.ssr", "nara.reconstruct", "nara.2d.sprites"],
        spinner: [Math.min(frame, 32), 0, 0, 1], origin: { generation, offset: shift, delta: shift },
        engineAllocations: { buffers: 0, textures: 0 }, ior: frame === WAVE11_NEUTRAL_FRAME ? 1 : 1.55 },
        view: { index: frame, reset: !frame, eye, prevEye: eye, clip: Array(16).fill(frame % 8),
          prevClip: Array(16).fill(Math.max(0, frame - 1) % 8), csm: true,
          jitter: jitters[frame % 8], prevJitter: jitters[Math.max(0, frame - 1) % 8] },
        taa: { input: 800, previous: frame % 2 + 1, current: (frame + 1) % 2 + 1 },
        draws: { motionVectors: 1, fs_ssr: 1, reconstruct: 1, fs_sharpen: 1, csm: 9,
          froxelLighting: 1, froxelComposite: 1, transmission: 1, skin2d: 1 },
        froxelStages: [...froxelStages],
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
    [(record) => { record.wave11.csmLayers = 2; }, /Expected three distinct directional shadow cascades/],
    [(record) => { record.wave11.froxelStages.splice(1, 2, "froxel integration", "froxel lighting"); }, /Froxel stages out of order/],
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
});

test("Wave 11 requires nonempty browser command-line evidence", () => {
  const overrides = launchOverrides({});
  for (const missing of [undefined, null, "", " \t "]) {
    assert.throws(() => verifyDefaultSandbox(overrides, missing), /Missing browser command line/);
  }
  assert.doesNotThrow(() => verifyDefaultSandbox(overrides, "edge --headless=new"));
});

test("Wave 11 detects any new GPU allocations during the final queue drain", () => {
  const gpu = wave11Run();
  assert.doesNotThrow(() => verifyWave11(gpu));
  for (const kind of Object.keys(gpu.allocations)) {
    gpu.allocations[kind] += 1;
    assert.throws(() => verifyWave11Allocations(gpu), /allocated resources after the final frame/, kind);
    gpu.allocations[kind] -= 1;
  }
  assert.doesNotThrow(() => verifyWave11Allocations(gpu));
});

test("Wave 11 rejects sandbox bypass, disabled GPU compositing and explicit software rendering", () => {
  for (const flag of ["--no-sandbox", "--disable-gpu-sandbox", "--ignore-gpu-blocklist", "--enable-unsafe-webgpu",
    "--disable-seccomp-filter-sandbox", "--disable-gpu-compositing", "--use-gl=swiftshader", "--use-angle=swiftshader",
    '--use-gl="swiftshader"']) {
    assert.throws(() => verifyDefaultSandbox(launchOverrides({}), `edge --headless=new "${flag}"`), /prohibited/, flag);
  }
});

test("a top-only pixel crop compares the remaining rows", () => {
  const image = (colors) => ({ width: 1, height: colors.length, channels: 3, data: Buffer.from(colors.flat()) });
  const before = image([[255, 255, 255], [30, 30, 30], [60, 60, 60]]);
  const after = image([[0, 0, 0], [60, 60, 60], [60, 60, 60]]);
  assert.equal(compare(after, before, 0, 0, 1, 1).meanAbsoluteRgb, 15);
});

test("the fixture safely polls readback with missing or partial telemetry state", async () => {
  const source = await readFile(new URL("./fixtures/common/src/canvas.rs", import.meta.url), "utf8");
  const inlineJs = source.match(/inline_js = r#"([\s\S]+?)"#/)[1].replace(/^export /gm, "");
  const requested = (api) => runInNewContext(`${inlineJs}\nframe_requested(7)`, { __nara_e2e: api });
  for (const api of [undefined, {}, { state: {} }, { state: { gpu: {} } }]) assert.ok(requested(api));
  assert.ok(!requested({ state: { gpu: { readbackPending: true } } }));
  assert.ok(!requested({ lastFrame: 6 }));
});

function stripes(pattern) {
  const colors = { W: [210, 130, 30], C: [30, 130, 210], ".": [90, 90, 90] };
  return { width: pattern.length, height: 8, channels: 3,
    data: Buffer.from([...pattern.repeat(8)].flatMap((stripe) => colors[stripe])) };
}

function refractionMetrics(neutral, final) {
  return { ...compare(final, neutral, 0, 0, neutral.width),
    ...measureStripeDisplacement(neutral, final, 0, 0, neutral.width, neutral.height) };
}

function wave11Pixels() {
  const pattern = "....WWWWCCCC...WWWCCCCCCC....WWWW......CCC.......WWCCC........";
  const neutral = stripes(pattern), shifted = stripes(`...${pattern.slice(0, -3)}`);
  const same = compare(neutral, neutral, 0, 0, neutral.width);
  const moved = compare(shifted, neutral, 0, 0, neutral.width);
  const refraction = refractionMetrics(neutral, shifted);
  assert.equal(refraction.shiftPixels, 3);
  return { rebase: same, fullCanvasRebase: same, refraction, outsideCrystal: same,
    ribbonMotion: moved, ribbonPixels: 2000, particleMotion: moved, particlePixels: 1000 };
}

test("Wave 11 pixel checks accept a spatial shift and reject a rebase flash or frozen skinning", () => {
  const visible = wave11Pixels(), same = visible.rebase;
  assert.doesNotThrow(() => verifyWave11Pixels(visible));
  assert.throws(() => verifyWave11Pixels({ ...visible, rebase: visible.ribbonMotion }), /rebase visibly changed/);
  assert.throws(() => verifyWave11Pixels({ ...visible, rebase: { ...same, signedLuma: 0.6 } }), /rebase visibly changed/);
  assert.throws(() => verifyWave11Pixels({ ...visible, refraction: same }), /crystal did not shift/);
  assert.throws(() => verifyWave11Pixels({ ...visible, ribbonMotion: same }), /Missing visible live 2D skinning/);
});

test("refraction rejects an in-place color swap even when periodic stripes correlate at a nonzero shift", () => {
  const neutral = stripes("WWWWCCCC".repeat(8));
  const swapped = refractionMetrics(neutral, stripes("CCCCWWWW".repeat(8)));
  assert.equal(swapped.warmCoolSwapRatio, 1);
  assert.ok(Math.abs(swapped.shiftPixels) >= 2 && swapped.shiftedCorrelation > 0.99);
  assert.equal(swapped.footprintDelta, 0);
  const visible = wave11Pixels();
  assert.throws(() => verifyWave11Pixels({ ...visible, refraction: swapped }), /crystal did not shift/);
  const flat = refractionMetrics(neutral, stripes("W".repeat(neutral.width)));
  assert.equal(flat.final.cool, 0);
  assert.throws(() => verifyWave11Pixels({ ...visible, refraction: flat }), /crystal did not shift/);
});

test("Wave 11 rejects frozen 2D particles even with a moving ribbon and visible particles", () => {
  const visible = wave11Pixels();
  assert.throws(() => verifyWave11Pixels({ ...visible, particleMotion: visible.rebase }), /Missing visible 2D particle motion/);
});

test("DW5 counts partial progress once and splits audible PCM across 1920 underrun frames", async () => {
  const source = await readFile(new URL("../../crates/nara_audio/src/backend/worklet.js", import.meta.url), "utf8");
  for (const gap of [0, 1920]) {
    let sink, Processor;
    class MessagePort {
      addEventListener(_, callback) { this.receive = (data) => callback({ data }); }
      postMessage(message, transfer) { sink.port.onmessage({ data: structuredClone(message, { transfer }) }); }
    }
    class AudioWorkletNode {
      port = new MessagePort();
      context = { sampleRate: 48000 };
      addEventListener() {}
    }
    const sandbox = { addEventListener() {}, AudioWorkletNode, MessagePort, Float32Array };
    runInNewContext("(" + installTelemetry.toString() + ")('dw5_wt')", sandbox);
    const { audio } = sandbox.__nara_e2e.state;
    const { port } = new sandbox.AudioWorkletNode({}, "nara-pcm-sink");
    class AudioWorkletProcessor {
      port = { postMessage: (message, transfer) => port.receive(structuredClone(message, { transfer })) };
    }
    runInNewContext(source, { Float32Array, AudioWorkletProcessor,
      registerProcessor(_, implementation) { Processor = implementation; } });
    sink = new Processor({ processorOptions: [2, 2048, 0] });
    const submit = (sequence, offset) => {
      const pcm = new Float32Array(2048).fill(0.5);
      port.postMessage([sequence, pcm, offset], [pcm.buffer]);
    };
    const render = (frames) => {
      for (let i = 0; i < frames; i += 128) sink.process([], [[new Float32Array(128), new Float32Array(128)]]);
    };
    submit(0, 128);
    render(256);
    assert.equal(audio.audibleFrames, 256);
    render(640);
    assert.equal(audio.audibleFrames, 896);
    render(gap);
    submit(1, 0);
    render(1024);
    assert.equal(audio.underrunFrames, gap);
    assert.equal(audio.outputFrames, 1920 + gap);
    assert.equal(audio.audibleFrames, 1920);
    assert.equal(audio.bursts, gap ? 2 : 1);
    assert.equal(audio.audibleChunks, 2);
    assert.equal(sandbox.__nara_e2e.state.errors.length, 0);
  }
});
