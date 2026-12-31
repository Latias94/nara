"""Compare every scalar with HarfRust 0.16.2's private packed Unicode 18 table."""
import re
import sys
from pathlib import Path


table = Path(sys.argv[1]).read_text(encoding="utf-8")
assert "Unicode 18.0.0" in table


def unpack(width):
    data = table.split(f"static ucd_u{width}:")[1].split("=")[1].split("]")[0]
    return list(map(int, re.findall(r"\d+", data)))


u8, u16 = unpack(8), unpack(16)


def category(cp):
    # ucd_gc, packtab [2^8, 2^5, 2^3, 2^1].
    if cp >= 1114110:
        return 2
    page = u16[32 * u8[cp >> 9] + ((cp >> 4) & 31)]
    pair = u8[2176 + page + ((cp >> 1) & 7)]
    return u8[7944 + 2 * pair + (cp & 1)]


source = Path(__file__).resolve().parents[3] / "src/delivery/assets/font_marks.rs"
emoji = Path(sys.argv[1]).with_name("emoji_table.rs").read_text(encoding="utf-8")
assert "Version: 18.0.0" in emoji
packed = list(map(int, re.findall(r"\d+", emoji.split("static emoji_u8:")[1].split("=")[1].split("]")[0])))


def pictographic(cp):
    # emoji_is_extended_pictographic_u8, packtab [2^4, 2^4, 2^6].
    if cp >= 131070:
        return False
    page = (packed[cp >> 11] >> (4 * ((cp >> 10) & 1))) & 15
    word = packed[64 + 16 * page + ((cp >> 6) & 15)]
    return bool(packed[224 + word * 8 + ((cp >> 3) & 7)] & (1 << (cp & 7)))


def verify(name, predicate):
    body = source.read_text(encoding="utf-8").split(f"fn {name}(")[1].split("}")[0]
    values = set()
    for lo, hi in re.findall(r"0x([\da-f]+)(?:\.\.=0x([\da-f]+))?", body):
        values.update(range(int(lo, 16), int(hi or lo, 16) + 1))
    hash64 = 0xCBF29CE484222325
    for cp in range(0x110000):
        if 0xD800 <= cp <= 0xDFFF:
            continue
        expected = predicate(cp)
        if expected != (cp in values):
            raise ValueError(f"{name} mismatch at U+{cp:04X}")
        hash64 = ((hash64 ^ expected) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    print(f"{name}: {len(values)} scalars, fingerprint {hash64:#018x}")


verify("is_mark", lambda cp: 10 <= category(cp) <= 12)
verify("extended_pictographic", pictographic)
