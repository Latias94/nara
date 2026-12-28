import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../src/backend/worklet.js", import.meta.url), "utf8");

function harness(capacity = 4, chunkFrames = 4, first = 17) {
    const returned = [];
    const progress = [];
    let progressMessage;
    let Processor;
    let rendering = false;
    const guarded = (Constructor) => new Proxy(Constructor, {
        construct(target, args) {
            assert.ok(!rendering, "the render quantum must not create a buffer or array");
            return Reflect.construct(target, args);
        },
        apply(target, receiver, args) {
            assert.ok(!rendering, "the render quantum must not call an array constructor");
            return Reflect.apply(target, receiver, args);
        },
    });
    class AudioWorkletProcessor {
        port = {
            postMessage(message, transfer) {
                assert.ok(rendering);
                if (transfer === undefined) {
                    assert.equal(message.length, 5);
                    assert.equal(message, progressMessage ??= message);
                    progress.push(structuredClone(message));
                    return;
                }
                assert.equal(transfer[0], message[1].buffer);
                const sent = structuredClone(message, { transfer });
                assert.equal(message[1].byteLength, 0);
                returned.push(sent);
            },
        };
    }
    runInNewContext(source, {
        Array: guarded(Array),
        Float32Array: guarded(Float32Array),
        ArrayBuffer: guarded(ArrayBuffer),
        AudioWorkletProcessor,
        registerProcessor(name, implementation) {
            assert.equal(name, "nara-pcm-sink");
            Processor = implementation;
        },
    });
    const sink = new Processor({ processorOptions: [capacity, chunkFrames * 2, first] });
    const ring = sink.ring.slice();
    const transfers = ring.map((slot) => slot.transfer);
    return {
        returned,
        progress,
        sink,
        receive(sequence, samples, offset = 0) {
            const data = structuredClone([sequence, samples, offset], { transfer: [samples.buffer] });
            assert.equal(samples.byteLength, 0);
            sink.port.onmessage({ data });
        },
        quantum(length) {
            const left = new Float32Array(length).fill(NaN);
            const right = new Float32Array(length).fill(NaN);
            const outputs = [[left, right]];
            rendering = true;
            try {
                assert.equal(sink.process([], outputs), true);
            } finally {
                rendering = false;
            }
            for (const [index, slot] of ring.entries()) {
                assert.equal(sink.ring[index], slot);
                assert.equal(slot.transfer, transfers[index]);
            }
            return [[...left], [...right]];
        },
    };
}

test("worklet zero-fills underruns and recycles bounded stereo chunks by sequence", () => {
    const { receive, quantum, returned, progress, sink } = harness();
    const pcm = (value) => Float32Array.from(
        { length: 8 }, (_, index) => index % 2 ? -value : value,
    );
    assert.equal(sink.process([], [[]]), true);
    assert.deepEqual(quantum(3), [[0, 0, 0], [0, 0, 0]]);
    assert.equal(sink.underrunFrames, 3);
    receive(16, pcm(99));
    for (let sequence = 17; sequence <= 20; sequence++) {
        receive(sequence, pcm(sequence));
    }
    receive(21, pcm(99));
    assert.equal(sink.count, 4);
    assert.deepEqual(quantum(3), [[17, 17, 17], [-17, -17, -17]]);
    assert.equal(returned.length, 0);
    assert.deepEqual(progress, [[17, 0, 3, 1, 0], [17, 3, 3, 1, 13]]);
    assert.deepEqual(quantum(5), [[17, 18, 18, 18, 18], [-17, -18, -18, -18, -18]]);
    assert.deepEqual(returned.map(([sequence]) => sequence), [17, 18]);
    assert.equal(returned[0][2], 3);
    const recycled = returned[0][1];
    recycled.set(pcm(21));
    receive(21, recycled);
    assert.deepEqual(quantum(6), [[19, 19, 19, 19, 20, 20], [-19, -19, -19, -19, -20, -20]]);
    assert.deepEqual(quantum(8), [[20, 20, 21, 21, 21, 21, 0, 0], [-20, -20, -21, -21, -21, -21, 0, 0]]);
    assert.deepEqual(returned.map(([sequence]) => sequence), [17, 18, 19, 20, 21]);
    assert.equal(sink.underrunFrames, 5);
    assert.equal(sink.count, 0);
});

