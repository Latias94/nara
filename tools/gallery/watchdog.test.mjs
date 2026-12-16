// Run the actual gallery router and frame message handler on a deterministic clock.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { runInNewContext } from "node:vm";

const source = await readFile(new URL("./gallery.js", import.meta.url), "utf8");
const location = { origin: "https://example.test", hash: "#demo" };
const events = {};
const nodes = new Map();
let frame;
let now = 0;
let timer;

function node() {
  return {
    value: "", textContent: "", dataset: {}, style: {},
    classList: { add() {}, remove() {}, toggle() {} },
    addEventListener() {}, replaceChildren() {}, setAttribute() {}, contains: () => false,
    getAttribute: () => "demos/demo/index.html", querySelectorAll: () => [], querySelector: select,
  };
}
function select(selector) {
  if (selector.endsWith(".capture")) return null;
  if (!nodes.has(selector)) nodes.set(selector, node());
  return nodes.get(selector);
}
const card = node();
card.dataset = { slug: "demo", webDemo: "true", features: "", route: "demo" };
select(".stage-viewport").append = player => { frame = player; };
runInNewContext(source, {
  location, navigator: { gpu: {} }, matchMedia: () => ({ ...node(), matches: true }),
  window: { scrollTo() {}, addEventListener(name, handler) { events[name] = handler; } },
  document: {
    documentElement: node(), addEventListener() {}, querySelector: select,
    querySelectorAll: selector => ["[data-card]", "#sidebar [data-route]"].includes(selector) ? [card] : [],
    createElement: () => ({ ...node(), contentWindow: {}, remove() { frame = null; } }),
  },
  setTimeout(callback, ms) {
    assert.equal(timer, undefined);
    timer = { callback, deadline: now + ms };
    return timer;
  },
  clearTimeout(id) { if (timer === id) timer = undefined; },
});

function advance(ms) {
  now += ms;
  if (timer && now >= timer.deadline) timer.callback();
}
function send(loaded, phase = "download", state = "progress") {
  events.message({ source: frame.contentWindow, origin: location.origin,
    data: { type: "nara-demo-status", state, phase, loaded, total: 100 } });
}

// Waiting on the manifest consumes the original 45s budget, even with notifications.
advance(2000);
send(0);
assert.equal(select("#status").textContent, "Downloading…");
advance(33000);
assert.ok(frame);
assert.equal(timer.deadline, 45000);
send(10);
assert.equal(timer.deadline, 65000);
advance(15000);
send(10);
send(0);
assert.equal(timer.deadline, 65000);
send(20);
assert.equal(timer.deadline, 80000);
send(100, "compile");
send(0, "shaders");
assert.equal(timer.deadline, 140000);
send(0, undefined, "ready");
send(30);
advance(100000);
assert.ok(frame);
assert.equal(timer, undefined);
assert.equal(select("#status").textContent, "WebGPU Live");

// A replacement frame starts fresh and times out only after 30s of stalled transfer.
events.hashchange();
advance(35000);
send(1);
advance(29999);
assert.ok(frame);
advance(1);
assert.equal(frame, null);
assert.match(select("#notice").textContent, /timed out/);
