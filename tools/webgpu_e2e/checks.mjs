import assert from "node:assert/strict";

export const BASELINE_FRAME = 64;
export const GRADED_FRAME = 65;
export const LIGHT_STEP_FRAME = 66;
export const EXPOSURE_END_FRAME = 100;
const CUT_FRAME = 30;

export function launchOverrides(env) {
  const diagnostics = env.NARA_WEBGPU_DIAGNOSTIC_FLAGS === "1";
  return {
    browserSandbox: env.NARA_WEBGPU_NO_SANDBOX !== "1",
    gpuSandboxDisabled: diagnostics || env.NARA_WEBGPU_DISABLE_GPU_SANDBOX === "1",
    ignoreGpuBlocklist: diagnostics || env.NARA_WEBGPU_IGNORE_GPU_BLOCKLIST === "1",
    enableUnsafeWebGpu: diagnostics || env.NARA_WEBGPU_UNSAFE === "1",
  };
}

export function isExternalRequest(url, origin) {
  if (!/^https?:/i.test(url)) return false;
  try { return new URL(url).origin !== origin; }
  catch { return true; }
}

export function redactDiagnostics(text) {
  return text
    .replace(/(wss?:\/\/127\.0\.0\.1:)\d+(?=\/|\b)/gi, "$1<redacted>")
    .replace(/(?<![\w])(?:file:\/\/\/?)?(?:[A-Za-z]:[\\/]|\/(?:Users|home)\/)[^\r\n"'<>()[\]]*/g, "<redacted-path>");
}

export function adapterEvidence(adapter, expected) {
  const modelFields = [adapter.device, adapter.description].filter(Boolean);
  const includes = (field) => field?.toLowerCase().includes(expected.toLowerCase());
  const matched = expected && [...modelFields, adapter.vendor, adapter.architecture].some(includes);
  let status = "not-requested";
  if (expected) status = matched ? "matched" : modelFields.length ? "mismatch" : "model-redacted";
  return { adapterModelVerified: Boolean(expected && modelFields.some(includes)),
    adapterExpectation: { expected: expected ?? null, status } };
}

export function frameComplete(record) {
  return record?.proofVerified === true && record.engine?.status === "complete" &&
    record.engine.serial === record.presentation?.serial && record.exposure && record.particleOutput;
}

function sameMatrix(a, b) {
  return a?.length === 16 && b?.length === 16 && a.every((value, index) => Math.abs(value - b[index]) <= 1e-5);
}

export function verifyCameraHistory(frames) {
  const resets = [[], []];
  for (const [index, { views }] of frames.entries()) {
    assert.equal(views.length, 2, `Expected two camera samples on frame ${index}`);
    for (const side of [0, 1]) {
      const sample = views[side];
      const reset = index === 0 || (index === CUT_FRAME && side === 0);
      assert.equal(sample?.frame, index, `Temporal frame index for view ${side}`);
      assert.equal(sample.reset, reset, `Unexpected camera reset on frame ${index}, view ${side}`);
      assert.ok(sample.wind && (index >= LIGHT_STEP_FRAME || sample.shadow), `Missing lighting inputs on frame ${index}, view ${side}`);
      const lastViews = frames[index - 1]?.views;
      const ownPrevious = lastViews?.[side].worldToClip;
      const otherPrevious = lastViews?.[1 - side].worldToClip;
      assert.ok(sameMatrix(sample.prevWorldToClip, reset ? sample.worldToClip : ownPrevious),
        `Previous camera matrix did not follow view ${side} on frame ${index}`);
      assert.ok(!sameMatrix(sample.worldToClip, views[1 - side].worldToClip), `Identical camera poses on frame ${index}`);
      if (index > 0) {
        assert.ok(!sameMatrix(sample.prevWorldToClip, otherPrevious), `View ${side} used the other camera on frame ${index}`);
        assert.equal(sameMatrix(sample.worldToClip, ownPrevious), index > BASELINE_FRAME,
          `Unexpected camera motion on frame ${index}, view ${side}`);
      }
      if (reset) resets[side].push(index);
    }
  }
  return { frames: frames.length, rafTicks: new Set(frames.map(({ raf }) => raf)).size, resets };
}

export function verifyCloudHistory(frames, halfWidth) {
  let lastViews;
  const validFrames = [0, 0];
  for (const [index, frame] of frames.entries()) {
    assert.equal(frame.clouds.length, 2, `Expected two cloud reprojection dispatches on frame ${index}`);
    const views = [0, halfWidth].map((x) => frame.clouds.find(({ viewportX }) => viewportX === x));
    assert.ok(views.every(Boolean), `Missing cloud resolve viewport on frame ${index}`);
    assert.equal(new Set(views.flatMap(({ current, geometry }) => [current, geometry])).size, 4,
      `Split views shared writable cloud history on frame ${index}`);
    for (const [side, history] of views.entries()) {
      const label = `frame ${index}, view ${side}`;
      const reset = index === 0 || (index === CUT_FRAME && side === 0);
      assert.equal(history.frame, index, `Cloud temporal index for ${label}`);
      assert.equal(history.historyValid, Number(!reset), `Cloud history validity for ${label}`);
      assert.ok(history.historyWeight > 0 && history.historyWeight <= 1, `Cloud history blend for ${label}`);
      assert.notEqual(history.current, history.previous, `Cloud color aliases for ${label}`);
      if (reset) {
        assert.equal(history.previous, history.raw, `Cloud color reset for ${label}`);
        assert.equal(history.previousGeometry, history.geometry, `Cloud geometry reset for ${label}`);
      } else {
        validFrames[side] += 1;
        assert.equal(history.previous, lastViews[side].current, `Cloud color did not follow its own view on ${label}`);
        assert.equal(history.previousGeometry, lastViews[side].geometry, `Cloud geometry did not follow its own view on ${label}`);
        assert.notEqual(history.previous, lastViews[1 - side].current, `Cloud color read the other view on ${label}`);
        assert.notEqual(history.previousGeometry, lastViews[1 - side].geometry, `Cloud geometry read the other view on ${label}`);
        assert.notEqual(history.geometry, history.previousGeometry, `Cloud geometry aliases for ${label}`);
      }
    }
    lastViews = views;
  }
  const pairedFrames = [CUT_FRAME, 50];
  for (const index of pairedFrames) {
    assert.equal(frames[index].raf, frames[index - 1].raf, `Expected back-to-back frames ${index - 1} and ${index}`);
    assert.equal(frames[index].pendingBefore, 1, `Expected a pending engine ticket at frame ${index}`);
  }
  return { frames: frames.length, validFrames, overlappingFrames: frames.filter(({ pendingBefore }) => pendingBefore > 0).length,
    pairedFrames };
}

export function verifySteadyEffects(gpu) {
  const label = "nara_gpu_particles_3d";
  const particleEntries = ["cs_begin", "cs_rank_dead", "cs_prefix_dead", "cs_simulate"];
  const oceanEntries = ["evolve_spectrum", "ifft_rows", "ifft_cols", "pack_ocean_maps"];
  for (const name of ["build_histogram", "adapt_exposure", "project_atmospheric_sky", "generate_noise",
    "project_shadow", "raymarch", "update_foam"]) {
    assert.ok(gpu.compute[name]?.dispatches > 0, `No compute dispatch for ${name}`);
  }
  assert.equal(gpu.compute.init_h0?.maxZ, 3, "Expected three initial ocean cascades");
  assert.ok(gpu.indirect.nara_foliage3d > 0, "No foliage indirect draw");
  const steady = gpu.frames.slice(8).filter(({ frame }) => frame !== GRADED_FRAME);
  for (const { frame, dispatchZ, indirect, emitter, particleOutput, presentation } of steady) {
    for (const entry of particleEntries) {
      assert.ok(dispatchZ[`${label}:${entry}`]?.length >= 2, `Missing particle entry ${entry} on frame ${frame}`);
    }
    for (const entry of oceanEntries) {
      const extents = dispatchZ[`${entry}:${entry}`];
      assert.ok(extents?.length && extents.every((z) => z === 3), `Expected three cascades for ${entry} on frame ${frame}`);
    }
    assert.ok(indirect[label] >= 2, `Missing particle indirect draw on frame ${frame}`);
    assert.ok(emitter?.enabled && emitter.rate > 0 && emitter.capacity > 0 && emitter.current > 0,
      `Inactive particle emitter on frame ${frame}`);
    assert.ok(particleOutput?.vertices === 6 && particleOutput.live > 0 && particleOutput.live <= emitter.capacity &&
      particleOutput.virtualFrame === presentation.virtualFrame && particleOutput.emitted === emitter.total &&
      particleOutput.spawned > 0 && particleOutput.spawned === emitter.current,
    `Unexpected GPU particle indirect args on frame ${frame}: ${JSON.stringify(particleOutput)}`);
  }
  return { frames: steady.length, minLive: Math.min(...steady.map(({ particleOutput }) => particleOutput.live)),
    maxLive: Math.max(...steady.map(({ particleOutput }) => particleOutput.live)) };
}

export function measureExposure(frames) {
  const points = [BASELINE_FRAME, LIGHT_STEP_FRAME, EXPOSURE_END_FRAME];
  const [day, step, night] = points.map((index) => frames[index]);
  assert.ok(Math.abs(day.light.hours - 16.1) < 0.001 && day.light.sunElevation > 0 &&
    step.light.hours === 22 && step.light.sunElevation < 0 && night.light.hours === step.light.hours,
  "Expected the programmed daylight to night luminance step");
  for (const record of [day, step, night]) {
    assert.equal(record.exposure.length, 2, `Expected two exposure texels on frame ${record.frame}`);
    assert.ok(record.exposure.every(({ ev, multiplier }) => Number.isFinite(ev) && Number.isFinite(multiplier) && multiplier > 0),
      `Invalid exposure on frame ${record.frame}`);
  }
  const views = [0, 1].map((side) => ({
    day: day.exposure[side], firstNight: step.exposure[side], night: night.exposure[side],
    deltaEv: night.exposure[side].ev - day.exposure[side].ev,
    adaptationDeltaEv: night.exposure[side].ev - step.exposure[side].ev,
  }));
  return { samples: points.map((index) => ({ frame: index, ...frames[index].light })), views };
}
