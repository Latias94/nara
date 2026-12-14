"use strict";

const cards = Array.from(document.querySelectorAll("[data-card]"));
const filters = Array.from(document.querySelectorAll("[data-filter]"));
const search = document.querySelector("#search");
const empty = document.querySelector("#empty");
let category = "All";

function refresh() {
  const words = search.value.toLowerCase().trim().split(/\s+/);
  for (const card of cards) {
    const matches = category === "All" || (category === "WebGPU" ?
      card.dataset.webDemo === "true" : category === card.dataset.category);
    const text = `${card.dataset.slug} ${card.textContent}`.toLowerCase();
    card.hidden = !matches || !words.every((word) => text.includes(word));
  }
  empty.hidden = cards.some((card) => !card.hidden);
}

for (const button of filters) {
  button.addEventListener("click", () => {
    category = button.dataset.filter;
    for (const filter of filters) filter.setAttribute("aria-pressed", String(filter === button));
    refresh();
  });
}
search.addEventListener("input", refresh);
search.closest("label").hidden = false;
document.querySelector(".filters").hidden = false;

const theme = document.querySelector("#theme");
const systemTheme = matchMedia("(prefers-color-scheme: light)");
const root = document.documentElement;

function updateThemeButton() {
  const isLight = root.dataset.theme === "light" || (!root.dataset.theme && systemTheme.matches);
  theme.textContent = isLight ? "Dark theme" : "Light theme";
}

try {
  const saved = localStorage.getItem("nara-gallery-theme");
  if (saved === "light" || saved === "dark") root.dataset.theme = saved;
} catch { /* Storage can be unavailable on file URLs or in private browsing. */ }
theme.addEventListener("click", () => {
  root.dataset.theme = theme.textContent === "Light theme" ? "light" : "dark";
  try { localStorage.setItem("nara-gallery-theme", root.dataset.theme); } catch { /* Keep the in-page theme. */ }
  updateThemeButton();
});
systemTheme.addEventListener("change", updateThemeButton);
updateThemeButton();
theme.hidden = false;

const dialog = document.querySelector("#preview");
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

for (const link of document.querySelectorAll("[data-preview]")) {
  link.addEventListener("click", (event) => {
    if (!dialog.showModal || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    opener = link;
    previews = Array.from(document.getElementById(link.dataset.preview).querySelectorAll("[data-preview]"));
    position = previews.findIndex((image) => image.href === link.href);
    previous.disabled = next.disabled = previews.length < 2;
    movePreview(0);
    dialog.showModal();
  });
}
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
  const code = button.closest("details").querySelector("code");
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
