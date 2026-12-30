import assert from "node:assert/strict";
import { inflateSync } from "node:zlib";

function paeth(left, above, diagonal) {
  const estimate = left + above - diagonal;
  const a = Math.abs(estimate - left), b = Math.abs(estimate - above), c = Math.abs(estimate - diagonal);
  if (a <= b && a <= c) return left;
  return b <= c ? above : diagonal;
}

// CDP emits non-interlaced 8-bit RGB or RGBA PNGs. Decode the captured bytes directly.
export function decodePng(png) {
  assert.equal(png.subarray(0, 8).toString("hex"), "89504e470d0a1a0a");
  assert.equal(png.toString("ascii", 12, 16), "IHDR");
  const width = png.readUInt32BE(16), height = png.readUInt32BE(20);
  const channels = { 2: 3, 6: 4 }[png[25]];
  assert.ok(width > 0 && height > 0 && channels && png[24] === 8 && png[28] === 0,
    "Unsupported CDP screenshot format");
  const chunks = [];
  for (let offset = 8; offset + 12 <= png.length;) {
    const size = png.readUInt32BE(offset);
    assert.ok(offset + size + 12 <= png.length, "Truncated PNG chunk");
    const type = png.toString("ascii", offset + 4, offset + 8);
    if (type === "IDAT") chunks.push(png.subarray(offset + 8, offset + 8 + size));
    if (type === "IEND") break;
    offset += size + 12;
  }
  const stride = width * channels;
  const length = (stride + 1) * height;
  const filtered = inflateSync(Buffer.concat(chunks), { maxOutputLength: length });
  assert.equal(filtered.length, length, "Truncated PNG pixels");
  const data = Buffer.alloc(stride * height);
  const filters = [() => 0, (a) => a, (_, b) => b, (a, b) => (a + b) >> 1, paeth];
  for (let y = 0; y < height; y += 1) {
    const input = y * (stride + 1), row = y * stride;
    const predictor = filters[filtered[input]];
    assert.ok(predictor, "Invalid PNG row filter");
    for (let x = 0; x < stride; x += 1) {
      const left = x >= channels ? data[row + x - channels] : 0;
      const above = y > 0 ? data[row + x - stride] : 0;
      const diagonal = y > 0 && x >= channels ? data[row + x - stride - channels] : 0;
      data[row + x] = (filtered[input + x + 1] + predictor(left, above, diagonal)) & 255;
    }
  }
  return { width, height, channels, data };
}

const rgbOffset = (image, x, y) => (y * image.width + x) * image.channels;
const rounded = (value) => Number(value.toFixed(4));

export function richness(image, left = 0, right = image.width) {
  const colors = new Set();
  let sum = 0, squares = 0;
  for (let y = 0; y < image.height; y += 1) {
    for (let x = left; x < right; x += 1) {
      const offset = rgbOffset(image, x, y);
      const r = image.data[offset], g = image.data[offset + 1], b = image.data[offset + 2];
      colors.add((r << 16) | (g << 8) | b);
      const luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
      sum += luma;
      squares += luma * luma;
    }
  }
  const pixels = (right - left) * image.height;
  return { uniqueRgb: colors.size, lumaVariance: rounded(squares / pixels - (sum / pixels) ** 2) };
}

