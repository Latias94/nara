// Exercise the actual inline module with a deterministic callback scheduler.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
const source = readFileSync(new URL('../src/browser.rs',import.meta.url),'utf8');
const js = source.split('inline_js = r#"')[1].split('"#)]')[0];
const bridge = await import('data:text/javascript,'+encodeURIComponent(js));
let closed = 0;
function frame(timestamp){let disposed=false;return { timestamp, close(){assert.equal(disposed,false);disposed=true;closed++} }}
globalThis.VideoDecoder = class {
  constructor(callbacks){this.callbacks=callbacks;this.decodeQueueSize=0}
  configure(){this.state='configured'}
  close(){this.state='closed'}
  flush(){return Promise.resolve()}
  decode(){this.decodeQueueSize++}
};
globalThis.EncodedVideoChunk=class {constructor(init){Object.assign(this,init)}};
const bytes=new Uint8Array([0]);
const expected=Array.from({length:8},(_,i)=>i*33333);
for(const mode of ['immediate','delayed','flush']) {
  const s=bridge.create('vp09.00.10.08',16,16);
  const callbacks=[], seen=[];
  const deliver=()=>{
    s.decoder.decodeQueueSize=0;
    s.decoder.ondequeue();
    for(const f of callbacks.splice(0))s.decoder.callbacks.output(f)
  };
  s.decoder.decode=chunk=>{
    s.decoder.decodeQueueSize++;
    callbacks.push(frame(chunk.timestamp));
    if(mode==='immediate')deliver();
  };
  s.decoder.flush=async()=>{await Promise.resolve();deliver()};
  const consume=()=>{
    let f;
    while((f=bridge.receive(s))){seen.push(f.timestamp);bridge.release(s,f)}
  };
  for(let i=0;i<expected.length;i++){
    const send=()=>bridge.send(s,true,expected[i],33333,bytes);
    if(i===3 || i===6){
      assert.equal(send(),false);
      assert.equal(bridge.pending(s),mode==='immediate'?0:3);
      bridge.credit(s,1);
      deliver();
      consume();
      bridge.credit(s,3);
    }
    assert(send());
  }
  if(mode!=='flush')deliver();
  assert.equal(bridge.drain(s),false);
  await Promise.resolve();await Promise.resolve();
  assert.equal(bridge.drain(s),false);
  consume();
  assert(bridge.drain(s));
  assert.deepEqual(seen,expected);
  bridge.revoke(s);
}
assert.equal(closed,24);
const first=bridge.create('vp09.00.10.08',16,16);
bridge.send(first,true,1,1,bytes);
first.decoder.callbacks.output(frame(1));
const issued=bridge.receive(first);
bridge.revoke(first);
bridge.release(first,issued);
first.decoder.callbacks.output(frame());
const second=bridge.create('vp09.00.10.08',16,16);
bridge.send(second,true,2,1,bytes);
second.decoder.callbacks.output(frame(2));
second.decoder.callbacks.error();
assert.throws(()=>bridge.receive(second));
bridge.revoke(second);
assert.equal(closed,27);
// A flush can also finish without output for an invisible coded frame.
const invisible=bridge.create('vp09.00.10.08',16,16);
bridge.credit(invisible,1);
assert(bridge.send(invisible,true,0,0,bytes));
invisible.decoder.decodeQueueSize=0;
assert.equal(bridge.queued(invisible),1);
assert(bridge.send(invisible,true,1,1,bytes));
assert(bridge.send(invisible,true,2,1,bytes));
assert.equal(bridge.send(invisible,true,3,1,bytes),false);
assert.equal(bridge.queued(invisible),3);
invisible.decoder.decodeQueueSize=0;
invisible.decoder.ondequeue();
assert.equal(bridge.queued(invisible),0);
assert.equal(bridge.drain(invisible),false);
await Promise.resolve();
assert(bridge.drain(invisible));
assert.equal(bridge.pending(invisible),0);
assert.equal(bridge.queued(invisible),0);
bridge.revoke(invisible);
const cancelled=bridge.create('vp09.00.10.08',16,16);
cancelled.decoder.flush=()=>Promise.reject(Error('aborted by reset'));
bridge.drain(cancelled);
bridge.revoke(cancelled);
cancelled.decoder.callbacks.output(frame());
cancelled.decoder.callbacks.error();
await Promise.resolve();
assert.equal(cancelled.failed,false);
assert.equal(closed,28);


const delayed=bridge.create('vp09.00.10.08',16,16);
bridge.credit(delayed,1);
assert(bridge.send(delayed,true,1,1,bytes));
assert(bridge.send(delayed,false,2,1,bytes));
delayed.decoder.decodeQueueSize=0;
delayed.decoder.ondequeue();
delayed.decoder.callbacks.output(frame(2));
assert.equal(bridge.send(delayed,false,3,1,bytes),false);
const visible=bridge.receive(delayed);
assert.equal(visible.timestamp,2);
bridge.release(delayed,visible);
assert.equal(bridge.drain(delayed),false);
await Promise.resolve();
assert(bridge.drain(delayed));
bridge.revoke(delayed);
assert.equal(closed,29);
// Multiple outputs from one input cannot overrun a single decoded slot.
const burst=bridge.create('vp09.00.10.08',16,16);
bridge.credit(burst,1);
assert(bridge.send(burst,true,0,1,bytes));
burst.decoder.callbacks.output(frame(0));
burst.decoder.callbacks.output(frame(1));
assert(bridge.overflowed(burst));
assert.equal(burst.frames.length,0);
assert.equal(closed,31);
console.log('31 frames closed exactly once. Timestamp order, backpressure, revoke, late output, failure, reset and drain passed.');