test("resuming a chunk starts at the last consumed frame", () => {
    const { receive, quantum, returned, progress } = harness();
    receive(17, new Float32Array([1, -1, 2, -2, 3, -3, 4, -4]), 2);
    assert.deepEqual(quantum(1), [[3], [-3]]);
    assert.deepEqual(progress, [[17, 3, 0, 0, 1]]);
    assert.deepEqual(quantum(1), [[4], [-4]]);
    assert.equal(returned[0][0], 17);
});

test("credits sustain up to 4096 frames with a two-quantum refill delay", () => {
    const state = readFileSync(new URL("../src/backend/web_state.rs", import.meta.url), "utf8");
    const frames = Number(/CHUNK_FRAMES: usize = ([\d_]+)/.exec(state)[1].replaceAll("_", ""));
    const capacity = Number(/PCM_CHUNKS: usize = (\d+)/.exec(state)[1]);
    for (const length of [256, 512, 1024, 4096]) {
        const { receive, quantum, returned, sink } = harness(capacity, frames, 0);
        let next = 0;
        for (; next < capacity; next++) {
            receive(next, new Float32Array(frames * 2).fill(1));
        }
        let recycled = 0;
        const eligible = [];
        for (let tick = 0; tick < 24; tick++) {
            for (; recycled < (eligible[tick - 2] ?? 0); recycled++) {
                receive(next++, returned[recycled][1]);
            }
            const [left, right] = quantum(length);
            assert.ok(left.every((frame) => frame === 1));
            assert.ok(right.every((frame) => frame === 1));
            eligible.push(returned.length);
        }
        assert.equal(sink.underrunFrames, 0);
    }
});

test("render loop only indexes existing arrays and posts preallocated messages", () => {
    const body = /\n    process\([^\n]+\) \{([\s\S]+?)\n    \}/.exec(source)[1];
    assert.doesNotMatch(body, /\b(?:new|function|class|return\s*\{|throw)\b|=>|\.\.\.|[`"']/);
    // Strip known indexing operations and control-flow blocks. An array/object literal,
    // destructuring initializer, or new method call must fail this check.
    const indexed = body.replace(/(?:\w|\])\[(?:\w+(?:\.\w+)*(?:\+\+)?|\d+)\]/g, "x");
    assert.doesNotMatch(indexed, /\[|(?:=|,|\(|:)\s*\{/);
    const calls = [...body.matchAll(/\b(\w+)\s*\(/g)].map((match) => match[1]);
    assert.ok(calls.every((name) => ["if", "for", "postMessage"].includes(name)));
    assert.deepEqual([...body.matchAll(/postMessage\(([^)]+)\)/g)].map((match) => match[1]), [
        "slot.message, slot.transfer",
        "this.progress",
    ]);
});

test("starvation reports are bounded until another PCM credit arrives", () => {
    const { receive, quantum, progress } = harness();
    receive(17, new Float32Array(8));
    quantum(4);
    quantum(3);
    for (let i = 0; i < 100; i++) quantum(4);
    assert.deepEqual(progress, [[18, 0, 0, 0, 0], [18, 0, 3, 1, 0]]);
    receive(18, new Float32Array(8));
    quantum(5);
    assert.deepEqual(progress.at(-1), [19, 0, 404, 2, 0]);
});

test("reports have private initialized storage before the first quantum", () => {
    const first = harness();
    const second = harness();
    assert.ok(source.includes("this.progress = new Array(5)"));
    const report = first.sink.progress;
    assert.deepEqual([...report], [0, 0, 0, 0, 0]);
    first.quantum(128);
    assert.equal(report, first.sink.progress);
    assert.deepEqual([...second.sink.progress], [0, 0, 0, 0, 0]);
});

test("Wasm target setter guards SendWrapper access before borrowing output", () => {
    const bridge = readFileSync(new URL("../src/backend/web.rs", import.meta.url), "utf8");
    const setter = bridge.split("fn set_target(")[1].split("fn startup_error(")[0];
    assert.match(setter, /if !self[.]output[.]valid[(][)] [{]\s*return None;\s*[}]\s*let mut output = self[.]output[.]try_borrow_mut/);
});

test("replacement begins at the acknowledged stereo frame and drains to bounded silence", () => {
    const { receive, quantum, returned, progress } = harness();
    receive(17, Float32Array.of(1,-1,2,-2,3,-3,4,-4), 2);
    assert.deepEqual(quantum(3), [[3,4,0],[-3,-4,0]]);
    assert.equal(returned.length, 1);
    const count = progress.length;
    for (let i = 0; i < 256; i++) {
        assert.ok(quantum(128).flat().every(x => x === 0));
    }
    assert.ok(progress.length <= count + 1);
});
