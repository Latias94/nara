"use strict";

const $ = (selector) => document.querySelector(selector);
const all = (selector) => Array.from(document.querySelectorAll(selector));
const root = document.documentElement;
const sidebar = $("#sidebar");
const search = $("#search");
const menu = $("#menu");
const narrow = matchMedia("(width < 60rem)");
const stage = $("#stage");
const viewport = $(".stage-viewport");
const loading = $("#loading");
const loadingText = $("#loading-text");
const loadingBar = $("#loading-bar");
const loadingElapsed = $("#loading-elapsed");
const notice = $("#notice");
const dialog = $("#preview");
const cards = all("[data-card]");
const links = new Map(all("#sidebar [data-route]").map(link => [link.dataset.route, link]));
const demos = new Map(cards.filter(card => card.dataset.webDemo === "true")
  .map(card => [card.dataset.slug, card.querySelector(".launch").getAttribute("href")]));
const searchable = new Map(cards.map(card => [card, [card.dataset.slug, card.dataset.category,
  card.dataset.controls, card.textContent].join(" ").toLowerCase()]));
let category = "All";
let playable = false;
let active = null;
let frame = null;
let timer;
let elapsedTimer;
let loadingStarted = null;
let downloaded = 0;
let lastPhase = "";
let lastStep = 0;
let lastMessage = "";
const PHASE_LABELS = {
  download: "Downloading…",
  compile: "Compiling…",
  init: "Initializing…",
  gpu: "Starting WebGPU…",
  shaders: "Compiling shaders…",
  frame: "Rendering first frame…",
};

// Upgrade ordinary card anchors and standalone links without a manifest fetch.
for (const link of all("[data-route]")) link.setAttribute("href", "#" + link.dataset.route);
root.classList.add("js");

const theme = $("#theme");
function setTheme(value) {
  root.dataset.theme = value;
  theme.textContent = value === "dark" ? "☀ Light" : "☾ Dark";
}
setTheme("dark");
try {
  if (localStorage.getItem("nara-gallery-theme") === "light") setTheme("light");
} catch { /* Private browsing can disable storage. */ }
theme.addEventListener("click", () => {
  setTheme(root.dataset.theme === "light" ? "dark" : "light");
  try { localStorage.setItem("nara-gallery-theme", root.dataset.theme); } catch { /* Keep in-page theme. */ }
});

function drawer(open) {
  const shown = narrow.matches && open;
  menu.setAttribute("aria-expanded", String(shown));
  sidebar.classList.toggle("open", shown);
  sidebar.inert = narrow.matches && !shown;
  $("#main").inert = shown;
  $("#shade").hidden = !shown;
  if (shown) search.focus();
  else if (narrow.matches && sidebar.contains(document.activeElement)) menu.focus();
}
menu.addEventListener("click", () => drawer(!sidebar.classList.contains("open")));
$("#shade").addEventListener("click", () => drawer(false));
sidebar.addEventListener("click", event => { if (event.target.closest("a")) drawer(false); });
narrow.addEventListener("change", () => drawer(false));
drawer(false);

function refresh() {
  const words = search.value.toLowerCase().trim().split(/\s+/);
  let count = 0;
  let live = 0;
  for (const card of cards) {
    const { slug } = card.dataset;
    const match = (!playable || demos.has(slug)) && words.every(word => searchable.get(card).includes(word));
    links.get(slug).hidden = !match;
    card.hidden = !match || (category !== "All" && category !== card.dataset.category);
    if (!card.hidden) {
      count++;
      if (demos.has(slug)) live++;
    }
  }
  for (const group of all(".group")) group.hidden = !group.querySelector("a:not([hidden])");
  $("#no-links").hidden = Boolean($(".group:not([hidden])"));
  $("#empty").hidden = count > 0;
  $("#count").textContent = count + (count === 1 ? " example · " : " examples · ") + live + " WebGPU";
}
for (const selector of ["[data-filter]", "[data-mode]"]) {
  const buttons = all(selector);
  for (const button of buttons) button.addEventListener("click", () => {
    for (const other of buttons) other.setAttribute("aria-pressed", String(other === button));
    if (button.dataset.mode) playable = button.dataset.mode === "playable";
    else category = button.dataset.filter;
    refresh();
  });
}
search.addEventListener("input", refresh);
document.addEventListener("keydown", event => {
  if (dialog.open || event.ctrlKey || event.metaKey || event.altKey) return;
  if (event.key === "/" && event.target !== search) {
    event.preventDefault();
    drawer(true);
    search.focus();
  } else if (event.key === "Escape") {
    if (event.target === search) {
      search.value = "";
      search.blur();
      refresh();
    }
    drawer(false);
  }
});

function formatElapsed(seconds) {
  const total = Math.max(0, Math.floor(seconds));
  if (total < 60) return `${total}s`;
  return `${Math.floor(total / 60)}m ${String(total % 60).padStart(2, "0")}s`;
}

function updateElapsed() {
  if (!loadingElapsed || loadingStarted === null) return;
  const seconds = Math.floor((Date.now() - loadingStarted) / 1000);
  if (seconds >= 2) {
    loadingElapsed.textContent = formatElapsed(seconds);
    loadingElapsed.hidden = false;
  }
}

