// Serialized into Page.addScriptToEvaluateOnNewDocument. All dependencies live in the page.
export function installTelemetry(scenario, baselineFrame) {
  const waves = scenario === "waves_10b_10e", wave11 = scenario === "wave11";
  const stats = () => Object.create(null);
  const audio = { gestures: 0, worklets: 0, audibleChunks: 0, peak: 0 };
  const gpu = { adapters: [], submitted: 0, completed: 0, peakInFlight: 0,
    compute: stats(), computeEntries: stats(), indirect: stats() };
  const state = { ready: 0, raf: 0, collisions: 0, audio, gpu, errors: [] };
  const observe = (callback) => {
    try { callback(); }
    catch (error) { failure("telemetry", error); }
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
  if (waves || wave11) {
    Object.assign(gpu, { frames: [], engineCompleted: 0, engineFailed: 0 });
    Object.assign(api, {
      grade: false,
      freeze: false,
      lastFrame: baselineFrame,
      beginFrame: (frame, pendingBefore) => {
        if (activeFrame || frame !== gpu.frames.length) failure("frame", `Unexpected frame ${frame}`);
        activeFrame = { frame, pendingBefore, raf: state.raf, dispatchZ: stats(), indirect: stats() };
        if (waves) Object.assign(activeFrame, { views: [], clouds: [] });
        if (wave11) activeFrame.wave11 = { draws: stats(), instancedDraws: [], csmLayers: 0 };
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
  const readbacks = new WeakMap();
  const particleDraws2d = new WeakMap();
  const renderPasses = new WeakMap();
  wrap(globalThis.GPUCanvasContext?.prototype, "configure", (native) => function (config) {
    const result = native.call(this, config);
    if (this.canvas.id === "nara-canvas") observe(() => {
      canvasDevices.set(this, config.device);
      const adapter = adapters.get(config.device);
      if (!adapter) return failure("canvas adapter", "Configured GPUDevice has no observed GPUAdapter");
      gpu.canvasAdapter = adapterInfo(adapter);
      if (wave11) gpu.deviceLimits = limitsOf(config.device.limits);
    });
    return result;
  });
  wrap(globalThis.GPUCanvasContext?.prototype, "getCurrentTexture", (native) => function () {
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
    const start = performance.now();
    const result = native.call(this, commands);
    const proof = nextProof.get(this);
    nextProof.delete(this);
    if (proof && acquired.delete(this)) {
      const frame = activeFrame;
      proofs.set(proof, { submittedAt: start, frame, reading: false });
      gpu.submitted += 1;
      gpu.peakInFlight = Math.max(gpu.peakInFlight, gpu.submitted - gpu.completed);
      if (frame) observe(() => {
        if (frame.submitted) return failure("frame proof", `Multiple canvas submissions for frame ${frame.frame}`);
        frame.submitted = true;
        for (const command of commands) {
          const readback = readbacks.get(command);
          if (!readback) continue;
          readbacks.delete(command);
          const read = wave11 ? readParticles2d : readEffects;
          void read(readback, frame).catch((error) => failure("effect readback", error));
          return;
        }
        if (waves) failure("effect readback", `Missing readback for frame ${frame.frame}`);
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
    if ((waves || wave11) && this.label === "nara_frame_upload") mappedUploads.set(this, range);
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
      countDispatch(gpu.compute, label, z);
      countDispatch(gpu.computeEntries, key, z);
      if (!activeFrame) return;
      if (wave11) {
        const waveKey = shader?.startsWith("froxel ") ? shader : label === particle2dLabel ? key : null;
        if (waveKey) (activeFrame.dispatchZ[waveKey] ??= []).push([x ?? 1, y ?? 1, z]);
        return;
      }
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
    if (label) {
      gpu.indirect[label] = (gpu.indirect[label] ?? 0) + 1;
      if (activeFrame) activeFrame.indirect[label] = (activeFrame.indirect[label] ?? 0) + 1;
      if (activeFrame && label === particleLabel && particleBuffers.has(buffer)) activeEffects().particles.set(buffer, offset);
    }
    const pass = renderPasses.get(this);
    if (wave11 && activeFrame && pass?.frame === activeFrame && buffer.label === particle2dArgs) {
      particleDraws2d.set(pass.encoder, { buffer, offset });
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
        virtualFrame: bytes.getUint32(48, true), emitted: bytes.getUint32(52, true), spawned: bytes.getUint32(56, true) };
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
    const uploads = new WeakMap(), textureIds = new WeakMap(), encoders = new WeakMap();
    let nextTextureId = 0, particleReadback;
    const textureId = (view) => {
      if (!textureIds.has(view)) textureIds.set(view, ++nextTextureId);
      return textureIds.get(view);
    };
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
      if (["nara_camera_post", "nara_3d_view", "nara_skin_2d_palette", "nara_3d_stock_scene_color"].includes(label)) {
        bindGroups.set(group, { label,
          entries: new Map(Array.from(descriptor.entries, ({ binding, resource }) => [binding, resource])) });
      }
      return group;
    });
    const encoderPrototype = globalThis.GPUCommandEncoder?.prototype;
    wrap(encoderPrototype, "beginRenderPass", (native) => function (descriptor) {
      const pass = native.call(this, descriptor);
      if (activeFrame) {
        renderPasses.set(pass, { target: descriptor.colorAttachments[0]?.view, groups: [],
          label: descriptor.label, frame: activeFrame, encoder: this });
        if (descriptor.label === "nara_3d_shadow_cascade" && descriptor.depthStencilAttachment?.view) {
          activeFrame.wave11.csmLayers += 1;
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
      const range = mappedUploads.get(this);
      if (range) {
        mappedUploads.delete(this);
        if (activeFrame) uploads.set(this, { frame: activeFrame, bytes: range.slice(0) });
      }
      return native.call(this);
    });
    wrap(encoderPrototype, "copyBufferToBuffer", (native) => function (source, from, destination, to, size) {
      const result = Reflect.apply(native, this, arguments);
      const upload = uploads.get(source);
      if (activeFrame && upload?.frame === activeFrame) uploads.set(destination, { ...upload, from, to, size });
      if (activeFrame && destination.label === "froxel local volumes") activeFrame.wave11.localFogBytes = size;
      return result;
    });
    function boundUpload(binding, frame) {
      const upload = uploads.get(binding?.buffer);
      const offset = (binding?.offset ?? 0) - upload?.to;
      if (upload?.frame !== frame || !binding?.size || offset < 0 || offset + binding.size > upload.size) return;
      return new DataView(upload.bytes, upload.from + offset, binding.size);
    }
    function readFroxelLights(frame, group) {
      const lights = boundUpload(group?.entries.get(1), frame);
      const cluster = boundUpload(group?.entries.get(13), frame);
      if (!lights || !cluster || lights.byteLength % 144 !== 0) return;
      const records = [];
      for (let base = 0; base < lights.byteLength; base += 144) {
        const radiance = [32, 36, 40].map((offset) => lights.getFloat32(base + offset, true));
        records.push({ kind: lights.getUint32(base + 44, true), radiance,
          shadowTile: lights.getUint32(base + 52, true), cookieLayer: lights.getUint32(base + 60, true),
          cookieIntensity: lights.getFloat32(base + 76, true),
          cookieExtent: [120, 124].map((offset) => lights.getUint32(base + offset, true)) });
      }
      const clusterWords = cluster.byteLength / 4;
      const firstIndex = cluster.getUint32(0, true);
      if (firstIndex < 2 || firstIndex >= clusterWords) return;
      const clusteredKinds = new Set();
      for (let index = firstIndex; index < clusterWords; index += 1) {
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
        const pipeline = currentPipeline.get(this);
        if (!count || !instances || !activeFrame || pass?.frame !== activeFrame || !pipeline) return result;
        observe(() => {
          const wave = activeFrame.wave11;
          const { vertex, fragment } = renderPipelines.get(pipeline) ?? {};
          const add = (name) => { wave.draws[name] = (wave.draws[name] ?? 0) + 1; };
          if (["fs_taa", "fs_sharpen", "fs_ssr"].includes(fragment)) add(fragment);
          if (fragment === "fs_taa") {
            const group = pass.groups[0]?.entries;
            if (group?.has(5) && pass.target) wave.taa = { input: textureId(group.get(1)),
              previous: textureId(group.get(5)), current: textureId(pass.target) };
          }
          if (pipeline.label === "froxel lighting") {
            add("froxelLighting");
            wave.lighting = readFroxelLights(activeFrame, pass.groups[0]);
          }
          if (pipeline.label === "froxel composite") add("froxelComposite");
          if (method === "drawIndexed" && pass.label === "nara_3d_motion_vectors") add("motionVectors");
          if (pass.label === "nara_3d_shadow_cascade") add("csm");
          if (method === "drawIndexed" && pass.label === "nara_3d_transparent" &&
            pass.groups[3]?.label === "nara_3d_stock_scene_color" && pass.groups[3].entries.has(2)) add("transmission");
          if (method === "drawIndexed" && pass.label === "nara_3d_opaque_sky" && instances > 1) {
            wave.instancedDraws.push({ indices: count, instances });
          }
          if (method === "drawIndexed" && vertex === "nara_skin_2d_vertex") {
            add("skin2d");
            const palette = pass.groups.find((group) => group?.label === "nara_skin_2d_palette")?.entries.get(0);
            wave.skinJoints = (palette?.size ?? ((palette?.buffer.size ?? 0) - (palette?.offset ?? 0))) / 32;
          }
        });
        return result;
      });
    }
    wrap(devicePrototype, "createCommandEncoder", (native) => function (...args) {
      const encoder = Reflect.apply(native, this, args);
      if (activeFrame) encoders.set(encoder, this);
      return encoder;
    });
    wrap(encoderPrototype, "finish", (native) => function (...args) {
      const device = encoders.get(this);
      const particle = device && particleDraws2d.get(this);
      if (particle) {
        particleReadback ??= device.createBuffer({ label: wave11ReadbackLabel, size: 8,
          usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
        this.copyBufferToBuffer(particle.buffer, particle.offset, particleReadback, 0, 8);
      }
      const command = Reflect.apply(native, this, args);
      if (particle) readbacks.set(command, particleReadback);
      return command;
    });
  }

  if (waves) {
    const textureViews = new WeakMap();
    const viewIds = new WeakMap();
    const encoders = new WeakMap();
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
        if (descriptor.label !== "nara_volumetric_clouds" || !entries.has(9)) return;
        const id = (binding) => {
          const view = entries.get(binding);
          if (!viewIds.has(view)) viewIds.set(view, ++nextViewId);
          return viewIds.get(view);
        };
        cloudGroups.set(group, { uniform: entries.get(0).buffer, raw: id(2), current: id(3),
          geometry: id(7), previous: id(8), previousGeometry: id(9) });
      });
      return group;
    });
    wrap(computePass, "setBindGroup", (native) => function (index, group, ...args) {
      const result = native.call(this, index, group, ...args);
      if (index === 0) currentGroup.set(this, group);
      return result;
    });
    wrap(bufferPrototype, "unmap", (native) => function () {
      const upload = mappedUploads.get(this);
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
      if (activeFrame && size === cloudUniformSize && from === 0 && to === 0) uniforms.set(destination, uniforms.get(source));
      return result;
    });
    wrap(devicePrototype, "createCommandEncoder", (native) => function (...args) {
      const encoder = Reflect.apply(native, this, args);
      if (activeFrame && encoder.label === "nara_frame") encoders.set(encoder, this);
      return encoder;
    });
    wrap(encoderPrototype, "finish", (native) => function (...args) {
      const device = encoders.get(this);
      let buffer;
      if (device) observe(() => {
        const { exposure, particles } = activeEffects();
        if (exposure.length !== 2 || exposure.some((texture) => !texture) || exposure[0] === exposure[1] || particles.size !== 1) {
          return failure("effect readback", `Expected two exposure textures and one particle args buffer on frame ${activeFrame.frame}`);
        }
        buffer = device.createBuffer({ label: "nara_e2e_readback", size: 60, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
        for (const [side, texture] of exposure.entries()) {
          this.copyTextureToBuffer({ texture }, { buffer, offset: side * 16 }, [1, 1, 1]);
        }
        const [[indirect, offset]] = particles;
        this.copyBufferToBuffer(indirect, offset, buffer, 32, 28);
      });
      const command = Reflect.apply(native, this, args);
      if (buffer) readbacks.set(command, buffer);
      return command;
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
          node.port.addEventListener("message", ({ data }) => {
            if (data?.[1] instanceof Float32Array && pending.delete(data[0])) audio.audibleChunks += 1;
          });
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
      if (peak > 0.0001) {
        pending.set(message[0], peak);
        audio.peak = Math.max(audio.peak, peak);
      }
    });
    return native.call(this, message, ...rest);
  });
}
