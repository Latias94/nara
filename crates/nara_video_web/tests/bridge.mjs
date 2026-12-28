// Exercise the actual inline module with a deterministic callback scheduler.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
const source = readFileSync(new URL('../src/browser.rs',import.meta.url),'utf8');
const js = source.split('inline_js = r#"')[1].split('"#)]')[0];
const bridge = await import('data:text/javascript,'+encodeURIComponent(js));
let closed = 0;
function frame(){let disposed=false;return { close(){assert.equal(disposed,false);disposed=true;closed++} }}
globalThis.VideoDecoder = class {
  constructor(callbacks){this.callbacks=callbacks;this.decodeQueueSize=0}
  configure(){this.state='configured'}
  close(){this.state='closed'}
  flush(){return Promise.resolve()}
  decode(){this.decodeQueueSize++}
};
globalThis.EncodedVideoChunk=class{};
const first=bridge.create('vp09.00.10.08',16,16);
for(let i=0;i<8;i++)assert(bridge.send(first,true,i,1,new Uint8Array([0])));
assert.equal(bridge.send(first,true,9,1,new Uint8Array([0])),false);
for(let i=0;i<4;i++)first.decoder.callbacks.output(frame());
assert.equal(closed,1);
bridge.credit(first,1);
assert.equal(closed,3);
const issued=bridge.receive(first);
bridge.revoke(first);
bridge.release(first,issued);
first.decoder.callbacks.output(frame());
assert.equal(closed,5);
const second=bridge.create('vp09.00.10.08',16,16);
second.decoder.callbacks.output(frame());
second.decoder.callbacks.error();
assert.throws(()=>bridge.receive(second));
bridge.revoke(second);
assert.equal(closed,6);
const third=bridge.create('vp09.00.10.08',16,16);
assert.equal(bridge.drain(third),false);
await Promise.resolve();
assert.equal(bridge.drain(third),true);
bridge.revoke(third);
const cancelled=bridge.create('vp09.00.10.08',16,16);
cancelled.decoder.flush=()=>Promise.reject(Error('aborted by reset'));
bridge.drain(cancelled);
bridge.revoke(cancelled);
cancelled.decoder.callbacks.output(frame());
cancelled.decoder.callbacks.error();
await Promise.resolve();
assert.equal(cancelled.failed,false);
assert.equal(closed,7);
console.log('Seven frames closed exactly once. Backpressure, overflow, revoke, late output, failure, reset and drain passed.');
