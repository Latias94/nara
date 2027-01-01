// Serialized into Page.addScriptToEvaluateOnNewDocument. All dependencies live in the page.
export function installTelemetry(scenario, baselineFrame) {
  const waves = scenario === "waves_10b_10e", wave11 = scenario === "wave11";
  const font = scenario === "font_phase0";
  const stats = () => Object.create(null);
  const audio = { gestures: 0, worklets: 0, audibleChunks: 0, peak: 0 };
  const live = scenario === "dw5_wt" || scenario === "dw5_ws_fallback";
  if (live) Object.assign(audio, { bursts: 0, audibleFrames: 0, quietFrames: 0, outputFrames: 0, underrunFrames: 0 });
  const gpu = { adapters: [], submitted: 0, completed: 0, peakInFlight: 0,
    compute: stats(), computeEntries: stats(), indirect: stats() };
  const state = { ready: 0, raf: 0, collisions: 0, audio, gpu, errors: [] };
  const observe = (callback) => {
    try { callback(); }
    catch (error) { failure("telemetry", error?.stack ? error.stack.split("\n").slice(0, 3).join(" | ") : error); }
  };
  function failure(source, error) {
    let type = "unknown";
    let message = "Could not describe error";
    try {
      type = error?.name ?? error?.constructor?.name ?? typeof error;
      message = String(error?.message ?? error);
    } catch {}
    state.errors.push({ source, type, message });
  }
  function wrap(prototype, name, make) {
    observe(() => {
      if (typeof prototype?.[name] === "function") prototype[name] = make(prototype[name]);
    });
  }
  function hook(name, notify) {
    let implementation;
    const wrapper = function (...args) {
      observe(() => notify(...args));
      return typeof implementation === "function" ? Reflect.apply(implementation, this, args) : undefined;
    };
    Object.defineProperty(globalThis, name, {
      configurable: true,
      get: () => wrapper,
      set: (value) => { implementation = value; },
    });
  }

  const api = globalThis.__nara_e2e = {
    state,
    player: (x) => { state.playerX = x; },
    collision: () => { state.collisions += 1; },
  };
  let activeFrame;
  if (waves || wave11 || font) {
    Object.assign(gpu, { frames: [], engineCompleted: 0, engineFailed: 0 });
    Object.assign(api, {
      grade: false,
      freeze: false,
      lastFrame: baselineFrame,
      beginFrame: (frame, pendingBefore) => {
        if (activeFrame || frame !== gpu.frames.length) failure("frame", `Unexpected frame ${frame}`);
        activeFrame = { frame, pendingBefore, raf: state.raf, dispatchZ: stats(), indirect: stats() };
        if (waves) Object.assign(activeFrame, { views: [], clouds: [] });
        if (wave11) activeFrame.wave11 = { draws: stats(), instancedDraws: [], csmLayers: 0, froxelStages: [] };
        gpu.frames.push(activeFrame);
      },
      view: (side, frame, reset, current, previous, shadow, wind) => {
        if (!activeFrame || activeFrame.views[side]) return failure("view", `Unexpected view ${side} on frame ${frame}`);
        activeFrame.views[side] = { frame, reset, worldToClip: Array.from(current),
          prevWorldToClip: Array.from(previous), shadow, wind };
      },
      particles: (enabled, rate, capacity, current, total) => {
        activeFrame.emitter = { enabled, rate, capacity, current, total };
      },
      light: (hours, sunElevation) => { activeFrame.light = { hours, sunElevation }; },
      presented: (frame, tick, virtualFrame, stamp, serial, graded) => {
        if (activeFrame?.frame !== frame || !activeFrame.submitted) {
          return failure("presentation", `Frame ${frame} has no canvas submission`);
        }
        activeFrame.presentation = { frame, tick: Number(tick), virtualFrame: Number(virtualFrame),
          stamp: String(stamp), serial: String(serial), graded };
        if (wave11) activeFrame.wave11.allocations = { ...gpu.allocations };
        gpu.lastPresented = frame;
        activeFrame = undefined;
      },
      submission: (frame, serial, status) => {
        const record = gpu.frames[frame];
        if (!record?.presentation || record.engine || record.presentation.serial !== String(serial)) {
          return failure("engine submission", `Unexpected ticket ${serial} for frame ${frame}`);
        }
        record.engine = { serial: String(serial), status };
        if (status === "complete") gpu.engineCompleted += 1;
        else {
          gpu.engineFailed += 1;
          failure("engine submission", `Frame ${frame} (${serial}) ${status}`);
        }
      },
    });
  }
  if (font) {
    const telemetry = globalThis.__naraWebgpuTelemetry = state.font_phase0 = {
      opfs_calls: 0, saw_deferred: false, settled: false, locale_switched: false,
    };
    wrap(globalThis.StorageManager?.prototype, "getDirectory", (native) => function (...args) {
      telemetry.opfs_calls++;
      return Reflect.apply(native, this, args);
    });
    api.fontBudget = (budget) => { telemetry.budget = budget; };
    api.fontPanel = (name, work) => {
      if (!activeFrame || activeFrame[name]) return failure("font", "Unexpected panel report");
      activeFrame[name] = work;
      const { frame, screen, world } = activeFrame;
      if (!screen || !world) return;
      if (frame === 0) telemetry.saw_deferred = screen.has_deferred_glyphs && screen.pressure === "WorkQuota";
      telemetry.pressure = screen.pressure;
      telemetry.screen_glyphs = screen.glyphs;
      telemetry.world_glyphs = world.glyphs;
      telemetry.face_signatures = { screen: screen.face_signature, world: world.face_signature };
      telemetry.locale_switched = screen.locale === "zh-Hans" && world.locale === "zh-Hans";
      telemetry.settled = [screen, world].every((panel) => panel.glyphs > 0 && panel.draws > 0 &&
        !panel.has_deferred_glyphs && panel.pending === 0 && panel.pressure === "None");
      // Hold each settled presentation until CDP has captured it.
      if (telemetry.settled) api.lastFrame = frame;
    };
  }
  if (wave11) {
    gpu.allocations = { buffers: 0, textures: 0, submissionProofBuffers: 0, readbackBuffers: 0 };
    gpu.allocationLabels = { buffers: stats(), textures: stats() };
    Object.assign(api, {
      wave11Scene: (passes, views, instances, buffers, textures, generation, offset, delta, ior, spinner) => {
        if (!activeFrame || activeFrame.wave11.scene) return failure("wave11 scene", "Unexpected canvas scene report");
        activeFrame.wave11.scene = { passes: passes.split(","), views, instances, ior, spinner: Array.from(spinner),
          engineAllocations: { buffers: Number(buffers), textures: Number(textures) },
          origin: { generation: Number(generation), offset: Array.from(offset), delta: Array.from(delta) } };
      },
      wave11View: (index, reset, eye, prevEye, clip, prevClip, jitter, prevJitter, csm) => {
        if (!activeFrame || activeFrame.wave11.view) return failure("wave11 view", "Unexpected 3D view sample");
        activeFrame.wave11.view = { index, reset, eye: Array.from(eye), prevEye: Array.from(prevEye),
          clip: Array.from(clip), prevClip: Array.from(prevClip),
          jitter: Array.from(jitter), prevJitter: Array.from(prevJitter), csm };
      },
    });
  }
  hook("__nara_on_ready", () => { state.ready += 1; });
  hook("__nara_on_error", (error) => failure("nara", error));
  globalThis.addEventListener("error", (event) =>
    failure("window.error", event.error ?? event.message ?? event.target?.src), true);
  globalThis.addEventListener("unhandledrejection", (event) => failure("unhandledrejection", event.reason));
  globalThis.addEventListener("pointerdown", (event) => { audio.gestures += Number(event.isTrusted); });

  let lastRaf;
  wrap(globalThis, "requestAnimationFrame", (native) => function (callback) {
    return native.call(this, function (time) {
      if (time !== lastRaf) {
        lastRaf = time;
        state.raf += 1;
      }
      return callback.call(this, time);
    });
  });

  const adapters = new WeakMap();
  const queueDevices = new WeakMap();
  function limitsOf(limits) {
    return Object.fromEntries(Object.keys(Object.getPrototypeOf(limits))
      .filter((key) => typeof limits[key] === "number").map((key) => [key, limits[key]]));
  }
  function adapterInfo(adapter) {
    const { vendor, architecture, device, description, isFallbackAdapter } = adapter.info;
    return { vendor, architecture, device, description,
      isFallbackAdapter: isFallbackAdapter ?? adapter.isFallbackAdapter, limits: limitsOf(adapter.limits) };
  }
  wrap(globalThis.GPUAdapter?.prototype, "requestDevice", (native) => async function (...args) {
    const device = await Reflect.apply(native, this, args);
    adapters.set(device, this);
    queueDevices.set(device.queue, device);
    observe(() => gpu.adapters.push(adapterInfo(this)));
    observe(() => device.addEventListener("uncapturederror", (event) => failure("WebGPU", event.error)));
    void device.lost.then((info) => failure("WebGPU device lost", `${info.reason}: ${info.message}`));
    return device;
  });
  const devicePrototype = globalThis.GPUDevice?.prototype;
  wrap(devicePrototype, "popErrorScope", (native) => async function (...args) {
    const error = await Reflect.apply(native, this, args);
    if (error) failure("WebGPU error scope", error);
    return error;
  });

  const canvasDevices = new WeakMap();
  const acquired = new WeakSet();
  const nextProof = new WeakMap();
  const proofs = new WeakMap();
  const particleLabel = "nara_gpu_particles_3d";
  const particle2dLabel = "nara_gpu_particles_2d";
  const particle2dArgs = `${particle2dLabel}_indirect`;
  const wave11ReadbackLabel = "nara_e2e_wave11_readback";
  const cloudUniformSize = 560;
  const particleBuffers = new WeakSet();
  const wave11Encoders = new WeakMap();
  const wave11Commands = new WeakMap();
  const wave11ComputePasses = new WeakMap();
  const renderPasses = new WeakMap();
  const frameCsmLayers = new WeakMap();
  let wave11Canvas;
  const canvasPrototype = globalThis.GPUCanvasContext?.prototype;
  wrap(canvasPrototype, "configure", (native) => function (config) {
    const result = native.call(this, config);
    if (this.canvas.id === "nara-canvas") observe(() => {
      const previousDevice = canvasDevices.get(this);
      if (previousDevice) acquired.delete(previousDevice.queue);
      canvasDevices.set(this, config.device);
      if (wave11) wave11Canvas = this;
      const adapter = adapters.get(config.device);
      if (!adapter) return failure("canvas adapter", "Configured GPUDevice has no observed GPUAdapter");
      gpu.canvasAdapter = adapterInfo(adapter);
      if (wave11) gpu.deviceLimits = limitsOf(config.device.limits);
    });
    return result;
  });
  wrap(canvasPrototype, "unconfigure", (native) => function () {
    const result = native.call(this);
    const device = canvasDevices.get(this);
    if (device) acquired.delete(device.queue);
    canvasDevices.delete(this);
    return result;
  });
  wrap(canvasPrototype, "getCurrentTexture", (native) => function () {
    const texture = native.call(this);
    const device = canvasDevices.get(this);
    if (device) {
      acquired.add(device.queue);
      gpu.surface = [texture.width, texture.height];
    }
    return texture;
  });
  wrap(devicePrototype, "createBuffer", (native) => function (descriptor) {
    // The fixture copies the indirect arguments from the buffer used by drawIndirect.
    const particleArgs = waves && descriptor.label === particleLabel && (descriptor.usage & GPUBufferUsage.INDIRECT);
    const particleArgs2d = wave11 && descriptor.label === particle2dArgs && (descriptor.usage & GPUBufferUsage.INDIRECT);
    const buffer = native.call(this, particleArgs || particleArgs2d
      ? { ...descriptor, usage: descriptor.usage | GPUBufferUsage.COPY_SRC } : descriptor);
    if (particleArgs) particleBuffers.add(buffer);
    if (descriptor.label === "nara_submission_proof") nextProof.set(this.queue, buffer);
    if (wave11) {
      if (descriptor.label === "nara_submission_proof" && descriptor.size === 4) gpu.allocations.submissionProofBuffers += 1;
      else if (descriptor.label === wave11ReadbackLabel) gpu.allocations.readbackBuffers += 1;
      else countAllocation("buffers", descriptor.label);
    }
    return buffer;
  });
  function countAllocation(kind, label = "(unlabeled)") {
    gpu.allocations[kind] += 1;
    const labels = gpu.allocationLabels[kind];
    labels[label] = (labels[label] ?? 0) + 1;
  }
  if (wave11) wrap(devicePrototype, "createTexture", (native) => function (descriptor) {
    const texture = native.call(this, descriptor);
    countAllocation("textures", descriptor.label);
    return texture;
  });
  wrap(globalThis.GPUQueue?.prototype, "submit", (native) => function (commands) {
    const commandBuffers = (wave11 || waves) ? Array.from(commands) : commands;
    const start = performance.now();
    const frame = activeFrame;
    const proof = nextProof.get(this);
    nextProof.delete(this);
    const canvasSubmit = Boolean(proof && acquired.delete(this));
    let effectReadback;
    if (canvasSubmit && frame && waves && !frame.submitted) observe(() => {
      const { exposure, particles } = activeEffects();
      const device = queueDevices.get(this);
      if (!device || exposure.length !== 2 || exposure.some((texture) => !texture) || exposure[0] === exposure[1] || particles.size !== 1) {
        return failure("effect readback", `Expected two exposure textures and one particle args buffer on frame ${frame.frame} (exposure=${JSON.stringify(exposure.map((texture) => texture ? `${texture.format}:${texture.width}x${texture.height}` : null))}, same=${exposure[0] === exposure[1]}, particles=${particles.size})`);
      }
      effectReadback = device.createBuffer({ label: "nara_e2e_readback", size: 64, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
      const copyEncoder = device.createCommandEncoder({ label: "nara_e2e_readback" });
      for (const [side, texture] of exposure.entries()) {
        copyEncoder.copyTextureToBuffer({ texture }, { buffer: effectReadback, offset: side * 16 }, [1, 1, 1]);
      }
      const [[indirect, offset]] = particles;
      copyEncoder.copyBufferToBuffer(indirect, offset, effectReadback, 32, 32);
      commandBuffers.push(copyEncoder.finish());
    });
    const result = native.call(this, commandBuffers);
    if (wave11) {
      const device = canvasDevices.get(wave11Canvas);
      if (!device || this !== device.queue) return result;
      if (frame) observe(() => {
        let particleReadback;
        for (const command of commandBuffers) {
          const receipt = wave11Commands.get(command);
          if (receipt?.device !== device) continue;
          wave11Commands.delete(command);
          mergeWave11(frame, receipt);
          particleReadback = receipt.readback ?? particleReadback;
        }
        if (particleReadback) void readParticles2d(particleReadback, frame).catch((error) => failure("effect readback", error));
      });
    }
    if (canvasSubmit) {
      proofs.set(proof, { submittedAt: start, frame, reading: false });
      gpu.submitted += 1;
      gpu.peakInFlight = Math.max(gpu.peakInFlight, gpu.submitted - gpu.completed);
      if (frame) observe(() => {
        if (frame.submitted) return failure("frame proof", `Multiple canvas submissions for frame ${frame.frame}`);
        frame.submitted = true;
        if (!waves) return;
        if (!effectReadback) return failure("effect readback", `Missing readback for frame ${frame.frame}`);
        void readEffects(effectReadback, frame).catch((error) => failure("effect readback", error));
      });
    }
    return result;
  });

  const bufferPrototype = globalThis.GPUBuffer?.prototype;
  const mappedUploads = new WeakMap();
  wrap(bufferPrototype, "mapAsync", (native) => function (...args) {
    const done = Reflect.apply(native, this, args);
    const proof = proofs.get(this);
    if (proof) {
      proof.reading = true;
      void done.catch((error) => {
        proofs.delete(this);
        failure("frame proof", error);
      });
    }
    return done;
  });
  wrap(bufferPrototype, "getMappedRange", (native) => function (...args) {
    const proof = proofs.get(this);
    let range;
    try { range = Reflect.apply(native, this, args); }
    catch (error) {
      if (proof?.reading) failure("frame proof", error);
      throw error;
    }
    if ((waves || wave11) && this.label === "nara_frame_upload") mappedUploads.set(this, { range, offset: args[0] ?? 0 });
    // Inspect wgpu's own read of the proof, after the map and before it releases the range.
    if (proof?.reading) {
      proofs.delete(this);
      if ((args[0] ?? 0) !== 0 || range.byteLength < 4) failure("frame proof", "unexpected proof range");
      else if (new Uint8Array(range, 0, 4).some((byte) => byte !== 0)) failure("frame proof", "non-zero proof marker");
      else {
        gpu.completed += 1;
        gpu.maxCompleteMs = Math.max(gpu.maxCompleteMs ?? 0, performance.now() - proof.submittedAt);
        if (proof.frame) proof.frame.proofVerified = true;
      }
    }
    return range;
  });

  const computePipelines = new WeakMap();
  function describePipeline(descriptor, pipeline) {
    computePipelines.set(pipeline, { label: descriptor.label ?? pipeline.label, entryPoint: descriptor.compute?.entryPoint,
      shader: descriptor.compute?.module?.label });
    return pipeline;
  }
  wrap(devicePrototype, "createComputePipeline", (native) => function (descriptor) {
    return describePipeline(descriptor, native.call(this, descriptor));
  });
  wrap(devicePrototype, "createComputePipelineAsync", (native) => function (descriptor) {
    return native.call(this, descriptor).then((pipeline) => describePipeline(descriptor, pipeline));
  });
  function countDispatch(totals, key, z) {
    const stat = totals[key] ??= { dispatches: 0, maxZ: 0 };
    stat.dispatches += 1;
    stat.maxZ = Math.max(stat.maxZ, z);
  }

  function mergeWave11(frame, receipt) {
    const wave = frame.wave11;
    for (const [label, count] of Object.entries(receipt.draws)) wave.draws[label] = (wave.draws[label] ?? 0) + count;
    for (const [label, count] of Object.entries(receipt.indirect)) {
      frame.indirect[label] = (frame.indirect[label] ?? 0) + count;
      gpu.indirect[label] = (gpu.indirect[label] ?? 0) + count;
    }
    for (const [label, entry, z] of receipt.dispatches) {
      countDispatch(gpu.compute, label, z);
      countDispatch(gpu.computeEntries, entry, z);
    }
    for (const [entry, dispatches] of Object.entries(receipt.dispatchZ)) (frame.dispatchZ[entry] ??= []).push(...dispatches);
    wave.instancedDraws.push(...receipt.instancedDraws);
    wave.froxelStages.push(...receipt.froxelStages);
    if (receipt.csmLayerViews.size) {
      let layers = frameCsmLayers.get(frame);
      if (!layers) frameCsmLayers.set(frame, layers = new Set());
      for (const layer of receipt.csmLayerViews) layers.add(layer);
      wave.csmLayers = layers.size;
    }
    for (const key of ["localFogBytes", "lighting", "taa", "skinJoints"]) {
      if (Object.hasOwn(receipt, key)) wave[key] = receipt[key];
    }
  }

  const computePass = globalThis.GPUComputePassEncoder?.prototype;
  const renderPass = globalThis.GPURenderPassEncoder?.prototype;
  const currentPipeline = new WeakMap();
  for (const prototype of [computePass, renderPass]) {
    wrap(prototype, "setPipeline", (native) => function (pipeline) {
      const result = native.call(this, pipeline);
      currentPipeline.set(this, pipeline);
      return result;
    });
  }
  const currentGroup = new WeakMap();
  const cloudGroups = new WeakMap();
  const uniforms = new WeakMap();
  const exposureGroups = new WeakMap();
  const effects = new WeakMap();
  const steadyLabels = new Set([particleLabel, "evolve_spectrum", "ifft_rows", "ifft_cols", "pack_ocean_maps",
    "build_histogram", "adapt_exposure", "update_foam"]);
  wrap(computePass, "dispatchWorkgroups", (native) => function (x, y, z = 1) {
    const result = Reflect.apply(native, this, arguments);
    const pipeline = currentPipeline.get(this);
    if (pipeline?.label) observe(() => {
      const { label, entryPoint, shader } = computePipelines.get(pipeline) ?? { label: pipeline.label };
      const key = `${label}:${entryPoint ?? ""}`;
      if (wave11) {
        const receipt = wave11Encoders.get(wave11ComputePasses.get(this));
        if (receipt) {
          receipt.dispatches.push([label, key, z]);
          const waveKey = shader?.startsWith("froxel ") ? shader : label === particle2dLabel ? key : null;
          if (waveKey) (receipt.dispatchZ[waveKey] ??= []).push([x, y, z]);
          if (waveKey === "froxel injection" || waveKey === "froxel integration") receipt.froxelStages.push(waveKey);
        }
        return;
      }
      countDispatch(gpu.compute, label, z);
      countDispatch(gpu.computeEntries, key, z);
      if (!activeFrame) return;
      if (steadyLabels.has(label)) (activeFrame.dispatchZ[key] ??= []).push(z);
      const group = currentGroup.get(this);
      const cloud = cloudGroups.get(group);
      if (entryPoint === "resolve_history" && cloud) {
        const { uniform, ...views } = cloud;
        const params = uniforms.get(uniform);
        if (!params) return failure("cloud uniform", "Missing VolumeView upload for resolve_history");
        activeFrame.clouds.push({ ...views, ...params });
      }
      if (entryPoint === "adapt_exposure") activeEffects().exposure.push(exposureGroups.get(group));
    });
    return result;
  });
  wrap(renderPass, "drawIndirect", (native) => function (buffer, offset) {
    const result = native.call(this, buffer, offset);
    const label = currentPipeline.get(this)?.label;
    if (wave11) {
      const receipt = wave11Encoders.get(renderPasses.get(this)?.encoder);
      if (receipt) {
        if (label) receipt.indirect[label] = (receipt.indirect[label] ?? 0) + 1;
        if (buffer.label === particle2dArgs) receipt.particle = { buffer, offset };
      }
    } else if (label) {
      gpu.indirect[label] = (gpu.indirect[label] ?? 0) + 1;
      if (activeFrame) activeFrame.indirect[label] = (activeFrame.indirect[label] ?? 0) + 1;
      if (activeFrame && label === particleLabel && particleBuffers.has(buffer)) activeEffects().particles.set(buffer, offset);
    }
    return result;
  });

  function activeEffects() {
    if (!effects.has(activeFrame)) effects.set(activeFrame, { exposure: [], particles: new Map() });
    return effects.get(activeFrame);
  }
  async function readEffects(buffer, frame) {
    try {
      await buffer.mapAsync(GPUMapMode.READ);
      const bytes = new DataView(buffer.getMappedRange());
      // Two Rgba32Float exposure texels, followed by the particle Indirect struct prefix.
      frame.exposure = [0, 16].map((offset) => ({ multiplier: bytes.getFloat32(offset, true), ev: bytes.getFloat32(offset + 4, true) }));
      frame.particleOutput = { vertices: bytes.getUint32(32, true), live: bytes.getUint32(36, true),
        virtualFrame: bytes.getUint32(52, true), emitted: bytes.getUint32(56, true), spawned: bytes.getUint32(60, true) };
    } finally {
      buffer.destroy();
    }
  }

  async function readParticles2d(buffer, frame) {
    gpu.readbackPending = true;
    try {
      await buffer.mapAsync(GPUMapMode.READ);
      const bytes = new DataView(buffer.getMappedRange());
      try {
        frame.wave11.particleOutput = { vertices: bytes.getUint32(0, true), live: bytes.getUint32(4, true) };
      } finally {
        buffer.unmap();
      }
    } finally {
      gpu.readbackPending = false;
    }
  }

  if (wave11) {
    const renderPipelines = new WeakMap(), bindGroups = new WeakMap();
    const stagingUploads = new WeakMap(), textureIds = new WeakMap(), textureViews = new WeakMap();
    const particleReadbacks = new WeakMap();
    let nextTextureId = 0;
    wrap(globalThis.GPUTexture?.prototype, "createView", (native) => function (...args) {
      const view = Reflect.apply(native, this, args);
      const descriptor = args[0] ?? {};
      const { baseMipLevel = 0, baseArrayLayer = 0 } = descriptor;
      const dimension = descriptor.dimension ?? (this.dimension === "2d" && this.depthOrArrayLayers > 1 ? "2d-array" : this.dimension);
      const mipLevelCount = descriptor.mipLevelCount ?? (this.mipLevelCount - baseMipLevel);
      const arrayLayerCount = descriptor.arrayLayerCount ?? (dimension === "cube" ? 6 :
        dimension === "2d-array" || dimension === "cube-array" ? this.depthOrArrayLayers - baseArrayLayer : 1);
      textureViews.set(view, { texture: this, baseMipLevel, baseArrayLayer, mipLevelCount, arrayLayerCount });
      return view;
    });
    function subresourceKey(view, singleDepthLayer = false) {
      const subresource = textureViews.get(view);
      if (!subresource) return;
      const { texture, baseMipLevel, baseArrayLayer, mipLevelCount, arrayLayerCount } = subresource;
      if (!textureIds.has(texture)) textureIds.set(texture, ++nextTextureId);
      const base = `${textureIds.get(texture)}:${baseArrayLayer}:${baseMipLevel}`;
      return singleDepthLayer ? base : `${base}:${mipLevelCount}:${arrayLayerCount}`;
    }
    for (const method of ["createRenderPipeline", "createRenderPipelineAsync"]) {
      wrap(devicePrototype, method, (native) => function (descriptor) {
        const remember = (pipeline) => {
          renderPipelines.set(pipeline, { vertex: descriptor.vertex?.module?.label,
            fragment: descriptor.fragment?.entryPoint });
          return pipeline;
        };
        const pipeline = native.call(this, descriptor);
        return method.endsWith("Async") ? pipeline.then(remember) : remember(pipeline);
      });
    }
    wrap(devicePrototype, "createBindGroup", (native) => function (descriptor) {
      const group = native.call(this, descriptor);
      const label = descriptor.layout?.label === "nara_3d_stock_scene_color" ? descriptor.layout.label : descriptor.label;
      if (["fs_tier0", "fs_tier1", "nara_3d_pbr_view", "nara_skin_2d_palette", "nara_3d_stock_scene_color"].includes(label)) {
        bindGroups.set(group, { label,
          entries: new Map(Array.from(descriptor.entries, ({ binding, resource }) => [binding, resource])) });
      }
      return group;
    });
    const encoderPrototype = globalThis.GPUCommandEncoder?.prototype;
    wrap(encoderPrototype, "beginComputePass", (native) => function (...args) {
      const pass = Reflect.apply(native, this, args);
      if (wave11Encoders.has(this)) wave11ComputePasses.set(pass, this);
      return pass;
    });
    wrap(encoderPrototype, "beginRenderPass", (native) => function (descriptor) {
      const pass = native.call(this, descriptor);
      const receipt = wave11Encoders.get(this);
      if (receipt) {
        renderPasses.set(pass, { target: descriptor.colorAttachments?.[0]?.view, groups: [],
          label: descriptor.label, encoder: this });
        if (descriptor.label === "nara_3d_shadow_cascade") {
          const layer = subresourceKey(descriptor.depthStencilAttachment?.view, true);
          if (layer) receipt.csmLayerViews.add(layer);
        }
      }
      return pass;
    });
    wrap(renderPass, "setBindGroup", (native) => function (index, group, ...args) {
      const result = native.call(this, index, group, ...args);
      const pass = renderPasses.get(this);
      if (pass) pass.groups[index] = bindGroups.get(group);
      return result;
    });
    wrap(bufferPrototype, "unmap", (native) => function () {
      const upload = mappedUploads.get(this);
      if (upload) {
        mappedUploads.delete(this);
        const data = new DataView(upload.range.slice(0));
        stagingUploads.set(this, [{ offset: upload.offset, size: data.byteLength, data }]);
      }
      return native.call(this);
    });
    wrap(encoderPrototype, "copyBufferToBuffer", (native) => function (source, from, destination, to, size) {
      const result = Reflect.apply(native, this, arguments);
      const receipt = wave11Encoders.get(this);
      if (receipt) {
        const length = size ?? source.size - from;
        const data = uploadedRange(receipt.uploads, source, from, length);
        let copies = receipt.uploads.get(destination);
        if (!copies) receipt.uploads.set(destination, copies = []);
        copies.push({ offset: to, size: length, data });
        if (destination.label === "froxel local volumes") receipt.localFogBytes = length;
      }
      return result;
    });
    function uploadedRange(uploads, buffer, offset, size) {
      if (!buffer || !(size > 0)) return;
      const copies = uploads.get(buffer) ?? stagingUploads.get(buffer);
      const end = offset + size;
      const copy = copies?.findLast((slice) => slice.offset < end && slice.offset + slice.size > offset);
      if (!copy?.data || offset < copy.offset || end > copy.offset + copy.size) return;
      return new DataView(copy.data.buffer, copy.data.byteOffset + offset - copy.offset, size);
    }
    function bindingSize(binding) {
      return binding?.size ?? ((binding?.buffer?.size ?? 0) - (binding?.offset ?? 0));
    }
    function boundUpload(uploads, binding) {
      return uploadedRange(uploads, binding?.buffer, binding?.offset ?? 0, bindingSize(binding));
    }
    function readFroxelLights(uploads, group) {
      const lights = boundUpload(uploads, group?.entries.get(1));
      const cluster = boundUpload(uploads, group?.entries.get(13));
      if (!lights || !cluster || lights.byteLength % 160 !== 0 || cluster.byteLength % 4 !== 0) return;
      const records = [];
      for (let base = 0; base < lights.byteLength; base += 160) {
        const radiance = [32, 36, 40].map((offset) => lights.getFloat32(base + offset, true));
        records.push({ kind: lights.getUint32(base + 44, true), radiance,
          shadowTile: lights.getUint32(base + 52, true), cookieLayer: lights.getUint32(base + 60, true),
          cookieIntensity: lights.getFloat32(base + 76, true),
          cookieExtent: [120, 124].map((offset) => lights.getUint32(base + offset, true)) });
      }
      const clusterWords = cluster.byteLength / 4;
      const firstIndex = cluster.getUint32(0, true);
      if (firstIndex < 2 || firstIndex >= clusterWords) return;
      // The last light header marks the end of the light indices, before any probe table.
      const endIndex = cluster.getUint32((firstIndex - 1) * 4, true);
      if (endIndex <= firstIndex || endIndex > clusterWords) return;
      const clusteredKinds = new Set();
      for (let index = firstIndex; index < endIndex; index += 1) {
        const light = records[cluster.getUint32(index * 4, true)];
        if (!light) return;
        clusteredKinds.add(light.kind);
      }
      return { records, clusterWords, clusteredKinds: [...clusteredKinds].sort(),
        shadow: group.entries.has(4), cookieAtlas: group.entries.has(15) };
    }
    for (const method of ["draw", "drawIndexed"]) {
      wrap(renderPass, method, (native) => function (count, instances = 1) {
        const result = Reflect.apply(native, this, arguments);
        const pass = renderPasses.get(this);
        const wave = wave11Encoders.get(pass?.encoder);
        const pipeline = currentPipeline.get(this);
        if (!count || !instances || !wave || !pipeline) return result;
        observe(() => {
          const { vertex, fragment } = renderPipelines.get(pipeline) ?? {};
          const add = (name) => { wave.draws[name] = (wave.draws[name] ?? 0) + 1; };
          if (["fs_sharpen", "fs_ssr"].includes(fragment)) add(fragment);
          if (fragment === "fs_tier0" || fragment === "fs_tier1") {
            add("reconstruct");
            const group = pass.groups[0]?.entries;
            if (group?.has(7) && pass.target) wave.taa = { input: subresourceKey(group.get(2)),
              previous: subresourceKey(group.get(7)), current: subresourceKey(pass.target) };
          }
          if (pipeline.label === "froxel lighting") {
            add("froxelLighting");
            wave.froxelStages.push(pipeline.label);
            wave.lighting = readFroxelLights(wave.uploads, pass.groups[0]);
          }
          if (pipeline.label === "froxel composite") {
            add("froxelComposite");
            wave.froxelStages.push(pipeline.label);
          }
          if (pass.label === "nara_3d_motion_vectors") add("motionVectors");
          if (pass.label === "nara_3d_shadow_cascade") add("csm");
          if (method === "drawIndexed" && pass.label === "nara_3d_transparent" &&
            pass.groups[3]?.label === "nara_3d_stock_scene_color" && pass.groups[3].entries.has(2)) add("transmission");
          if (method === "drawIndexed" && pass.label === "nara_3d_opaque_sky" && instances > 1) {
            wave.instancedDraws.push({ indices: count, instances });
          }
          if (method === "drawIndexed" && vertex === "nara_skin_2d_vertex") {
            add("skin2d");
            const palette = pass.groups.find((group) => group?.label === "nara_skin_2d_palette")?.entries.get(0);
            wave.skinJoints = bindingSize(palette) / 32;
          }
        });
        return result;
      });
    }
    wrap(devicePrototype, "createCommandEncoder", (native) => function (...args) {
      const encoder = Reflect.apply(native, this, args);
      wave11Encoders.set(encoder, { device: this, draws: stats(), instancedDraws: [], csmLayerViews: new Set(),
        dispatches: [], dispatchZ: stats(), indirect: stats(), froxelStages: [], uploads: new WeakMap() });
      return encoder;
    });
    wrap(encoderPrototype, "finish", (native) => function (...args) {
      const receipt = wave11Encoders.get(this);
      let readback;
      if (receipt?.particle && receipt.device === canvasDevices.get(wave11Canvas)) {
        const { device, particle } = receipt;
        readback = particleReadbacks.get(device);
        if (!readback) {
          readback = device.createBuffer({ label: wave11ReadbackLabel, size: 8,
            usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
          particleReadbacks.set(device, readback);
        }
        this.copyBufferToBuffer(particle.buffer, particle.offset, readback, 0, 8);
      }
      const command = Reflect.apply(native, this, args);
      if (receipt) {
        wave11Encoders.delete(this);
        const { uploads, particle, ...telemetry } = receipt;
        wave11Commands.set(command, { ...telemetry, readback });
      }
      return command;
    });
  }

  if (waves) {
    const textureViews = new WeakMap();
    const viewIds = new WeakMap();
    let nextViewId = 0;
    wrap(globalThis.GPUTexture?.prototype, "createView", (native) => function (...args) {
      const view = Reflect.apply(native, this, args);
      if (this.format === "rgba32float" && this.width === 1 && this.height === 1) textureViews.set(view, this);
      return view;
    });
    wrap(devicePrototype, "createBindGroup", (native) => function (descriptor) {
      const group = native.call(this, descriptor);
      if (descriptor.label === "nara_volumetric_clouds" || descriptor.label === "nara_auto_exposure") observe(() => {
        const entries = new Map(Array.from(descriptor.entries, ({ binding, resource }) => [binding, resource]));
        if (descriptor.label === "nara_auto_exposure") exposureGroups.set(group, textureViews.get(entries.get(4)));
        const geometryBinding = entries.get(7) ? 7 : entries.get(6) ? 6 : null;
        if (descriptor.label !== "nara_volumetric_clouds" || geometryBinding === null ||
          ![0, 2, 3, 8, 9].every((binding) => entries.get(binding))) return;
        const id = (binding) => {
          const view = entries.get(binding);
          if (!viewIds.has(view)) viewIds.set(view, ++nextViewId);
          return viewIds.get(view);
        };
        cloudGroups.set(group, { uniform: entries.get(0).buffer, raw: id(2), current: id(3),
          geometry: id(geometryBinding), previous: id(8), previousGeometry: id(9) });
      });
      return group;
    });
    wrap(computePass, "setBindGroup", (native) => function (index, group, ...args) {
      const result = native.call(this, index, group, ...args);
      if (index === 0) currentGroup.set(this, group);
      return result;
    });
    wrap(bufferPrototype, "unmap", (native) => function () {
      const upload = mappedUploads.get(this)?.range;
      if (upload) {
        mappedUploads.delete(this);
        uniforms.delete(this);
        if (upload.byteLength >= cloudUniformSize) {
          // CloudUniform starts with VolumeView. Read the staging bytes before unmap detaches them.
          const bytes = new DataView(upload);
          uniforms.set(this, { viewportX: bytes.getFloat32(128, true), historyWeight: bytes.getFloat32(324, true),
            frame: bytes.getUint32(336, true), historyValid: bytes.getUint32(340, true) });
        }
      }
      return native.call(this);
    });
    const encoderPrototype = globalThis.GPUCommandEncoder?.prototype;
    wrap(encoderPrototype, "copyBufferToBuffer", (native) => function (source, from, destination, to, size) {
      const result = Reflect.apply(native, this, arguments);
      // Follow both encoded copies (frame-ring staging to upload, then upload to the bound uniform).
      if (activeFrame && size >= cloudUniformSize && from === 0 && to === 0 && uniforms.has(source)) {
        uniforms.set(destination, uniforms.get(source));
      }
      return result;
    });
  }

  const ports = new WeakMap();
  if (globalThis.AudioWorkletNode) observe(() => {
    globalThis.AudioWorkletNode = new Proxy(globalThis.AudioWorkletNode, {
      construct(target, args, newTarget) {
        const node = Reflect.construct(target, args, newTarget);
        if (args[1] === "nara-pcm-sink") observe(() => {
          audio.worklets += 1;
          const pending = new Map();
          ports.set(node.port, pending);
          node.addEventListener("processorerror", () => failure("AudioWorklet", "PCM processor failed"));
          let underruns = 0, lastAudibleUnderruns = 0;
          node.port.addEventListener("message", ({ data }) => observe(() => {
            // NaraPcmSink reports [sequence, partial frame offset OR returned stereo PCM,
            // cumulative underrun frames]. Credits precede progress for the next sequence.
            const [sequence, value, silent] = data;
            const returned = value instanceof Float32Array;
            const chunk = pending.get(sequence);
            if (live) {
              if (!Number.isSafeInteger(silent) || silent < underruns) throw new Error("Invalid PCM underrun counter");
              audio.rate = node.context.sampleRate;
              const gap = silent - underruns;
              underruns = silent;
              audio.underrunFrames += gap;
              audio.quietFrames += gap;
              audio.outputFrames += gap;
              const end = returned ? value.length / 2 : value;
              // A drained ring can report the next sequence before it is posted.
              if (!returned && end === 0) return;
              const pcm = returned ? value : chunk?.pcm;
              const start = chunk?.offset ?? 0;
              if (!pcm || !Number.isSafeInteger(end) || end < start || end > pcm.length / 2) {
                throw new Error("Invalid PCM progress");
              }
              for (let i = 2 * start; i < 2 * end; i += 2) {
                if (Math.max(Math.abs(pcm[i]), Math.abs(pcm[i + 1])) > 0.0001) {
                  // Allow zero crossings within the cue, never a worklet starvation gap.
                  if (!audio.audibleFrames || audio.quietFrames >= audio.rate * 0.01 ||
                      lastAudibleUnderruns !== audio.underrunFrames) audio.bursts++;
                  lastAudibleUnderruns = audio.underrunFrames;
                  audio.audibleFrames++;
                  audio.quietFrames = 0;
                } else audio.quietFrames++;
              }
              audio.outputFrames += end - start;
              if (chunk) chunk.offset = end;
            }
            if (returned) {
              if (chunk?.audible) audio.audibleChunks++;
              pending.delete(sequence);
            }
          }));
        });
        return node;
      },
    });
  });
  wrap(globalThis.MessagePort?.prototype, "postMessage", (native) => function (message, ...rest) {
    const pending = ports.get(this);
    if (pending && message?.[1] instanceof Float32Array) observe(() => {
      let peak = 0;
      for (const sample of message[1]) peak = Math.max(peak, Math.abs(sample));
      // The post transfers ownership. Keep only in-flight buffers for partial progress.
      const audible = peak > 0.0001;
      if (live || audible) pending.set(message[0], { audible, offset: message[2] ?? 0,
        pcm: live ? message[1].slice() : undefined });
      if (audible) audio.peak = Math.max(audio.peak, peak);
    });
    return native.call(this, message, ...rest);
  });
}
