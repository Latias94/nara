const fs = require("node:fs");
const [bindingsPath, inputPath, outputPath] = process.argv.slice(2);
const byteLimit = 64 * 1024 * 1024;

function readBounded(path) {
    const file = fs.openSync(path, fs.constants.O_RDONLY | (fs.constants.O_NONBLOCK ?? 0));
    try {
        const stat = fs.fstatSync(file);
        if (!stat.isFile() || stat.size > byteLimit) {
            throw new Error("Replay input must be a regular file of at most 64 MiB");
        }
        const bytes = Buffer.alloc(stat.size);
        let offset = 0;
        while (offset < bytes.length) {
            const count = fs.readSync(file, bytes, offset, bytes.length - offset);
            if (count === 0) {
                throw new Error("Replay input changed while reading");
            }
            offset += count;
        }
        if (fs.readSync(file, Buffer.alloc(1), 0, 1) !== 0) {
            throw new Error("Replay input changed while reading");
        }
        return bytes;
    } finally {
        fs.closeSync(file);
    }
}

try {
    const input = readBounded(inputPath);
    const {nara_replay_run: run} = require(bindingsPath);
    if (typeof run !== "function") {
        throw new Error("Guest must export a wasm-bindgen nara_replay_run function");
    }
    const output = run(input);
    if (!(output instanceof Uint8Array) || output.length > byteLimit) {
        throw new Error("Guest must return replay JSON bytes of at most 64 MiB");
    }
    fs.writeFileSync(outputPath, output, { flag: "wx", mode: 0o600 });
} catch (error) {
    console.error(`Wasm replay: ${error.message}`);
    process.exitCode = 1;
}
