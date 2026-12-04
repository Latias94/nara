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
        this.progress = [0, 0];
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
        for (let frame = 0; frame < left.length; frame++) {
            if (this.count === 0) {
                left[frame] = 0;
                right[frame] = 0;
                this.underrunFrames++;
                continue;
            }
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
        if (this.offset !== 0 && this.count !== 0) {
            const sequence = this.ring[this.read].message[0];
            const offset = this.offset / 2;
            const cursor = sequence * (this.samples / 2) + offset;
            if (cursor > this.reported) {
                this.progress[0] = sequence;
                this.progress[1] = offset;
                this.port.postMessage(this.progress);
                this.reported = cursor;
            }
        }
        return true;
    }
}

registerProcessor("nara-pcm-sink", NaraPcmSink);
