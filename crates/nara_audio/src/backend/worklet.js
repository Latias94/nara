class NaraPcmSink extends AudioWorkletProcessor {
    constructor(options) {
        super();
        const [capacity, samples, first] = options.processorOptions;
        this.ring = Array.from({ length: capacity }, () => ({ message: null, transfer: [null] }));
        this.samples = samples;
        this.next = first;
        this.read = 0;
        this.write = 0;
        this.count = 0;
        this.offset = 0;
        this.underrunFrames = 0;
        this.underrunCount = 0;
        this.starved = false;
        // Allocate exclusive elements now so the first render never detaches a
        // copy-on-write array literal. MessagePort.postMessage still performs a
        // structured clone inside the browser, outside JS allocation control.
        this.progress = new Array(5);
        this.progress[0] = 0;
        this.progress[1] = 0;
        this.progress[2] = 0;
        this.progress[3] = 0;
        this.progress[4] = 0;
        this.reported = -1;
        this.port.onmessage = ({ data }) => {
            if (this.count === capacity || data[0] !== this.next ||
                !(data[1] instanceof Float32Array) || data[1].length !== this.samples) {
                return;
            }
            const slot = this.ring[this.write];
            if (this.next === first) {
                this.offset = Math.min(Math.max(data[2] || 0, 0) * 2, samples - 2);
            }
            slot.message = data;
            slot.transfer[0] = data[1].buffer;
            this.next++;
            this.count++;
            this.write = (this.write + 1) % capacity;
        };
    }

    process(_inputs, outputs) {
        const output = outputs[0];
        if (!output || output.length !== 2) {
            return true;
        }
        const left = output[0];
        const right = output[1];
        const episodes = this.underrunCount;
        for (let frame = 0; frame < left.length; frame++) {
            if (this.count === 0) {
                left[frame] = 0;
                right[frame] = 0;
                if (!this.starved) {
                    this.underrunCount++;
                    this.starved = true;
                }
                this.underrunFrames++;
                continue;
            }
            this.starved = false;
            const slot = this.ring[this.read];
            const samples = slot.message[1];
            left[frame] = samples[this.offset++];
            right[frame] = samples[this.offset++];
            if (this.offset === this.samples) {
                slot.message[2] = this.underrunFrames;
                this.port.postMessage(slot.message, slot.transfer);
                slot.message = null;
                slot.transfer[0] = null;
                this.offset = 0;
                this.count--;
                this.read = (this.read + 1) % this.ring.length;
            }
        }
        const sequence = this.next - this.count;
        const offset = this.offset / 2;
        const cursor = sequence * (this.samples / 2) + offset;
        // No periodic traffic while the consumer is stalled. A PCM credit or the
        // first silent quantum of a starvation episode is required for progress.
        if (cursor > this.reported || episodes !== this.underrunCount) {
            this.progress[0] = sequence;
            this.progress[1] = offset;
            this.progress[2] = this.underrunFrames;
            this.progress[3] = this.underrunCount;
            this.progress[4] = (this.count * this.samples - this.offset) / 2;
            this.port.postMessage(this.progress);
            this.reported = cursor;
        }
        return true;
    }
}

registerProcessor("nara-pcm-sink", NaraPcmSink);
