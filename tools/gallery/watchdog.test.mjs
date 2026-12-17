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
let interval;

function node() {
  const classes = new Set();
  return {
    value: "", textContent: "", dataset: {}, style: {}, classes,
    classList: {
      add(name) { classes.add(name); },
      remove(name) { classes.delete(name); },
      toggle(name, force) { force ? classes.add(name) : classes.delete(name); },
    },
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
  Date: { now: () => now },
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
  setInterval(callback, ms) {
    assert.equal(ms, 1000);
    interval = { callback };
    return interval;
  },
  clearInterval(id) { if (interval === id) interval = undefined; },
});

function advance(ms) {
  now += ms;
  if (timer && now >= timer.deadline) timer.callback();
}
function send(loaded, phase = "download", state = "progress", { total = 100, message } = {}) {
  events.message({ source: frame.contentWindow, origin: location.origin,
    data: { type: "nara-demo-status", state, phase, loaded, total, message } });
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
assert.equal(interval, undefined);
assert.equal(select("#loading-elapsed").hidden, true);
events.hashchange();
assert.ok(interval);
advance(1500);
interval.callback();
assert.equal(select("#loading-elapsed").hidden, true);
advance(500);
interval.callback();
assert.equal(select("#loading-elapsed").hidden, false);
assert.equal(select("#loading-elapsed").textContent, "2s");
advance(33000);
send(1);
advance(29999);
assert.ok(frame);
advance(1);
assert.equal(frame, null);
assert.equal(interval, undefined);
assert.equal(select("#loading-elapsed").hidden, true);
assert.match(select("#notice").textContent, /timed out/);

// Phase labels, determinate shaders, anti-stall watchdog, and 1m+ elapsed formatting.
events.hashchange();
const start = now;
send(0, "init", "progress", { total: 0, message: "Initializing WebGPU…" });
assert.equal(select("#status").textContent, "Initializing…");
assert.equal(select("#loading-bar").classes.has("indeterminate"), true);
assert.equal(timer.deadline, now + 30000);
advance(5000);
send(0, "gpu", "progress", { total: 0, message: "Requesting WebGPU adapter…" });
assert.equal(select("#status").textContent, "Starting WebGPU…");
assert.equal(timer.deadline, now + 30000);
advance(5000);
// Duplicate indeterminate text does not extend the budget.
send(0, "gpu", "progress", { total: 0, message: "Requesting WebGPU adapter…" });
assert.equal(timer.deadline, start + 35000);
// Distinct indeterminate text within the same phase extends the budget.
send(0, "gpu", "progress", { total: 0, message: "Creating WebGPU device…" });
assert.equal(timer.deadline, now + 30000);
advance(5000);
send(0, "shaders", "progress", { total: 0, message: "Preparing shaders…" });
assert.equal(select("#status").textContent, "Compiling shaders…");
assert.equal(select("#loading-bar").classes.has("indeterminate"), true);
assert.equal(timer.deadline, now + 90000);
advance(10000);
send(2, "shaders", "progress", { total: 4, message: "Compiling shaders… 2 / 4" });
assert.equal(select("#loading-bar").classes.has("indeterminate"), false);
assert.equal(select("#loading-bar").style.width, "50%");
const shaderDeadline = now + 90000;
assert.equal(timer.deadline, shaderDeadline);
advance(20000);
// Duplicate, regressing, or indeterminate spoof shader updates cannot extend 90s when lastStep > 0.
send(2, "shaders", "progress", { total: 4, message: "Compiling shaders… 2 / 4" });
send(1, "shaders", "progress", { total: 4, message: "Compiling shaders… 1 / 4" });
send(0, "shaders", "progress", { total: 0, message: "spoof" });
assert.equal(timer.deadline, shaderDeadline);
assert.equal(select("#loading-bar").style.width, "50%");
assert.equal(select("#loading-text").textContent, "Compiling shaders… 2 / 4");
// Forward step re-arms.
send(3, "shaders", "progress", { total: 4, message: "Compiling shaders… 3 / 4" });
assert.equal(select("#loading-bar").style.width, "75%");
assert.equal(timer.deadline, now + 90000);
advance(20000);
interval.callback();
assert.equal(select("#loading-elapsed").textContent, "1m 05s");
send(0, "frame", "progress", { total: 4, message: "Rendering first frame…" });
assert.equal(select("#status").textContent, "Rendering first frame…");
assert.equal(select("#loading-bar").classes.has("indeterminate"), true);
assert.equal(timer.deadline, now + 90000);