function stopElapsed() {
  if (elapsedTimer !== undefined && typeof clearInterval === "function") clearInterval(elapsedTimer);
  elapsedTimer = undefined;
  loadingStarted = null;
  if (loadingElapsed) {
    loadingElapsed.hidden = true;
    loadingElapsed.textContent = "";
  }
}

function startElapsed() {
  stopElapsed();
  if (!loadingElapsed) return;
  loadingStarted = Date.now();
  if (typeof setInterval === "function") elapsedTimer = setInterval(updateElapsed, 1000);
}

function unload() {
  downloaded = 0;
  lastPhase = "";
  lastStep = 0;
  lastMessage = "";
  clearTimeout(timer);
  stopElapsed();
  loading.hidden = true;
  if (frame) {
    frame.src = "about:blank";
    frame.remove();
    frame = null;
  }
}

function fallback(message) {
  unload();
  const hasCapture = Boolean($("#poster .capture"));
  viewport.hidden = !hasCapture;
  $("#fullscreen").hidden = !hasCapture || !document.fullscreenEnabled;
  $("#poster").hidden = false;
  $("#status").textContent = hasCapture ? "Static Captures" : "Run locally";
  $("#status").classList.remove("live");
  notice.hidden = false;
  notice.textContent = message;
}

function reveal() {
  clearTimeout(timer);
  stopElapsed();
  loading.hidden = true;
  $("#poster").hidden = true;
  $("#status").textContent = "WebGPU Live";
  $("#status").classList.add("live");
}

function armTimeout(player, ms, message) {
  clearTimeout(timer);
  timer = setTimeout(() => {
    if (player === frame) fallback(message);
  }, ms);
}

function updateProgress(data) {
  if (loading.hidden) return;
  const phase = typeof data.phase === "string" ? data.phase : "";
  const text = data.message || "Starting WebGPU demo…";
  const hasRange = Number.isSafeInteger(data.total) && data.total > 0 &&
    Number.isSafeInteger(data.loaded) && data.loaded >= 0 && data.loaded <= data.total;
  const determinate = (phase === "download" || phase === "shaders") && hasRange;
  let rearm = false;
  if (phase === "download") {
    // A manifest wait or duplicate notification is not transfer activity.
    if (!Number.isSafeInteger(data.loaded) || data.loaded < downloaded) return;
    if (downloaded > 0 && data.loaded === downloaded) return;
    downloaded = data.loaded;
    lastPhase = phase;
    lastStep = data.loaded;
    lastMessage = text;
    rearm = downloaded > 0;
  } else if (phase !== lastPhase) {
    lastPhase = phase;
    lastStep = determinate ? data.loaded : 0;
    lastMessage = text;
    rearm = true;
  } else if (phase === "shaders" && lastStep > 0 && (!determinate || data.loaded <= lastStep)) {
    return;
  } else if (determinate && data.loaded > lastStep) {
    lastStep = data.loaded;
    lastMessage = text;
    rearm = true;
  } else if (!determinate && text !== lastMessage) {
    lastMessage = text;
    rearm = true;
  }
  if (loadingText) loadingText.textContent = text;
  $("#status").textContent = PHASE_LABELS[phase] ?? "Compiling shaders…";
  if (loadingBar) {
    if (determinate) {
      loadingBar.classList.remove("indeterminate");
      loadingBar.style.width = Math.floor((data.loaded / data.total) * 100) + "%";
    } else {
      loadingBar.classList.add("indeterminate");
      loadingBar.style.width = "";
    }
  }
  if (frame && rearm) {
    const budget = phase === "shaders" || phase === "frame" ? 90000 : 30000;
    armTimeout(frame, budget,
      "WebGPU demo timed out before its first frame — click Reload or view rendered captures");
  }
}

function mount() {
  unload();
  const demo = demos.get(active.dataset.slug);
  const image = active.querySelector(".cover .capture");
  const poster = $("#poster");
  poster.replaceChildren(image ? image.cloneNode(true) : "No capture available");
  poster.hidden = false;
  $("#standalone").hidden = !demo;
  $("#reload").hidden = !demo || !navigator.gpu;
  viewport.hidden = false;
  $("#fullscreen").hidden = !document.fullscreenEnabled;
  if (demo) $("#standalone").href = demo;
  if (!demo || !navigator.gpu) {
    const reason = demo ? "WebGPU unavailable" : "No browser demo in this build";
    fallback(reason + (image ? " — viewing rendered captures" : " — run this example locally with Cargo"));
    return;
  }
  notice.hidden = true;
  $("#status").textContent = "Starting WebGPU…";
  $("#status").classList.remove("live");
  if (loadingText) loadingText.textContent = "Starting WebGPU demo…";
  if (loadingBar) {
    loadingBar.classList.add("indeterminate");
    loadingBar.style.width = "";
  }
  loading.hidden = false;
  startElapsed();
  const player = document.createElement("iframe");
  player.className = "demo-frame";
  player.title = $("#stage-title").textContent;
  player.allow = "fullscreen; gamepad";
  player.loading = "eager";
  player.src = demo;
  // Both loaders report readiness after the first frame. iframe load can precede the download.
  frame = player;
  viewport.append(player);
  armTimeout(player, 45000,
    "WebGPU demo timed out before its first frame — click Reload or view rendered captures");
}
window.addEventListener("message", event => {
  if (!frame || event.source !== frame.contentWindow || event.origin !== location.origin ||
      event.origin === "null" || event.data?.type !== "nara-demo-status") return;
  if (event.data.state === "progress") updateProgress(event.data);
  if (event.data.state === "ready") reveal();
  if (event.data.state === "error") fallback(event.data.message || "Could not start WebGPU.");
});
$("#reload").addEventListener("click", mount);
$("#fullscreen").addEventListener("click", async () => {
  try { await viewport.requestFullscreen(); } catch {
    notice.hidden = false;
    notice.textContent = "Fullscreen is unavailable in this browser.";
  }
});

