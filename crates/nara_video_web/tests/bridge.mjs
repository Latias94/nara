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
      assert.equal(seen.length,i-2);
      bridge.credit(s,3);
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
bridge.credit(invisible,3);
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
bridge.credit(delayed,2);
assert(bridge.send(delayed,true,1,1,bytes));
assert(bridge.send(delayed,false,2,1,bytes));
delayed.decoder.decodeQueueSize=0;
delayed.decoder.ondequeue();
assert.equal(bridge.send(delayed,false,3,1,bytes),false);
assert.equal(bridge.waiting(delayed),2);
delayed.decoder.callbacks.output(frame(2));
delayed.decoder.callbacks.output(frame(1));
assert.equal(bridge.send(delayed,false,3,1,bytes),false);
const visible=bridge.receive(delayed);
assert.equal(visible.timestamp,2);
assert.equal(bridge.waiting(delayed),0); // The queued frame is still receivable.
const later=bridge.receive(delayed);
assert.equal(bridge.waiting(delayed),1);
assert.equal(later.timestamp,1);
bridge.release(delayed,later);
bridge.release(delayed,visible);
assert.equal(bridge.drain(delayed),false);
await Promise.resolve();
assert(bridge.drain(delayed));
bridge.revoke(delayed);
assert.equal(closed,30);
const eos=bridge.create('av01',16,16);
for(let i=0;i<3;i++){
  assert(bridge.send(eos,true,i,1,bytes));
  eos.decoder.decodeQueueSize=0;
  eos.decoder.ondequeue();
}
assert.equal(bridge.send(eos,true,3,1,bytes),false);
eos.decoder.flush=async()=>{for(let i=0;i<3;i++)eos.decoder.callbacks.output(frame(i))};
assert.equal(bridge.drain(eos),false);
await Promise.resolve();
for(let i=0;i<3;i++){
  const f=bridge.receive(eos);
  assert.equal(f.timestamp,i);
  bridge.release(eos,f);
}
assert(bridge.drain(eos));
assert(!bridge.overflowed(eos));
bridge.revoke(eos);
// Multiple outputs from one input cannot overrun a single decoded slot.
const burst=bridge.create('vp09.00.10.08',16,16);
bridge.credit(burst,1);
assert(bridge.send(burst,true,0,1,bytes));
burst.decoder.callbacks.output(frame(0));
burst.decoder.callbacks.output(frame(1));
assert(bridge.overflowed(burst));
assert.equal(burst.frames.length,0);
assert.equal(closed,35);