export function compare(a, b, aStart, bStart, width, top = 0, height = a.height - top) {
  assert.equal(a.height, b.height);
  const channels = [0, 0, 0];
  let absolute = 0, absoluteLuma = 0, signedLuma = 0, outliers = 0, warmer = 0, swaps = 0;
  for (let y = top; y < top + height; y += 1) {
    for (let x = 0; x < width; x += 1) {
      const i = rgbOffset(a, x + aStart, y), j = rgbOffset(b, x + bStart, y);
      const r = a.data[i] - b.data[j], g = a.data[i + 1] - b.data[j + 1], blue = a.data[i + 2] - b.data[j + 2];
      channels[0] += r;
      channels[1] += g;
      channels[2] += blue;
      absolute += Math.abs(r) + Math.abs(g) + Math.abs(blue);
      const luma = 0.2126 * r + 0.7152 * g + 0.0722 * blue;
      absoluteLuma += Math.abs(luma);
      signedLuma += luma;
      if (Math.max(Math.abs(r), Math.abs(g), Math.abs(blue)) > 12) outliers += 1;
      if (r - blue > 8) warmer += 1;
      const warmA = a.data[i] - a.data[i + 2], warmB = b.data[j] - b.data[j + 2];
      if (Math.abs(warmA) > 24 && Math.abs(warmB) > 24 && warmA * warmB < 0) swaps += 1;
    }
  }
  const pixels = width * height;
  return { meanAbsoluteRgb: rounded(absolute / (3 * pixels)),
    signedRgb: channels.map((value) => rounded(value / pixels)),
    warmerPixelRatio: rounded(warmer / pixels), meanAbsoluteLuma: rounded(absoluteLuma / pixels),
    signedLuma: rounded(signedLuma / pixels), outlierRatio: rounded(outliers / pixels),
    warmCoolSwapRatio: rounded(swaps / pixels) };
}

function stripeProfile(image, left, top, width, height) {
  const signed = [], footprint = [];
  let warm = 0, cool = 0;
  for (let x = left; x < left + width; x += 1) {
    let warmColumn = 0, coolColumn = 0;
    for (let y = top; y < top + height; y += 1) {
      const index = rgbOffset(image, x, y);
      const chroma = image.data[index] - image.data[index + 2];
      if (chroma > 24) warmColumn += 1;
      if (chroma < -24) coolColumn += 1;
    }
    signed.push((warmColumn - coolColumn) / height);
    footprint.push((warmColumn + coolColumn) / height);
    warm += warmColumn;
    cool += coolColumn;
  }
  return { signed, footprint, coverage: { warm: rounded(warm / (width * height)), cool: rounded(cool / (width * height)) } };
}

function centeredUnitProfile(profile) {
  const mean = profile.reduce((sum, value) => sum + value, 0) / profile.length;
  const centered = profile.map((value) => value - mean);
  const norm = Math.hypot(...centered);
  return norm ? centered.map((value) => value / norm) : centered;
}

export function measureStripeDisplacement(neutral, final, left, top, width, height) {
  const before = stripeProfile(neutral, left, top, width, height);
  const after = stripeProfile(final, left, top, width, height);
  const margin = Math.min(16, Math.floor(width / 4));
  const reference = centeredUnitProfile(before.signed.slice(margin, width - margin));
  const correlate = (shift) => {
    const sample = centeredUnitProfile(after.signed.slice(margin + shift, width - margin + shift));
    return reference.reduce((sum, value, index) => sum + value * sample[index], 0);
  };
  const zeroLagCorrelation = correlate(0);
  let shiftPixels = 0, shiftedCorrelation = zeroLagCorrelation;
  for (let shift = -margin; shift <= margin; shift += 1) {
    const score = correlate(shift);
    if (score > shiftedCorrelation) {
      shiftPixels = shift;
      shiftedCorrelation = score;
    }
  }
  const footprintDelta = before.footprint.reduce((sum, value, index) => sum + Math.abs(value - after.footprint[index]), 0) / width;
  return { shiftPixels, zeroLagCorrelation: rounded(zeroLagCorrelation), shiftedCorrelation: rounded(shiftedCorrelation),
    footprintDelta: rounded(footprintDelta), neutral: before.coverage, final: after.coverage };
}

export function countPixels(image, left, top, right, bottom, matches) {
  let count = 0;
  for (let y = top; y < bottom; y += 1) {
    for (let x = left; x < right; x += 1) {
      const offset = rgbOffset(image, x, y);
      if (matches(image.data[offset], image.data[offset + 1], image.data[offset + 2])) count += 1;
    }
  }
  return count;
}