function showStage(card) {
  const { category, size, controls, features, source } = card.dataset;
  const index = cards.indexOf(card);
  $("#prev").href = "#" + cards[(index + cards.length - 1) % cards.length].dataset.slug;
  $("#next").href = "#" + cards[(index + 1) % cards.length].dataset.slug;
  $("#breadcrumb").textContent = category;
  $("#stage-title").textContent = card.querySelector("h3").textContent;
  $("#description").textContent = card.querySelector("p").textContent;
  $("#local code").textContent = card.querySelector("code").textContent;
  $("#controls").hidden = !controls;
  $("#controls kbd").textContent = controls;
  $("#features").replaceChildren(...features.split(" ").filter(Boolean).map(feature => {
    const pill = document.createElement("code");
    pill.textContent = feature;
    return pill;
  }));
  $("#source").hidden = !source;
  if (source) $("#source").href = source;
  const images = Array.from(card.querySelectorAll("[data-preview]"), link => link.cloneNode(true));
  $("#captures").hidden = !images.length;
  $("#captures .capture-strip").replaceChildren(...images);
  viewport.style.aspectRatio = size || "16 / 9";
  mount();
}

$(".skip").addEventListener("click", event => {
  event.preventDefault();
  drawer(false);
  $("#main").focus();
});

function route() {
  const hash = location.hash.slice(1);
  const card = cards.find(item => item.dataset.slug === hash) || null;
  unload();
  if (dialog.open) dialog.close();
  drawer(false);
  active = card;
  stage.hidden = !active;
  $("#overview-view").hidden = Boolean(active);
  for (const link of all("#sidebar a")) {
    if (link.dataset.route === active?.dataset.slug) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  document.title = (active ? active.querySelector("h3").textContent + " · " : "") + "Nara Example Gallery";
  if (active) {
    showStage(active);
    if (!narrow.matches) links.get(active.dataset.slug).scrollIntoView({ block: "nearest" });
  }
  if (!active && hash === "examples") $("#examples").scrollIntoView();
  else if (!active && hash === "main") $("#main").focus();
  else window.scrollTo(0, 0);
}
window.addEventListener("hashchange", route);
window.addEventListener("pagehide", unload);
window.addEventListener("pageshow", event => { if (event.persisted) route(); });
refresh();
route();

const previewImage = document.querySelector("#preview-image");
const caption = document.querySelector("#preview-caption");
const previous = document.querySelector("#preview-prev");
const next = document.querySelector("#preview-next");
let opener = null;
let previews = [];
let position = 0;

function movePreview(offset) {
  position = (position + offset + previews.length) % previews.length;
  const link = previews[position];
  previewImage.src = link.href;
  previewImage.alt = link.querySelector("img").alt;
  caption.textContent = previewImage.alt;
}

document.addEventListener("click", event => {
  const link = event.target.closest("[data-preview]");
  if (!link || !dialog.showModal || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  opener = link;
  previews = Array.from(document.getElementById(link.dataset.preview).querySelectorAll("[data-preview]"));
  position = previews.findIndex(image => image.href === link.href);
  previous.disabled = next.disabled = previews.length < 2;
  movePreview(0);
  dialog.showModal();
});
previous.addEventListener("click", () => movePreview(-1));
next.addEventListener("click", () => movePreview(1));
document.querySelector("#preview-close").addEventListener("click", () => dialog.close());
dialog.addEventListener("close", () => opener?.focus());
dialog.addEventListener("keydown", (event) => {
  if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
    event.preventDefault();
    movePreview(event.key === "ArrowLeft" ? -1 : 1);
  }
});

for (const button of document.querySelectorAll("[data-copy]")) {
  const code = button.closest("details, #local").querySelector("code");
  const status = document.querySelector("#copy-status");
  button.hidden = false;
  let timer;
  button.addEventListener("click", async () => {
    clearTimeout(timer);
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent = "Copied";
      status.textContent = "Cargo command copied.";
    } catch {
      const range = document.createRange();
      range.selectNodeContents(code);
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      button.textContent = "Selected";
      status.textContent = "Cargo command selected. Use your copy shortcut.";
    }
    timer = setTimeout(() => { button.textContent = "Copy command"; status.textContent = ""; }, 2000);
  });
}
