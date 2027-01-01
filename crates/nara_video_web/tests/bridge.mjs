// Exercise the actual inline module with a deterministic callback scheduler.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
const source = readFileSync(new URL('../src/browser.rs',import.meta.url),'utf8');
const js = source.split('inline_js = r#"')[1].split('"#)]')[0];
const bridge = await import('data:text/javascript,'+encodeURIComponent(js));
let closed = 0;
function frame(timestamp){let disposed=false;return { timestamp, codedWidth:16, codedHeight:16, displayWidth:16, displayHeight:16, close(){assert.equal(disposed,false);disposed=true;this.codedWidth=0;this.codedHeight=0;closed++} }}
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
      assert.equal(s.credit,0);
      assert.equal(bridge.receive(s),undefined);
      assert.deepEqual(s.frames.map(f=>f.timestamp),expected.slice(i-2,i));
      assert.equal(bridge.waiting(s),0);
      assert.equal(send(),false);
      bridge.credit(s,2);
      consume();
      assert.equal(seen.length,i);
      assert.equal(s.credit,0);
      assert.equal(send(),false);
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
// A renewed delivery grant cannot increase the live decoded-surface cap.
bridge.credit(delayed,3);
assert.equal(bridge.send(delayed,false,3,1,bytes),false);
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
hidden.decoder.decode=c=>hidden.decoder.callbacks.output(frame(c.timestamp));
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


for (const n of [0,-1,1.5,NaN,Infinity,2**32+16,16385]) {
  assert.equal(await bridge.probe('av01',n,16),false);
  assert.throws(()=>bridge.create('av01',16,n), RangeError);
}
for (const invalid of [{timestamp:NaN},{timestamp:2**53},{duration:-1},{duration:Infinity},
                       {codedWidth:2**32+16},{codedHeight:-1},{displayWidth:NaN},{displayHeight:0}]) {
  const s=bridge.create('av01',16,16);
  const before=closed;
  assert(bridge.send(s,true,-1,1,bytes));
  s.decoder.callbacks.output(Object.assign(frame(-1),invalid));
  assert.equal(s.decoder.state,'closed');
  assert.throws(()=>bridge.receive(s));
  assert.equal(closed,before+1);
}
const stale=bridge.create('av01',16,16);
for(const [pts,duration] of [[NaN,0],[0,-1],[1.5,0],[-(2**53),0],[0,2**53]]) {
  assert.throws(()=>bridge.send(stale,true,pts,duration,bytes),RangeError);
}
assert.equal(stale.reorder,0);
const late=stale.decoder.ondequeue;
bridge.drain(stale);
bridge.revoke(stale);
const last=stale.lastProgress;
late();
await Promise.resolve();
assert.equal(stale.lastProgress,last);
assert.equal(stale.done,false);
assert.throws(()=>bridge.drain(stale));
for(const op of ['decode','flush']) {
  const s=bridge.create('av01',16,16);
  s.decoder[op]=()=>{throw Error('sync failure')};
  assert.throws(()=>op==='decode'?bridge.send(s,true,1,1,bytes):bridge.drain(s),/sync failure/);
  assert.equal(s.decoder.state,'closed');
  assert.equal(bridge.pending(s),0);
}
assert.equal(closed,49);

const padded=bridge.create('av01',16,16);
for (const x of [0,17]) {
  assert(bridge.send(padded,true,-1,0,bytes));
  padded.decoder.callbacks.output(Object.assign(frame(-1),{
    codedWidth:32,visibleRect:{x,y:0,width:16,height:16}
  }));
  if (x===0) {
    const f=bridge.receive(padded);
    assert.equal(f.timestamp,-1);
    bridge.release(padded,f);
  } else assert.throws(()=>bridge.receive(padded));
}
assert.equal(closed,51);
// An issued lease may be submitted to the texture before the asynchronous error.
const failed=bridge.create('av01',16,16);
assert(bridge.send(failed,true,0,1,bytes));
failed.decoder.callbacks.output(frame(0));
const submitted=bridge.receive(failed);
assert(!bridge.revoked(failed,submitted));
failed.decoder.callbacks.error();
assert(bridge.revoked(failed,submitted));
assert.equal(submitted.codedWidth,0);
bridge.release(failed,submitted);
assert.equal(closed,52);
// A live flush rejection retires both frames in the queue and leases in Rust.
const rejected=bridge.create('av01',16,16);
for (const pts of [0,1]) {
  assert(bridge.send(rejected,true,pts,1,bytes));
  rejected.decoder.callbacks.output(frame(pts));
}
const borrowed=bridge.receive(rejected);
assert(!bridge.revoked(rejected,borrowed));
rejected.decoder.flush=()=>Promise.reject(Error('decoder failure'));
assert.equal(bridge.drain(rejected),false);
await Promise.resolve();
assert(rejected.failed);
assert.equal(rejected.decoder.state,'closed');
assert.equal(bridge.pending(rejected),0);
assert.throws(()=>bridge.drain(rejected));
assert(bridge.revoked(rejected,borrowed));
assert.equal(borrowed.codedWidth,0);
bridge.release(rejected,borrowed);
bridge.revoke(rejected);
assert.equal(closed,54);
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
assert.equal(closed,56);
console.log('56 frames closed exactly once, including malformed, padded, dynamic-credit and late outputs.');
