// Serialized into Page.addScriptToEvaluateOnNewDocument. All dependencies live in the page.
export function installTelemetry(waves) {
  const audio = { gestures: 0, worklets: 0, audibleChunks: 0, peak: 0 };
  const gpu = { adapters: [], submitted: 0, completed: 0, peakInFlight: 0, compute: {}, indirect: {} };
  const state = { ready: 0, raf: 0, collisions: 0, views: [[], []], audio, gpu, errors: [] };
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

  globalThis.__nara_e2e = {
    state,
    grade: false,
    player: (x) => { state.playerX = x; },
    collision: () => { state.collisions += 1; },
    view: (side, frame, reset, follows, shadow, wind) => {
      const samples = state.views[side];
      if (samples.length < 80) samples.push({ frame, reset, follows, shadow, wind, raf: state.raf });
    },
  };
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

  const queues = new WeakMap();
  wrap(globalThis.GPUAdapter?.prototype, "requestDevice", (native) => async function (...args) {
    const device = await Reflect.apply(native, this, args);
    observe(() => device.addEventListener("uncapturederror", (event) => failure("WebGPU", event.error)));
    void device.lost.then((info) => failure("WebGPU device lost", `${info.reason}: ${info.message}`));
    observe(() => {
      const limits = Object.fromEntries(Object.keys(Object.getPrototypeOf(this.limits))
        .filter((key) => typeof this.limits[key] === "number").map((key) => [key, this.limits[key]]));
      const { vendor, architecture, device: id, description, isFallbackAdapter } = this.info;
      gpu.adapters.push({ vendor, architecture, device: id, description,
        isFallbackAdapter: isFallbackAdapter ?? this.isFallbackAdapter, limits });
      queues.set(device, device.queue);
    });
    return device;
  });
  wrap(globalThis.GPUDevice?.prototype, "popErrorScope", (native) => async function (...args) {
    const error = await Reflect.apply(native, this, args);
    if (error) failure("WebGPU error scope", error);
    return error;
  });

  const canvasQueues = new WeakMap();
  const acquired = new WeakSet();
  const proofs = new WeakMap();
  const cloudFrames = [];
  const cloudViews = [];
  if (waves) gpu.cloudFrames = cloudFrames;
  let nextProof;
  wrap(globalThis.GPUCanvasContext?.prototype, "configure", (native) => function (config) {
    const result = native.call(this, config);
    observe(() => canvasQueues.set(this, queues.get(config.device) ?? config.device.queue));
    return result;
  });
  wrap(globalThis.GPUCanvasContext?.prototype, "getCurrentTexture", (native) => function () {
    const texture = native.call(this);
    observe(() => {
      if (canvasQueues.has(this)) acquired.add(canvasQueues.get(this));
      gpu.surface = [texture.width, texture.height];
    });
    return texture;
  });
  wrap(globalThis.GPUDevice?.prototype, "createBuffer", (native) => function (descriptor) {
    const buffer = native.call(this, descriptor);
    if (descriptor.label === "nara_submission_proof") nextProof = buffer;
    return buffer;
  });
  wrap(globalThis.GPUQueue?.prototype, "submit", (native) => function (commands) {
    const start = performance.now();
    const result = native.call(this, commands);
    if (nextProof && acquired.delete(this)) {
      proofs.set(nextProof, start);
      if (waves && cloudFrames.length < 80) {
        cloudFrames.push({ raf: state.raf, pendingBefore: gpu.submitted - gpu.completed, views: cloudViews.splice(0) });
      }
      gpu.submitted += 1;
      gpu.peakInFlight = Math.max(gpu.peakInFlight, gpu.submitted - gpu.completed);
    }
    cloudViews.length = 0;
    nextProof = undefined;
    return result;
  });
  wrap(globalThis.GPUBuffer?.prototype, "mapAsync", (native) => function (...args) {
    const done = Reflect.apply(native, this, args);
    // Observe the engine's own fence. Issuing another fence would alter the workload.
    const submittedAt = proofs.get(this);
    if (proofs.delete(this)) void done.then(() => {
      gpu.completed += 1;
      gpu.maxCompleteMs = Math.max(gpu.maxCompleteMs ?? 0, performance.now() - submittedAt);
    }, (error) => failure("frame proof", error));
    return done;
  });

  if (waves) {
    const viewIds = new WeakMap();
    const resolveGroups = new WeakMap();
    const currentGroup = new WeakMap();
    let nextViewId = 0;
    wrap(globalThis.GPUDevice?.prototype, "createBindGroup", (native) => function (descriptor) {
      const group = native.call(this, descriptor);
      if (descriptor.label === "nara_volumetric_clouds") observe(() => {
        const entries = new Map(Array.from(descriptor.entries, ({ binding, resource }) => [binding, resource]));
        if (!entries.has(9)) return;
        // resolve_history reads prior color and geometry and writes new color.
        const id = (binding) => {
          const view = entries.get(binding);
          if (!viewIds.has(view)) viewIds.set(view, ++nextViewId);
          return viewIds.get(view);
        };
        resolveGroups.set(group, { raw: id(2), current: id(3), geometry: id(7), previous: id(8), previousGeometry: id(9) });
      });
      return group;
    });
    wrap(globalThis.GPUComputePassEncoder?.prototype, "setBindGroup", (native) => function (index, group, ...args) {
      const result = native.call(this, index, group, ...args);
      if (index === 0) observe(() => currentGroup.set(this, resolveGroups.get(group)));
      return result;
    });
    wrap(globalThis.GPUComputePassEncoder?.prototype, "dispatchWorkgroups", (native) => function (...args) {
      const result = Reflect.apply(native, this, args);
      const bindings = currentGroup.get(this);
      if (bindings && cloudFrames.length < 80) cloudViews.push(bindings);
      return result;
    });
  }

  function observePipeline(prototype, command, notify) {
    const pipelines = new WeakMap();
    wrap(prototype, "setPipeline", (native) => function (pipeline) {
      const result = native.call(this, pipeline);
      observe(() => pipelines.set(this, pipeline.label));
      return result;
    });
    wrap(prototype, command, (native) => function (...args) {
      const result = Reflect.apply(native, this, args);
      const name = pipelines.get(this);
      if (name) observe(() => notify(name, args));
      return result;
    });
  }
  observePipeline(globalThis.GPUComputePassEncoder?.prototype, "dispatchWorkgroups", (name, [, , z = 1]) => {
    const stat = gpu.compute[name] ??= { dispatches: 0, maxZ: 0 };
    stat.dispatches += 1;
    stat.maxZ = Math.max(stat.maxZ, z);
  });
  observePipeline(globalThis.GPURenderPassEncoder?.prototype, "drawIndirect", (name) => {
    gpu.indirect[name] = (gpu.indirect[name] ?? 0) + 1;
  });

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