export function fontPixels(image, before) {
  // Stay inside the panels. Track transitions along both axes and count distinct
  // nonempty row widths per line, excluding padding around the text.
  function strokes(left) {
    let foreground = 0, background = 0, hEdges = 0, vEdges = 0;
    const previous = new Uint8Array(390);
    for (let y = 245; y < 475; y++) {
      let ink = false;
      for (let x = left; x < left + 390; x++) {
        const i = rgbOffset(image, x, y);
        const luma = (image.data[i] + 2 * image.data[i + 1] + image.data[i + 2]) / 4;
        if (luma >= 160) foreground++;
        if (luma <= 90) background++;
        if (ink !== (luma >= 128)) hEdges++;
        ink = luma >= 128;
        if (y > 245 && Boolean(previous[x - left]) !== ink) vEdges++;
        previous[x - left] = Number(ink);
      }
    }
    const rowProfiles = [];
    let latinChanged = before ? 0 : undefined;
    function line(top, bottom, title = false) {
      const widths = new Set();
      let total = 0;
      for (let y = top; y < bottom; y++) {
        let width = 0;
        for (let x = left; x < left + 290; x++) {
          const ink = image.data[rgbOffset(image, x, y) + 1] > 140;
          if (ink) width++;
          if (title && before && ink !== (before.data[rgbOffset(before, x, y) + 1] > 140)) latinChanged++;
        }
        if (width) widths.add(width);
        total += width;
      }
      rowProfiles.push(widths.size);
      return total;
    }
    return { foreground, background, hEdges, vEdges,
      mono: line(265, 300), latin: line(305, 365, true), cjk: line(370, 417), rowProfiles, latinChanged };
  }
  // The generated Enter keycap has a black fill on the blue HUD and a white caption.
  const keycap = (predicate) => countPixels(image, 178, 429, 221, 448, predicate);
  return { screen: strokes(130), world: strokes(730), keycap: {
    fill: keycap((r, g, b) => Math.max(r, g, b) < 12),
    ink: keycap((r, g, b) => Math.min(r, g, b) > 140),
  } };
}

export function firstGamePixels(image) {
  let player = 0, playerX = 0, wall = 0, hud = 0;
  for (let y = Math.floor(image.height * 0.43); y < image.height * 0.57; y += 1) {
    for (let x = 0; x < image.width; x += 1) {
      const i = rgbOffset(image, x, y);
      const r = image.data[i], g = image.data[i + 1], b = image.data[i + 2];
      if (g > 170 && ((r < 125 && b > 150) || (r > 160 && b < 175 && g > r))) {
        player += 1;
        playerX += x;
      }
      if (r > g + 38 && r > b + 55) wall += 1;
    }
  }
  for (let y = 16; y < Math.min(80, image.height); y += 1) {
    for (let x = 16; x < Math.min(620, image.width); x += 1) {
      const i = rgbOffset(image, x, y);
      if (image.data[i] >= 185 && image.data[i + 1] >= 210 && image.data[i + 2] >= 210) hud += 1;
    }
  }
  // Sample the centers of an unobstructed patch of the example's 24-unit tiles.
  const swatches = [new Set(), new Set()];
  const step = image.height * 24 / 300;
  for (let row = 2; row < 5; row += 1) {
    for (let column = -9; column < -3; column += 1) {
      const x = Math.floor(image.width / 2 + (column + 0.5) * step);
      const y = Math.floor(image.height / 2 + (row + 0.5) * step);
      const i = rgbOffset(image, x, y);
      swatches[(row + column) & 1].add(image.data.subarray(i, i + 3).toString("hex"));
    }
  }
  return { playerPixels: player, playerCenterX: player > 0 ? rounded(playerX / player) : null,
    wallPixels: wall, hudTextPixels: hud, checkerColors: swatches.map((colors) => [...colors]) };
}
