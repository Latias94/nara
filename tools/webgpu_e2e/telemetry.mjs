// Serialized into Page.addScriptToEvaluateOnNewDocument. All dependencies live in the page.
export function installTelemetry(waves, baselineFrame) {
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
  if (waves) {
    Object.assign(gpu, { frames: [], engineCompleted: 0, engineFailed: 0 });
    Object.assign(api, {
      grade: false,
      freeze: false,
      lastFrame: baselineFrame,
      beginFrame: (frame, pendingBefore) => {
        if (activeFrame || frame !== gpu.frames.length) failure("frame", `Unexpected frame ${frame}`);
        activeFrame = { frame, pendingBefore, raf: state.raf, views: [], clouds: [],
          dispatchZ: stats(), indirect: stats() };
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
  function adapterInfo(adapter) {
    const { vendor, architecture, device, description, isFallbackAdapter } = adapter.info;
    const limits = Object.fromEntries(Object.keys(Object.getPrototypeOf(adapter.limits))
      .filter((key) => typeof adapter.limits[key] === "number").map((key) => [key, adapter.limits[key]]));
    return { vendor, architecture, device, description,
      isFallbackAdapter: isFallbackAdapter ?? adapter.isFallbackAdapter, limits };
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
  const cloudUniformSize = 560;
  const particleBuffers = new WeakSet();
  const readbacks = new WeakMap();
  wrap(globalThis.GPUCanvasContext?.prototype, "configure", (native) => function (config) {
    const result = native.call(this, config);
    if (this.canvas.id === "nara-canvas") observe(() => {
      canvasDevices.set(this, config.device);
      const adapter = adapters.get(config.device);
      if (!adapter) return failure("canvas adapter", "Configured GPUDevice has no observed GPUAdapter");
      gpu.canvasAdapter = adapterInfo(adapter);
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
    const buffer = native.call(this, particleArgs ? { ...descriptor, usage: descriptor.usage | GPUBufferUsage.COPY_SRC } : descriptor);
    if (particleArgs) particleBuffers.add(buffer);
    if (descriptor.label === "nara_submission_proof") nextProof.set(this.queue, buffer);
    return buffer;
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
          void readEffects(readback, frame).catch((error) => failure("effect readback", error));
          return;
        }
        failure("effect readback", `Missing readback for frame ${frame.frame}`);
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
    if (waves && this.label === "nara_frame_upload") mappedUploads.set(this, range);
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
    computePipelines.set(pipeline, { label: descriptor.label ?? pipeline.label, entryPoint: descriptor.compute?.entryPoint });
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
      const { label, entryPoint } = computePipelines.get(pipeline) ?? { label: pipeline.label };
      const key = `${label}:${entryPoint ?? ""}`;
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
    if (label) {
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
        virtualFrame: bytes.getUint32(48, true), emitted: bytes.getUint32(52, true), spawned: bytes.getUint32(56, true) };
    } finally {
      buffer.destroy();
    }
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
