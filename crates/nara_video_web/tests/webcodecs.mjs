// Serve the inline module in browser.rs as /bridge.mjs on a loopback origin.
import * as bridge from './bridge.mjs';

export async function roundTrip() {
    // Preserve the canvas encoder's full-range BT.709/sRGB output. The short
    // codec string defaults to limited range when decoding a standalone chunk.
    const codec = 'vp09.00.10.08.01.01.13.01.01';
    if (!await bridge.probe(codec, 64, 64)) throw Error('VP9 unavailable');
    const canvas = new OffscreenCanvas(64, 64);
    const ctx = canvas.getContext('2d');
    ctx.fillStyle = '#c05020';
    ctx.fillRect(0, 0, 64, 64);
    let packet;
    const encoder = new VideoEncoder({
        output(chunk) {
            packet = new Uint8Array(chunk.byteLength);
            chunk.copyTo(packet);
        },
        error(error) { throw error; },
    });
    try {
        encoder.configure({codec, width:64, height:64, bitrate:100000, framerate:30});
        const input = new VideoFrame(canvas, {timestamp:33333});
        try { encoder.encode(input, {keyFrame:true}); }
        finally { input.close(); }
        await encoder.flush();
    } finally {
        if (encoder.state !== 'closed') encoder.close();
    }
    const state = bridge.create(codec, 64, 64);
    try {
        if (!bridge.send(state, true, 33333, 33333, packet)) throw Error('unexpected backpressure');
        bridge.drain(state);
        for(let n=0; n<500 && !state.done && !state.failed; ++n) {
            await new Promise(resolve => setTimeout(resolve, 10));
        }
        bridge.credit(state,0);
        if (bridge.receive(state)!==undefined || bridge.drain(state)) throw Error('credit overrun');
        bridge.credit(state,1);
        const frame = bridge.receive(state);
        if (frame?.timestamp !== 33333 || frame.displayWidth !== 64) throw Error('incorrect output');
        ctx.clearRect(0,0,64,64);
        ctx.drawImage(frame,0,0);
        const rgb = ctx.getImageData(32,32,1,1).data;
        if (![192,80,32].every((x,i)=>Math.abs(x-rgb[i])<=6)) throw Error('incorrect color '+rgb);
        if (bridge.revoked(state,frame)) throw Error('premature revocation');
        bridge.release(state,frame);
        if (!bridge.revoked(state,frame) || frame.codedWidth !== 0 || !bridge.drain(state)) throw Error('lease or EOS');
        return {codec, bytes:packet.length, pixel:Array.from(rgb), released:true};
    } finally {
        bridge.revoke(state);
    }
}
