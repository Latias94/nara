#!/usr/bin/env python3
"""Check gallery captures or compare PNGs against pixels or compact tiled RGB baselines."""

import argparse
from dataclasses import dataclass
import json
import math
from pathlib import Path, PurePosixPath
import struct
import sys
import zlib

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from tools.gallery.manifest import DEFAULT_MANIFEST, PNG_NAME, SLUG, automated_entries, read_entries


PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
GALLERY_BASELINE = Path(__file__).with_name("baseline.json")
MAX_DIMENSION = 4096
MAX_PNG_BYTES = 80 * 1024 * 1024
TILE_COLUMNS, TILE_ROWS = 16, 9
FULL_IMAGE = (0., 0., 1., 1.)


@dataclass(frozen=True)
class Image:
    width: int
    height: int
    rgba: bytes  # RGB premultiplied by alpha for visual comparisons.

    @property
    def size(self) -> tuple[int, int]:
        return self.width, self.height

    def check_content(self) -> None:
        for channel in range(3):
            values = self.rgba[channel::4]
            mean = sum(values) // len(values)
            contrast = bytes(abs(value - mean) > 4 for value in range(256))
            if values.translate(contrast).count(1) >= max(1, len(values) // 100):
                return
        raise ValueError("blank or nearly uniform capture")

    def tiles(self) -> bytes:
        # Partition the image into spatial bins and average each color channel. Keep
        # at least one pixel in each tile even for images smaller than the grid.
        colors = bytearray()
        stride = self.width * 4
        for row in range(TILE_ROWS):
            top = row * self.height // TILE_ROWS
            bottom = max(top + 1, (row + 1) * self.height // TILE_ROWS)
            for column in range(TILE_COLUMNS):
                left = column * self.width // TILE_COLUMNS
                right = max(left + 1, (column + 1) * self.width // TILE_COLUMNS)
                sums = [0, 0, 0]
                for offset in range(top * stride, bottom * stride, stride):
                    scan = self.rgba[offset + left * 4:offset + right * 4]
                    for channel in range(3):
                        sums[channel] += sum(scan[channel::4])
                count = (bottom - top) * (right - left)
                colors.extend((total + count // 2) // count for total in sums)
        return bytes(colors)


def _paeth(left: int, up: int, corner: int) -> int:
    estimate = left + up - corner
    dl, du, dc = abs(estimate - left), abs(estimate - up), abs(estimate - corner)
    if dl <= du and dl <= dc:
        return left
    return up if du <= dc else corner


def _unfilter(raw: bytes, width: int, height: int, channels: int) -> bytearray:
    stride = width * channels
    previous = bytes(stride)
    pixels = bytearray()
    for offset in range(0, height * (stride + 1), stride + 1):
        kind = raw[offset]
        row = bytearray(raw[offset + 1:offset + 1 + stride])
        if kind == 1:
            for index in range(channels, stride):
                row[index] = (row[index] + row[index - channels]) & 255
        elif kind == 2:
            row = bytearray((value + up) & 255 for value, up in zip(row, previous))
        elif kind in (3, 4):
            for index in range(stride):
                left = row[index - channels] if index >= channels else 0
                up = previous[index]
                corner = previous[index - channels] if index >= channels else 0
                predictor = (left + up) // 2 if kind == 3 else _paeth(left, up, corner)
                row[index] = (row[index] + predictor) & 255
        elif kind != 0:
            raise ValueError(f"invalid PNG scanline filter {kind}")
        pixels.extend(row)
        previous = row
    return pixels


def _rgba(pixels: bytearray, channels: int, transparent: tuple) -> bytes:
    if channels == 3:
        rgba = bytearray(b"\xff" * (len(pixels) // 3 * 4))
        for channel in range(3):
            rgba[channel::4] = pixels[channel::3]
        if transparent:
            for index in range(0, len(rgba), 4):
                if tuple(rgba[index:index + 3]) == transparent:
                    rgba[index:index + 4] = b"\x00" * 4
        return bytes(rgba)
    if pixels[3::4].count(255) != len(pixels) // 4:
        for index in range(0, len(pixels), 4):
            alpha = pixels[index + 3]
            for channel in range(index, index + 3):
                pixels[channel] = (pixels[channel] * alpha + 127) // 255
    return bytes(pixels)


def _decode(data: bytes) -> Image:
    if not data.startswith(PNG_SIGNATURE):
        raise ValueError("invalid PNG signature")
    offset = len(PNG_SIGNATURE)
    width = height = channels = 0
    idat = bytearray()
    idat_seen = idat_closed = palette_seen = complete = False
    transparent = ()
    while offset + 12 <= len(data):
        length, kind = struct.unpack_from(">I4s", data, offset)
        start, end = offset + 8, offset + 8 + length
        if end + 4 > len(data):
            raise ValueError("truncated PNG chunk")
        if zlib.crc32(memoryview(data)[offset + 4:end]) != struct.unpack_from(">I", data, end)[0]:
            raise ValueError(f"bad CRC in {kind.decode('ascii', errors='replace')}")
        payload = memoryview(data)[start:end]
        offset = end + 4
        if not kind.isalpha() or kind[2] & 32:
            raise ValueError(f"invalid PNG chunk name {kind!r}")
        if not width and kind != b"IHDR":
            raise ValueError("PNG must start with IHDR")
        if kind == b"IHDR":
            if width or length != 13:
                raise ValueError("invalid PNG header")
            width, height, depth, color, compression, filtering, interlace = struct.unpack(">IIBBBBB", payload)
            if not 0 < width <= MAX_DIMENSION or not 0 < height <= MAX_DIMENSION:
                raise ValueError("unsupported PNG dimensions")
            if depth != 8 or color not in (2, 6) or compression or filtering or interlace:
                raise ValueError("expected non-interlaced 8-bit RGB or RGBA PNG")
            channels = 3 if color == 2 else 4
        elif kind == b"IDAT":
            if idat_closed:
                raise ValueError("PNG IDAT chunks must be consecutive")
            idat_seen = True
            idat.extend(payload)
        elif kind == b"PLTE":
            if palette_seen or idat_seen or transparent or not 0 < length <= 768 or length % 3:
                raise ValueError("invalid PNG palette")
            palette_seen = True
        elif kind == b"IEND":
            complete = length == 0 and offset == len(data)
            break
        elif kind == b"tRNS":
            if idat_seen or transparent or channels != 3 or length != 6:
                raise ValueError("invalid PNG transparency chunk")
            transparent = struct.unpack(">3H", payload)
            if max(transparent) > 255:
                raise ValueError("invalid RGB transparency sample")
        elif not kind[0] & 32:
            raise ValueError(f"unsupported critical PNG chunk {kind!r}")
        if kind != b"IDAT" and idat_seen:
            idat_closed = True
    if not complete or not idat:
        raise ValueError("incomplete PNG data or missing IEND")
    expected = (width * channels + 1) * height
    decompressor = zlib.decompressobj()
    raw = decompressor.decompress(idat, expected + 1)
    if len(raw) != expected or not decompressor.eof or decompressor.unused_data:
        raise ValueError("PNG scanline data does not match its dimensions")
    return Image(width, height, _rgba(_unfilter(raw, width, height, channels), channels, transparent))


def read_png(path: Path) -> Image:
    try:
        with path.open("rb") as file:
            data = file.read(MAX_PNG_BYTES + 1)
        if len(data) > MAX_PNG_BYTES:
            raise ValueError("PNG exceeds size limit")
        return _decode(data)
    except (OSError, ValueError, zlib.error) as error:
        raise ValueError(f"{path}: {error}") from error


@dataclass(frozen=True)
class Limits:
    max_mae: float = 8.0
    max_luma_mae: float = 8.0
    max_outlier_ratio: float = 0.08
    channel_tolerance: int = 24


def compare(expected: bytes, actual: bytes, channels: int, limits: Limits) -> tuple[float, float, float]:
    if len(expected) != len(actual):
        raise ValueError("image data lengths differ")
    if expected == actual:
        return 0.0, 0.0, 0.0
    delta = luma = outliers = 0
    for index in range(0, len(expected), channels):
        red = actual[index] - expected[index]
        green = actual[index + 1] - expected[index + 1]
        blue = actual[index + 2] - expected[index + 2]
        alpha = actual[index + 3] - expected[index + 3] if channels == 4 else 0
        errors = (abs(red), abs(green), abs(blue), abs(alpha))
        delta += sum(errors)
        luma += abs(2126 * red + 7152 * green + 722 * blue)
        outliers += max(errors) > limits.channel_tolerance
    count = len(actual) // channels
    return delta / len(actual), luma / (10000 * count), outliers / count


def _report(name: str, expected: bytes, actual: bytes, channels: int, limits: Limits) -> bool:
    mae, luma, outliers = compare(expected, actual, channels, limits)
    passed = mae <= limits.max_mae and luma <= limits.max_luma_mae and outliers <= limits.max_outlier_ratio
    print(f"{'PASS' if passed else 'FAIL'} {name}  MAE {mae:.3f}/{limits.max_mae:g}, "
          f"luma MAE {luma:.3f}/{limits.max_luma_mae:g}, "
          f"outliers {outliers:.2%}/{limits.max_outlier_ratio:.2%}")
    return passed


def gradient_mae(first: Image, second: Image,
                 region: tuple[float, float, float, float] = FULL_IMAGE) -> float:
    """Mean absolute RGB gradient difference across adjacent native-resolution pixels."""
    if first.size != second.size:
        raise ValueError("paired image dimensions differ")
    if first.rgba == second.rgba:
        return 0.0
    left, top, right, bottom = region
    x_start, x_end = math.floor(left * first.width), math.ceil(right * first.width)
    y_start, y_end = math.floor(top * first.height), math.ceil(bottom * first.height)
    width, height = x_end - x_start, y_end - y_start
    stride = first.width * 4
    total = 0
    for channel in range(3):
        previous = None
        for y in range(y_start, y_end):
            offset = y * stride + x_start * 4 + channel
            end = offset + width * 4
            row = [left - right for left, right in zip(first.rgba[offset:end:4], second.rgba[offset:end:4])]
            total += sum(abs(left - right) for left, right in zip(row, row[1:]))
            if previous is not None:
                total += sum(abs(above - below) for above, below in zip(previous, row))
            previous = row
    edges = (width - 1) * height + (height - 1) * width
    return total / max(1, 3 * edges)


@dataclass(frozen=True)
class DistinctPair:
    images: tuple[str, str]
    min_gradient_mae: float
    # Normalized left, top, right, bottom.
    region: tuple[float, float, float, float] = FULL_IMAGE


@dataclass(frozen=True)
class Baseline:
    images: dict
    distinct_pairs: list[DistinctPair]


def _report_distinct(pairs: list[DistinctPair], images: dict[str, Image]) -> bool:
    passed = True
    for pair in pairs:
        first, second = pair.images
        score = gradient_mae(images[first], images[second], pair.region)
        distinct = score >= pair.min_gradient_mae
        print(f"{'PASS' if distinct else 'FAIL'} distinct {first} vs {second}  "
              f"gradient MAE {score:.4f} (min {pair.min_gradient_mae:g})")
        passed &= distinct
    return passed


def _unique_object(pairs) -> dict:
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate baseline key {key!r}")
        result[key] = value
    return result


def load_baseline(path: Path) -> Baseline:
    document = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_object)
    if (not isinstance(document, dict) or document.keys() - {"schema_version", "images", "distinct_pairs"}
            or not {"schema_version", "images"} <= document.keys()
            or type(document["schema_version"]) is not int or document["schema_version"] != 1
            or not isinstance(document["images"], dict) or not document["images"]):
        raise ValueError(f"{path}: invalid screenshot baseline schema")
    images = document["images"]
    for name, metrics in images.items():
        relative = PurePosixPath(name)
        if (relative.as_posix() != name or relative.is_absolute() or not PNG_NAME.fullmatch(relative.name)
                or any(not SLUG.fullmatch(part) for part in relative.parts[:-1])):
            raise ValueError(f"{path}: invalid baseline image name {name!r}")
        if (not isinstance(metrics, dict) or metrics.keys() != {"size", "rgb_tiles"}
                or not isinstance(metrics["size"], list) or len(metrics["size"]) != 2
                or any(type(value) is not int or not 0 < value <= MAX_DIMENSION for value in metrics["size"])
                or not isinstance(metrics["rgb_tiles"], str)
                or len(metrics["rgb_tiles"]) != TILE_ROWS * TILE_COLUMNS * 6):
            raise ValueError(f"{path}: invalid baseline image metrics for {name}")
        tiles = bytes.fromhex(metrics["rgb_tiles"])
        if len(tiles) != TILE_ROWS * TILE_COLUMNS * 3:
            raise ValueError(f"{path}: invalid baseline RGB tiles for {name}")
        metrics["rgb_tiles"] = tiles
    pairs = document.get("distinct_pairs", [])
    if not isinstance(pairs, list):
        raise ValueError(f"{path}: distinct_pairs must be a list")
    seen = set()
    distinct = []
    for pair in pairs:
        if (not isinstance(pair, dict) or pair.keys() - {"images", "min_gradient_mae", "region"}
                or not {"images", "min_gradient_mae"} <= pair.keys()
                or not isinstance(pair["images"], list) or len(pair["images"]) != 2
                or any(not isinstance(name, str) or name not in images for name in pair["images"])
                or type(pair["min_gradient_mae"]) not in (int, float)
                or not 0 < pair["min_gradient_mae"] <= 510):
            raise ValueError(f"{path}: invalid distinct pair {pair!r}")
        first, second = pair["images"]
        key = frozenset((first, second))
        if (first == second or key in seen or PurePosixPath(first).parent != PurePosixPath(second).parent
                or images[first]["size"] != images[second]["size"]):
            raise ValueError(f"{path}: distinct pairs must be unique and use same-size captures from one showcase")
        region = pair.get("region", list(FULL_IMAGE))
        if (not isinstance(region, list) or len(region) != 4
                or any(type(value) not in (int, float) or not 0 <= value <= 1 for value in region)
                or not (region[0] < region[2] and region[1] < region[3])):
            raise ValueError(f"{path}: invalid normalized region for distinct pair {pair['images']}")
        seen.add(key)
        distinct.append(DistinctPair((first, second), pair["min_gradient_mae"], tuple(region)))
    return Baseline(images, distinct)


def _matching_names(expected: set[str], actual: set[str]) -> None:
    missing, extra = expected - actual, actual - expected
    if missing or extra:
        raise ValueError(f"capture filenames differ (missing {sorted(missing)}, unexpected {sorted(extra)})")


def _png_names(directory: Path) -> set[str]:
    if not directory.is_dir():
        raise ValueError(f"capture directory does not exist: {directory}")
    return {path.relative_to(directory).as_posix() for path in directory.rglob("*")
            if path.suffix.lower() == ".png" and path.is_file()}


def _check_size(image: Image, size: tuple[int, int], name: str) -> None:
    if image.size != size:
        raise ValueError(f"{name}: expected {size[0]}x{size[1]}, got {image.width}x{image.height}")


def compare_paths(baseline: Path, candidate: Path, limits: Limits) -> bool:
    if baseline.suffix == ".json" and not baseline.is_dir():
        metrics = load_baseline(baseline)
        _matching_names(set(metrics.images), _png_names(candidate))
        paired = {name for pair in metrics.distinct_pairs for name in pair.images}
        images = {}
        passed = True
        for name, expected in metrics.images.items():
            image = read_png(candidate / name)
            _check_size(image, tuple(expected["size"]), name)
            image.check_content()
            passed &= _report(name, expected["rgb_tiles"], image.tiles(), 3, limits)
            if name in paired:
                images[name] = image
        passed &= _report_distinct(metrics.distinct_pairs, images)
        return passed
    if baseline.is_dir():
        names = _png_names(baseline)
        _matching_names(names, _png_names(candidate))
        if not names:
            raise ValueError("baseline directory has no PNG files")
        pairs = [(baseline / name, candidate / name, name) for name in sorted(names)]
    else:
        pairs = [(baseline, candidate, candidate.name)]
    passed = True
    for original, current, name in pairs:
        first, second = read_png(original), read_png(current)
        _check_size(second, first.size, name)
        first.check_content()
        second.check_content()
        passed &= _report(name, first.rgba, second.rgba, 4, limits)
    return passed


def check_captures(manifest: Path, directory: Path, limits: Limits,
                   baseline: Path = None, write_baseline: Path = None, *, showcase: str = None) -> bool:
    entries = read_entries(manifest)
    required = {f"{entry.slug}/{name}" for entry in automated_entries(entries) for name in entry.captures()}
    pair_source = baseline
    if write_baseline and write_baseline.is_file():
        pair_source = write_baseline
    elif write_baseline and manifest.resolve() == DEFAULT_MANIFEST:
        pair_source = GALLERY_BASELINE
    reference = load_baseline(pair_source) if pair_source else Baseline({}, [])
    metrics = reference.images if baseline else None
    pairs = reference.distinct_pairs
    if metrics is not None:
        _matching_names(required, set(metrics))
    if any(name not in required for pair in pairs for name in pair.images):
        raise ValueError("distinct pairs must reference automated captures in the gallery manifest")
    if showcase is not None:
        if write_baseline is not None:
            raise ValueError("a baseline must include all automated showcases")
        entries = automated_entries(entries, showcase)
        required = {f"{entry.slug}/{name}" for entry in entries for name in entry.captures()}
        pairs = [pair for pair in pairs if pair.images[0] in required]
    optional = {f"{entry.slug}/{name}" for entry in entries if not entry.automated for name in entry.captures()}
    actual = _png_names(directory)
    _matching_names(required, actual - optional)
    generated: dict = {}
    paired = {name for pair in pairs for name in pair.images}
    images = {}
    count = 0
    passed = True
    for entry in entries:
        for name in entry.captures():
            key = f"{entry.slug}/{name}"
            if key not in actual:
                continue
            image = read_png(directory / key)
            _check_size(image, tuple(entry.capture_size), key)
            try:
                image.check_content()
            except ValueError as error:
                raise ValueError(f"{key}: {error}") from error
            count += 1
            if key in paired:
                images[key] = image
            if metrics is not None and entry.automated:
                _check_size(image, tuple(metrics[key]["size"]), key)
                passed &= _report(key, metrics[key]["rgb_tiles"], image.tiles(), 3, limits)
            if write_baseline and entry.automated:
                generated[key] = {"size": list(image.size), "rgb_tiles": image.tiles().hex()}
    passed &= _report_distinct(pairs, images)
    if write_baseline and passed:
        distinct = []
        for pair in pairs:
            entry = {"images": pair.images, "min_gradient_mae": pair.min_gradient_mae}
            if pair.region != FULL_IMAGE:
                entry["region"] = pair.region
            distinct.append(entry)
        document = {"schema_version": 1, "images": generated, "distinct_pairs": distinct}
        write_baseline.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"Checked {count} gallery captures")
    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--compare", nargs=2, type=Path, metavar=("BASELINE", "CANDIDATE"),
                        help="compare two PNGs, two PNG directories, or a JSON baseline and a directory")
    action.add_argument("--check-captures", nargs=2, type=Path, metavar=("MANIFEST", "CAPTURES"))
    parser.add_argument("--showcase", metavar="SLUG", help="check captures for one automated showcase")
    metrics = parser.add_mutually_exclusive_group()
    metrics.add_argument("--baseline", type=Path,
                         help="check tiled RGB drift and distinct image pairs (defaults to the gallery baseline)")
    metrics.add_argument("--write-baseline", type=Path, help="record tiled RGB metrics and preserve distinct pairs")
    defaults = Limits()
    parser.add_argument("--max-mae", type=float, default=defaults.max_mae)
    parser.add_argument("--max-luma-mae", type=float, default=defaults.max_luma_mae)
    parser.add_argument("--max-outlier-ratio", type=float, default=defaults.max_outlier_ratio)
    parser.add_argument("--channel-tolerance", type=int, default=defaults.channel_tolerance)
    args = parser.parse_args()
    limits = Limits(args.max_mae, args.max_luma_mae, args.max_outlier_ratio, args.channel_tolerance)
    if not (math.isfinite(limits.max_mae) and 0 <= limits.max_mae <= 255
            and math.isfinite(limits.max_luma_mae) and 0 <= limits.max_luma_mae <= 255
            and 0 <= limits.max_outlier_ratio <= 1 and 0 <= limits.channel_tolerance <= 255):
        parser.error("comparison thresholds are out of range")
    if args.compare and (args.baseline or args.write_baseline or args.showcase is not None):
        parser.error("--baseline, --write-baseline, and --showcase require --check-captures")
    try:
        if args.compare:
            passed = compare_paths(*args.compare, limits)
        else:
            manifest, captures = args.check_captures
            baseline = args.baseline
            if not baseline and not args.write_baseline and manifest.resolve() == DEFAULT_MANIFEST:
                baseline = GALLERY_BASELINE
            passed = check_captures(manifest, captures, limits, baseline, args.write_baseline,
                                    showcase=args.showcase)
    except (OSError, ValueError) as error:
        parser.exit(1, f"Screenshot check failed: {error}\n")
    return int(not passed)


if __name__ == "__main__":
    sys.exit(main())