// Invisible reference updates use compressed slots only, even before EOS.
const refs=bridge.create('vp09.00.10.08',16,16);
bridge.credit(refs,2);
for(let i=0;i<9;i++){
  assert(bridge.send(refs,i===0,i,1,bytes,true));
  if(i%3===2){
    assert.equal(bridge.queued(refs),3);
    assert.equal(bridge.send(refs,false,10,1,bytes),false);
    refs.decoder.decodeQueueSize=0;
    refs.decoder.ondequeue();
  }
}
assert(bridge.send(refs,false,10,1,bytes));
assert(bridge.send(refs,false,11,1,bytes));
for(const t of [10,11])refs.decoder.callbacks.output(frame(t));
for(const t of [10,11]){const f=bridge.receive(refs);assert.equal(f.timestamp,t);bridge.release(refs,f)}
bridge.drain(refs);await Promise.resolve();assert(bridge.drain(refs));bridge.revoke(refs);
assert.equal(closed,37);
const hidden=bridge.create('vp09.00.10.08',16,16);
hidden.decoder.decode=c=>{
  assert.equal(c.timestamp,Number.MIN_SAFE_INTEGER);
  hidden.decoder.callbacks.output(frame(c.timestamp));
};
assert(bridge.send(hidden,true,0,1,bytes,true));assert.equal(bridge.receive(hidden),undefined);
bridge.revoke(hidden);assert.equal(closed,38);
// Unknown output counts can be settled at a random-access boundary before EOS.
const boundary=bridge.create('av01',16,16);
let flushes=0;
boundary.decoder.flush=async()=>{flushes++};
for(let i=0;i<3;i++)assert(bridge.send(boundary,i===0,i,1,bytes));
boundary.decoder.decodeQueueSize=0;
boundary.decoder.ondequeue();
assert.equal(bridge.send(boundary,false,3,1,bytes),false);
assert.equal(flushes,0);
// A dependent packet at the front cannot be bypassed by the player. After
// the watchdog expires, consume the broken chain without feeding it to decode.
boundary.lastProgress-=5001;
assert(bridge.send(boundary,false,3,1,bytes));
assert(bridge.send(boundary,false,4,1,bytes));
assert.equal(bridge.queued(boundary),0);
assert.equal(flushes,0);
assert.equal(bridge.send(boundary,true,5,1,bytes),false);
assert.equal(flushes,1);
await Promise.resolve();
assert(bridge.send(boundary,true,5,1,bytes));
boundary.decoder.callbacks.output(frame(5));
const resumed=bridge.receive(boundary);
assert.equal(resumed.timestamp,5);
bridge.release(boundary,resumed);
bridge.revoke(boundary);
assert.equal(closed,39);
const held=bridge.create('av01',16,16);
bridge.credit(held,3);
assert(bridge.send(held,true,0,1,bytes));
held.decoder.callbacks.output(frame(0));
const lease=bridge.receive(held);
for(const i of [1,2]) assert(bridge.send(held,false,i,1,bytes));
held.decoder.decodeQueueSize=0;
held.decoder.ondequeue();
assert.equal(bridge.waiting(held),2);
assert.equal(bridge.send(held,true,3,1,bytes),false);
assert(held.boundary);
await held.boundary;
assert.equal(held.reorder,0);
assert(held.issued.has(lease));
assert.equal(closed,39);
assert(bridge.send(held,true,3,1,bytes));
held.decoder.callbacks.output(frame(3));
const key=bridge.receive(held);
assert.equal(key.timestamp,3);
assert.equal(bridge.drain(held),false);
await Promise.resolve();
assert(bridge.drain(held));
assert.equal(closed,39);
bridge.release(held,key);
bridge.release(held,lease);
bridge.revoke(held);
assert.equal(closed,41);
console.log('41 frames closed exactly once. Timestamp order, backpressure, revoke, late output, failure, reset, invisible pictures, keyframe recovery and drain passed.');

const retry=bridge.create('av01',16,16);
retry.awaitKey=true;
retry.decoder.decode=()=>{throw Error('rejected')};
assert.throws(()=>bridge.send(retry,true,0,1,bytes));
assert(retry.awaitKey && !retry.started);
assert.equal(retry.reorder,0);
assert.equal(bridge.queued(retry),0);
retry.decoder.decode=()=>{};
assert(bridge.send(retry,true,0,1,bytes));
assert(!retry.awaitKey && retry.started);
// Dynamic credit reflects remaining deliverable frames, not total live leases.
const twoSlot=bridge.create('av01',16,16);
bridge.credit(twoSlot,2);
assert(bridge.send(twoSlot,true,0,1,bytes));
twoSlot.decoder.decodeQueueSize=0;
twoSlot.decoder.ondequeue();
twoSlot.decoder.callbacks.output(frame(0));
const leased0=bridge.receive(twoSlot);
assert.equal(leased0.timestamp,0);
// Mirror VideoPlayer::process(): capacity=2, frames.len()=1 -> set_output_credit(1).
bridge.credit(twoSlot,1);
assert.equal(twoSlot.outputLimit,2);
assert.equal(bridge.waiting(twoSlot),0);
assert(bridge.send(twoSlot,false,1,1,bytes));
twoSlot.decoder.decodeQueueSize=0;
twoSlot.decoder.ondequeue();
twoSlot.decoder.callbacks.output(frame(1));
const leased1=bridge.receive(twoSlot);
assert.equal(leased1.timestamp,1);
bridge.credit(twoSlot,0);
assert.equal(bridge.waiting(twoSlot),1);
bridge.release(twoSlot,leased0);
bridge.release(twoSlot,leased1);
bridge.revoke(twoSlot);
bridge.revoke(retry);
