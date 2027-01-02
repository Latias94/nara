import assert from "node:assert/strict";

export const BASELINE_FRAME = 64;
export const GRADED_FRAME = 65;
export const LIGHT_STEP_FRAME = 66;
export const EXPOSURE_END_FRAME = 100;
export const WAVE11_BEFORE_FRAME = 47;
export const WAVE11_REBASE_FRAME = 48;
export const WAVE11_NEUTRAL_FRAME = 72;
export const WAVE11_FINAL_FRAME = 96;
export const WAVE11_REPORT_VERSION = 1;
export const FONT_FRAME_LIMIT = 144;
const WAVE11_STEADY_START = 32;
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

export function isExternalRequest(url, origin, allowed) {
  if (!/^(https?|wss?):/i.test(url)) return false;
  try { return new URL(url).origin !== origin && !allowed?.has(url); }
  catch { return true; }
}

export function redactDiagnostics(text) {
  return text
    .replace(/(wss?:\/\/(?:127\.0\.0\.1|localhost|\[::1\]):)\d+(?=\/|\b)/gi, "$1<redacted>")
    .replace(/(?<![\w])(?:file:\/\/\/?)?(?:[A-Za-z]:[\\/]|\/(?:Users|home)\/)[^\r\n"'<>()[\]]*/g, "<redacted-path>");
}

export function sanitizeReport(value) {
  if (typeof value === "string") return redactDiagnostics(value);
  if (Array.isArray(value)) return value.map(sanitizeReport);
  if (value === null || typeof value !== "object") return value;
  const entries = new Map();
  for (const [key, item] of Object.entries(value)) {
    const redacted = redactDiagnostics(key);
    let label = redacted;
    for (let suffix = 2; entries.has(label); suffix += 1) label = `${redacted} (${suffix})`;
    entries.set(label, sanitizeReport(item));
  }
  return Object.fromEntries(entries);
}

export function isTransientProfileRemovalError(code) {
  return ["EBUSY", "EPERM", "ENOTEMPTY", "EACCES", "EMFILE", "ENFILE"].includes(code);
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
  return verifiedPresentation(record) && record.exposure && record.particleOutput;
}

function verifiedPresentation(record) {
  return record?.proofVerified === true && record.engine?.status === "complete" &&
    record.engine.serial === record.presentation?.serial;
}

export function verifyFontPhase0({ gpu, font_phase0: font }, before) {
  assert.deepEqual(font.budget, { transfer: 1048576, decode: 100663296, resident: 134217728, staging: 16777216 });
  assert.equal(font.opfs_calls, 0);
  assert.equal(font.saw_deferred, true);
  assert.equal(font.settled, true);
  assert.equal(font.pressure, "None");
  assert.equal(font.locale_switched, true);
  const frames = gpu.frames, first = frames[0].screen, last = frames.at(-1);
  assert.ok(before > 0 && before < last.frame && last.frame <= FONT_FRAME_LIMIT, "Invalid locale transition");
  assert.equal(first.has_deferred_glyphs, true);
  assert.equal(first.pressure, "WorkQuota");
  assert.ok(first.pending > 0 && first.rasters === 1, "Expected one initial raster and a backlog");
  assert.ok(frames.every(verifiedPresentation), "Missing font frame GPU receipt");
  for (const name of ["screen", "world"]) {
    const initial = frames[before][name], switched = last[name];
    assert.ok(initial.revision && switched.revision, name + " missing draw list revision");
    assert.notEqual(initial.revision, switched.revision, name + " unchanged draw list revision");
    assert.notEqual(initial.face_signature, switched.face_signature, name + " unchanged title face");
    assert.equal(font.face_signatures[name], switched.face_signature);
  }
  for (const { frame, screen, world } of frames) {
    assert.ok(screen.rasters <= 1, "Exceeded HUD prepare quota");
    for (const [name, panel] of Object.entries({ screen, world })) {
      assert.equal(panel.locale, frame <= before ? "ja-JP" : "zh-Hans");
      assert.equal(panel.face_signature, frame <= before ? "Fira Sans" : "Inter Variable",
        name + " unexpected resolved title face");
      assert.equal(panel.namespace, frames[0][name].namespace, name + " font namespace changed");
      assert.equal(panel.revision, frames[frame <= before ? 0 : before + 1][name].revision,
        name + " draw list changed during static convergence");
      if (frame === before || frame === last.frame) {
        assert.ok(panel.glyphs > 0 && panel.draws > 0, name + " had no text draws");
        assert.equal(panel.has_deferred_glyphs, false);
        assert.equal(panel.pending, 0);
        assert.equal(panel.pressure, "None");
      }
    }
  }
  assert.equal(font.screen_glyphs, last.screen.glyphs);
  assert.equal(font.world_glyphs, last.world.glyphs);
  return { ...font, initial_pressure: first.pressure, initial_pending: first.pending,
    settled_frame: before, switched_frame: last.frame };
}

export function verifyFontPixels(pixels) {
  for (const name of ["screen", "world"]) {
    const { foreground, background, hEdges, vEdges, mono, latin, cjk, rowProfiles, latinChanged } = pixels[name];
    assert.ok(foreground >= 1000 && background >= 15000 && hEdges >= 500 && vEdges >= 300 &&
      mono > 150 && latin > 500 && cjk > 500 && rowProfiles.every((count) => count >= 3),
      name + " lacks contrasting text strokes: " + JSON.stringify(pixels[name]));
    if (latinChanged !== undefined) assert.ok(latinChanged > 0, name + " unchanged title pixels");
  }
  assert.ok(pixels.keycap.fill > 300 && pixels.keycap.ink > 30, "Missing inline Enter keycap");
}

export function wave11FrameComplete(record) {
  return Boolean(verifiedPresentation(record) && record.wave11?.scene && record.wave11.view && record.wave11.particleOutput);
}

export function verifyDefaultSandbox(overrides, commandLine) {
  assert.deepEqual(overrides, launchOverrides({}), "Wave 11 requires default browser sandbox and WebGPU policy");
  if (arguments.length === 1) return;
  assert.ok(typeof commandLine === "string" && commandLine.trim(), "Missing browser command line");
  const prohibited = /(?:^|[\s"'])--(?:(?:no-sandbox|disable-gpu-sandbox|disable-seccomp-filter-sandbox|disable-gpu-compositing|ignore-gpu-blocklist|enable-unsafe-webgpu)(?=[\s"'=]|$)|use-(?:gl|angle)=["']?swiftshader(?=[\s"']|$))/i;
  assert.doesNotMatch(commandLine, prohibited,
    "Browser command line contains a prohibited sandbox or WebGPU override");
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
  let lastViews = [undefined, undefined];
  const validFrames = [0, 0];
  for (const [index, frame] of frames.entries()) {
    const isReset = (side) => index === 0 || (index === CUT_FRAME && side === 0);
    const minDispatches = [0, 1].filter((side) => !isReset(side)).length;
    assert.ok(frame.clouds.length >= minDispatches && frame.clouds.length <= 2,
      `Expected ${minDispatches}..=2 cloud reprojection dispatches on frame ${index}, got ${frame.clouds.length}`);
    const views = [0, halfWidth].map((x) => frame.clouds.find(({ viewportX }) => viewportX === x));
    const present = views.filter(Boolean);
    assert.equal(new Set(present.flatMap(({ current, geometry }) => [current, geometry])).size, present.length * 2,
      `Split views shared writable cloud history on frame ${index}`);
    for (const [side, history] of views.entries()) {
      const label = `frame ${index}, view ${side}`;
      const reset = isReset(side);
      if (!history) {
        assert.ok(reset, `Missing cloud resolve viewport on frame ${index}`);
        continue;
      }
      assert.equal(history.frame, index, `Cloud temporal index for ${label}`);
      assert.equal(history.historyValid, Number(!reset), `Cloud history validity for ${label}`);
      assert.ok(history.historyWeight > 0 && history.historyWeight <= 1, `Cloud history blend for ${label}`);
      assert.notEqual(history.current, history.previous, `Cloud color aliases for ${label}`);
      if (reset) {
        assert.equal(history.previous, history.raw, `Cloud color reset for ${label}`);
        assert.equal(history.previousGeometry, history.geometry, `Cloud geometry reset for ${label}`);
      } else {
        validFrames[side] += 1;
        if (lastViews[side]) {
          assert.equal(history.previous, lastViews[side].current, `Cloud color did not follow its own view on ${label}`);
          assert.equal(history.previousGeometry, lastViews[side].geometry, `Cloud geometry did not follow its own view on ${label}`);
        }
        if (lastViews[1 - side]) {
          assert.notEqual(history.previous, lastViews[1 - side].current, `Cloud color read the other view on ${label}`);
          assert.notEqual(history.previousGeometry, lastViews[1 - side].geometry, `Cloud geometry read the other view on ${label}`);
        }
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
      const dispatches = dispatchZ[`${label}:${entry}`]?.length ?? 0;
      assert.equal(dispatches, 1, `Expected one driver particle entry ${entry} on frame ${frame}, got ${dispatches}`);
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

const WAVE11_PASSES = ["3d.velocity", "nara.3d.ssr", "nara.reconstruct", "3d.csm",
  "3d.opaque_composite", "3d.scene_color_mips", "nara.2d.sprites"];
const WAVE11_DRAWS = ["motionVectors", "fs_ssr", "reconstruct", "fs_sharpen", "csm",
  "froxelLighting", "froxelComposite", "transmission", "skin2d"];
const WAVE11_DISPATCHES = { "nara_gpu_particles_2d:cs_advance": 8,
  "nara_gpu_particles_2d:cs_plan": 1, "nara_gpu_particles_2d:cs_compact": 8 };
const WAVE11_FROXEL_STAGES = ["froxel injection", "froxel lighting", "froxel integration", "froxel composite"];
const WAVE11_LIMITS = { maxSampledTexturesPerShaderStage: 16, maxSamplersPerShaderStage: 16,
  maxStorageBuffersPerShaderStage: 8, maxBindGroups: 4 };

function halton(index, base) {
  let value = 0, weight = 1;
  for (let digit = index; digit > 0; digit = Math.floor(digit / base)) {
    weight /= base;
    value += (digit % base) * weight;
  }
  return value - 0.5;
}

const finite = (values, length) => values?.length === length && values.every(Number.isFinite);
const near = (a, b, epsilon = 1e-5) => a?.length === b.length &&
  a.every((value, index) => Math.abs(value - b[index]) <= epsilon);

export function verifyWave11Allocations(gpu) {
  assert.deepEqual(gpu.allocations, gpu.frames.at(-1).wave11.allocations, "WebGPU allocated resources after the final frame");
}

export function verifyWave11(gpu) {
  const { frames, submitted, completed, engineCompleted, engineFailed } = gpu;
  const total = WAVE11_FINAL_FRAME + 1;
  assert.deepEqual([frames.length, submitted, completed, engineCompleted, engineFailed], [total, total, total, total, 0],
    "Expected a completed GPU proof and engine ticket for every Wave 11 submission");
  const limits = Object.fromEntries(Object.keys(WAVE11_LIMITS).map((name) => [name, gpu.deviceLimits?.[name]]));
  assert.deepEqual(limits, WAVE11_LIMITS, "Nara canvas GPUDevice is not using the WebGPU core binding budget");
  assert.equal(new Set(frames.map(({ raf }) => raf)).size, total, "Expected a separate live RAF tick for each frame");
  const totals = Object.fromEntries(WAVE11_DRAWS.map((name) => [name, 0]));
  const live = [], instanced = [];
  let maxClusterWords = 0, localFogBytes = 0;
  for (const [index, record] of frames.entries()) {
    assert.equal(record.frame, index);
    assert.ok(verifiedPresentation(record) && record.wave11?.scene && record.wave11.view, `Missing Wave 11 frame ${index}`);
    const { presentation } = record;
    const { scene, view, allocations } = record.wave11;
    const last = frames[index - 1];
    const generation = Number(index >= WAVE11_REBASE_FRAME);
    assert.equal(scene.origin.generation, generation, `Unexpected origin generation on frame ${index}`);
    assert.deepEqual(scene.origin.offset, [generation * 10_000, 0, 0], `Wrong world offset on frame ${index}`);
    assert.deepEqual(scene.origin.delta, scene.origin.offset, `Wrong rebase delta on frame ${index}`);
    assert.equal(view.index, index, `Temporal index on frame ${index}`);
    assert.equal(view.reset, index === 0, `Unexpected camera history reset on frame ${index}`);
    assert.ok(view.csm && finite(view.eye, 3) && finite(view.prevEye, 3) &&
      finite(view.clip, 16) && finite(view.prevClip, 16), `Missing camera or CSM inputs on frame ${index}`);
    assert.ok(near(view.jitter, [halton(index % 8 + 1, 2), halton(index % 8 + 1, 3)]),
      `Wrong Halton jitter on frame ${index}`);
    assert.ok(near(view.prevJitter, last?.wave11.view.jitter ?? view.jitter),
      `Jitter history did not follow preceding frame ${index}`);
    if (last) {
      assert.equal(presentation.tick, last.presentation.tick + 1, `Skipped fixed tick on frame ${index}`);
      assert.equal(presentation.virtualFrame, last.presentation.virtualFrame + 1, `Skipped virtual frame ${index}`);
      assert.notEqual(presentation.stamp, last.presentation.stamp, `Reused presentation stamp on frame ${index}`);
      assert.notEqual(presentation.serial, last.presentation.serial, `Reused GPU submission on frame ${index}`);
    }
    assert.equal(allocations.submissionProofBuffers, index + 1, `Wrong proof buffer count on frame ${index}`);
    if (index < WAVE11_STEADY_START) continue;
    assert.ok(wave11FrameComplete(record), `Missing 2D particle output on frame ${index}`);
    assert.equal(scene.views, 2, "Expected the 3D gallery and a dedicated 2D camera viewport");
    assert.ok(WAVE11_PASSES.every((id) => scene.passes.includes(id)), `Missing graph pass on frame ${index}: ${scene.passes}`);
    assert.ok(scene.passes.indexOf("nara.3d.ssr") < scene.passes.indexOf("nara.reconstruct"), "SSR did not precede TAA");
    assert.deepEqual(scene.engineAllocations, { buffers: 0, textures: 0 }, `Nara allocated GPU resources on frame ${index}`);
    assert.equal(allocations.buffers, last.wave11.allocations.buffers, `WebGPU allocated buffers on frame ${index}`);
    assert.equal(allocations.textures, last.wave11.allocations.textures, `WebGPU allocated textures on frame ${index}`);
    assert.equal(allocations.readbackBuffers, 1, `The harness did not reuse the same diagnostic buffer on frame ${index}`);
    const { draws, taa, lighting, particleOutput, skinJoints, instancedDraws, csmLayers } = record.wave11;
    for (const name of WAVE11_DRAWS) {
      assert.ok(draws[name] > 0, `No ${name} GPU draw on frame ${index}`);
      totals[name] += draws[name];
    }
    if (index === WAVE11_STEADY_START || index === WAVE11_REBASE_FRAME) {
      assert.equal(csmLayers, 3, `Expected three distinct directional shadow cascades on frame ${index}`);
    } else {
      assert.ok(csmLayers >= 2 && csmLayers <= 3,
        `Expected two or three directional shadow cascades on frame ${index}, got ${csmLayers}`);
    }
    assert.ok(taa?.input && taa.previous && taa.current && taa.previous === last.wave11.taa?.current &&
      taa.previous !== taa.current && taa.previous !== taa.input,
      `TAA did not read the preceding history texture on frame ${index}`);
    const directional = lighting?.records.find(({ kind }) => kind === 0);
    const point = lighting?.records.find(({ kind }) => kind === 1);
    const area = lighting?.records.find(({ kind }) => kind === 3);
    const lit = (light) => finite(light?.radiance, 3) && light.radiance.some((channel) => channel > 0);
    assert.ok(lighting?.shadow && lighting.cookieAtlas && lighting.clusteredKinds.includes(1) &&
      lighting.clusteredKinds.includes(3) && lit(directional) && directional.cookieLayer > 0 &&
      directional.cookieIntensity > 0 && directional.cookieExtent.every((size) => size >= 16) &&
      lit(point) && point.shadowTile > 0 && lit(area), `Missing clustered, shadowed or cookie lighting on frame ${index}`);
    maxClusterWords = Math.max(maxClusterWords, lighting.clusterWords);
    assert.ok(record.wave11.localFogBytes > 0, `No local fog volume uploaded on frame ${index}`);
    localFogBytes = Math.max(localFogBytes, record.wave11.localFogBytes);
    assert.deepEqual(record.dispatchZ["froxel injection"], [[16, 12, 12]], `Missing froxel grid on frame ${index}`);
    assert.deepEqual(record.dispatchZ["froxel integration"], [[8, 6, 1]], `Missing froxel integration on frame ${index}`);
    assert.deepEqual(record.wave11.froxelStages, WAVE11_FROXEL_STAGES, `Froxel stages out of order on frame ${index}`);
    const pillars = instancedDraws.find(({ indices }) => indices === 72);
    assert.ok(pillars?.instances >= 12 && pillars.instances <= 24, `No MultiMesh3d pillar batch on frame ${index}`);
    instanced.push(pillars.instances);
    assert.equal(skinJoints, 2, `Missing two-joint GPU skin palette on frame ${index}`);
    for (const [entry, width] of Object.entries(WAVE11_DISPATCHES)) {
      assert.ok(record.dispatchZ[entry]?.length && record.dispatchZ[entry].every(
        ([x, y, z]) => x === width && y === 1 && z === 1), `Wrong ${entry} dispatch on frame ${index}`);
    }
    assert.ok((record.indirect.nara_sprite_tile ?? 0) > 0 && particleOutput.vertices === 6 &&
      particleOutput.live > 0 && particleOutput.live <= 512, `Invalid live GPU particle args on frame ${index}`);
    live.push(particleOutput.live);
  }
  const before = frames[WAVE11_BEFORE_FRAME], after = frames[WAVE11_REBASE_FRAME];
  assert.notDeepEqual(frames[8].wave11.scene.spinner, frames[24].wave11.scene.spinner, "The velocity scene never moved");
  assert.deepEqual(after.wave11.scene.spinner, before.wave11.scene.spinner, "A moving prop invalidated the rebase comparison");
  assert.ok(near(after.wave11.view.eye, before.wave11.view.eye.map((value, axis) => value - after.wave11.scene.origin.delta[axis])) &&
    near(after.wave11.view.prevEye, after.wave11.view.eye) && sameMatrix(after.wave11.view.prevClip, before.wave11.view.clip),
  "Rebase changed the absolute camera pose or dropped the previous jittered camera matrix");
  const neutral = frames[WAVE11_NEUTRAL_FRAME].wave11, final = frames[WAVE11_FINAL_FRAME].wave11;
  assert.ok(Math.abs(neutral.scene.ior - 1) < 1e-5 && Math.abs(final.scene.ior - 1.55) < 1e-5,
    "Refraction control did not change the crystal IOR");
  assert.ok(near(neutral.view.eye, final.view.eye) && sameMatrix(neutral.view.clip, final.view.clip) &&
    near(neutral.scene.spinner, final.scene.spinner), "The camera or set moved during the refraction control");
  verifyWave11Allocations(gpu);
  const warmup = frames[WAVE11_STEADY_START - 1].wave11.allocations;
  const renderBuffers = gpu.allocations.buffers - warmup.buffers;
  const submissionProofBuffers = gpu.allocations.submissionProofBuffers - warmup.submissionProofBuffers;
  const readbackBuffers = gpu.allocations.readbackBuffers - warmup.readbackBuffers;
  return {
    schemaVersion: WAVE11_REPORT_VERSION, frames: total, steadyFrames: live.length, limits, draws: totals,
    csmLayers: Math.max(...frames.slice(WAVE11_STEADY_START).map(({ wave11 }) => wave11.csmLayers)), maxClusterWords, localFogBytes,
    allocations: { renderBuffers, textures: gpu.allocations.textures - warmup.textures,
      submissionProofBuffers, readbackBuffers, totalBuffers: renderBuffers + submissionProofBuffers + readbackBuffers },
    particles2d: { minLive: Math.min(...live), maxLive: Math.max(...live) },
    multiMesh: { minInstances: Math.min(...instanced), maxInstances: Math.max(...instanced) },
    rebase: { beforeFrame: before.frame, afterFrame: after.frame, meters: Math.hypot(...after.wave11.scene.origin.delta),
      historyReset: after.wave11.view.reset, before: before.presentation, after: after.presentation },
  };
}

export function verifyWave11Pixels({ rebase, fullCanvasRebase, refraction, outsideCrystal,
  ribbonMotion, ribbonPixels, particleMotion, particlePixels }) {
  assert.ok(rebase.meanAbsoluteRgb <= 1 && rebase.meanAbsoluteLuma <= 1 &&
    Math.abs(rebase.signedLuma) <= 0.35 && rebase.outlierRatio <= 0.015,
  `10 km rebase visibly changed the 3D viewport: ${JSON.stringify(rebase)}`);
  assert.ok(fullCanvasRebase.meanAbsoluteRgb <= 1.25 && fullCanvasRebase.meanAbsoluteLuma <= 1.25,
    `10 km rebase visibly changed the canvas: ${JSON.stringify(fullCanvasRebase)}`);
  const { neutral, final, shiftPixels, zeroLagCorrelation, shiftedCorrelation, footprintDelta } = refraction;
  const bothStripes = (coverage) => coverage?.warm >= 0.02 && coverage?.cool >= 0.02;
  assert.ok(refraction.meanAbsoluteRgb >= 2 && refraction.warmCoolSwapRatio >= 0.01 && outsideCrystal.meanAbsoluteRgb <= 1 &&
    bothStripes(neutral) && bothStripes(final) && footprintDelta >= 0.02 &&
    Math.abs(shiftPixels) >= 2 && shiftedCorrelation >= 0.45 && shiftedCorrelation - zeroLagCorrelation >= 0.12,
    `The crystal did not shift the background bars: ${JSON.stringify({ refraction, outsideCrystal })}`);
  assert.ok(ribbonMotion.meanAbsoluteRgb >= 2 && ribbonPixels >= 900,
    `Missing visible live 2D skinning: ${JSON.stringify({ ribbonMotion, ribbonPixels })}`);
  assert.ok(particlePixels >= 300 && particleMotion?.meanAbsoluteRgb >= 1 && particleMotion.outlierRatio >= 0.01,
    `Missing visible 2D particle motion: ${JSON.stringify({ particleMotion, particlePixels })}`);
}
