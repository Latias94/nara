"""Build the original Relay Vault assets with Python 3 and FFmpeg (libvorbis and libopus).

Run `python reference-game-3d/tools/generate_assets.py` from the repository root.
Pass `--asset NAME` for each product to rebuild individually.
Use the same Python/zlib and FFmpeg codec builds for byte-identical output.
"""

import argparse
import json
import struct
import subprocess
import sys
import wave
import zlib
from array import array
from io import BytesIO
from math import cos, exp, pi, radians, sin, sqrt, tau
from pathlib import Path
from random import Random


ASSETS = Path(__file__).resolve().parents[1] / "assets"
TILE_SIZE = 64
ATLAS_SIZE = 2 * TILE_SIZE
ENAMEL, HAZARD, BADGE, TEAL = range(4)

# The palette is ordered parent-first. Pivots are in mesh-local metres, with the face at -Z.
JOINTS = (
    ("Pelvis", None, (0, 0.68, 0.02)),
    ("Chassis", "Pelvis", (0, 0.91, 0.015)),
    ("OpticHead", "Chassis", (0, 1.15, -0.023)),
    ("SensorMast", "OpticHead", (0.12, 1.35, 0.065)),
    ("Arm.L", "Chassis", (-0.263, 1.048, 0.016)),
    ("Forearm.L", "Arm.L", (-0.321, 0.838, 0.009)),
    ("Arm.R", "Chassis", (0.263, 1.048, 0.016)),
    ("Forearm.R", "Arm.R", (0.321, 0.838, 0.009)),
    ("Thigh.L", "Pelvis", (-0.116, 0.644, 0.018)),
    ("Shin.L", "Thigh.L", (-0.117, 0.367, -0.005)),
    ("Foot.L", "Shin.L", (-0.117, 0.115, 0.024)),
    ("Thigh.R", "Pelvis", (0.116, 0.644, 0.018)),
    ("Shin.R", "Thigh.R", (0.117, 0.367, -0.005)),
    ("Foot.R", "Shin.R", (0.117, 0.115, 0.024)),
)
PIVOTS = {name: pivot for name, _, pivot in JOINTS}
PALETTE = {name: i for i, (name, _, _) in enumerate(JOINTS)}
SIDES = (("L", -1), ("R", 1))
VISOR_NODE = 2 + len(JOINTS)
VISOR_Y = 1.237


def subtract(a, b):
    return tuple(x - y for x, y in zip(a, b))


def dot(a, b):
    return sum(x * y for x, y in zip(a, b))


def cross(a, b):
    x, y, z = a
    u, v, w = b
    return (y * w - z * v, z * u - x * w, x * v - y * u)


def unit(v):
    length = sqrt(dot(v, v))
    return tuple(component / length for component in v)


def smoothstep(t):
    return t * t * (3 - 2 * t)


class Glb:
    """Pack the model's tightly packed, four-byte aligned glTF buffer views."""

    def __init__(self):
        self.data = bytearray()
        self.views = []
        self.accessors = []

    def view(self, payload, target=None):
        self.data.extend(bytes(-len(self.data) % 4))
        view = {"buffer": 0, "byteOffset": len(self.data), "byteLength": len(payload)}
        if target is not None:
            view["target"] = target
        self.data.extend(payload)
        self.views.append(view)
        return len(self.views) - 1

    def accessor(self, rows, kind, component=5126, *, target=None, bounds=False):
        code = {5121: "B", 5123: "H", 5126: "f"}[component]
        width = len(rows[0])
        values = struct.pack(f"<{len(rows) * width}{code}", *(v for row in rows for v in row))
        view = self.view(values, target)
        accessor = {
            "bufferView": view,
            "type": kind,
            "componentType": component,
            "count": len(rows),
        }
        if bounds:
            columns = list(zip(*struct.iter_unpack(f"<{width}{code}", values)))
            accessor["min"] = [min(column) for column in columns]
            accessor["max"] = [max(column) for column in columns]
        self.accessors.append(accessor)
        return len(self.accessors) - 1

    def finish(self, document):
        document.update(
            buffers=[{"byteLength": len(self.data)}],
            bufferViews=self.views,
            accessors=self.accessors,
        )
        content = json.dumps(document, separators=(",", ":"), allow_nan=False).encode("ascii")
        content += b" " * (-len(content) % 4)
        self.data.extend(bytes(-len(self.data) % 4))
        return b"".join((
            struct.pack("<4sII", b"glTF", 2, 28 + len(content) + len(self.data)),
            struct.pack("<I4s", len(content), b"JSON"),
            content,
            struct.pack("<I4s", len(self.data), b"BIN\0"),
            self.data,
        ))


class Primitive:
    def __init__(self, textured=False):
        self.positions = []
        self.normals = []
        self.tangents = []
        self.uvs = []
        self.joints = []
        self.weights = []
        self.indices = []
        self.textured = textured

    def face(self, points, joint, tile, blend):
        first = len(self.positions)
        count = len(points)
        edge = subtract(points[2], points[1])
        normal = unit(cross(subtract(points[1], points[0]), edge))
        self.positions.extend(points)
        self.normals.extend([normal] * count)
        for i in range(1, count - 1):
            self.indices.extend((first, first + i, first + i + 1))

        for point in points:
            if blend is None:
                self.joints.append((joint, 0, 0, 0))
                self.weights.append((1, 0, 0, 0))
            else:
                upper_joint, low, height = blend
                amount = smoothstep(max(0, min(1, (point[1] - low) / height)))
                self.joints.append((joint, upper_joint, 0, 0))
                self.weights.append((1 - amount, amount, 0, 0))

        if self.textured:
            tangent = unit(subtract(points[1], points[2]))
            self.tangents.extend([(*tangent, -1)] * count)
            # On a front-facing panel, increasing U reads right and increasing V reads down.
            bitangent = cross(tangent, normal)
            us = [dot(point, tangent) for point in points]
            vs = [dot(point, bitangent) for point in points]
            min_u, min_v = min(us), min(vs)
            span_u, span_v = max(us) - min_u, max(vs) - min_v
            tile_x, tile_y = (tile % 2) * TILE_SIZE, (tile // 2) * TILE_SIZE
            gutter = 3.5
            span = TILE_SIZE - 2 * gutter
            self.uvs.extend(
                ((tile_x + gutter + span * (u - min_u) / span_u) / ATLAS_SIZE,
                 (tile_y + gutter + span * (v - min_v) / span_v) / ATLAS_SIZE)
                for u, v in zip(us, vs)
            )

    def box(self, center, size, joint, *, bevel=0.016, tile=ENAMEL, front=None, upper=None):
        """Bevelled machine part. The bellows can blend toward their upper joint."""
        x, y, z = center
        hx, hy, hz = (dimension / 2 for dimension in size)
        bevel = min(bevel, hx / 2, hy / 2, hz / 2)
        rings = []
        for level, inset in ((-hy, bevel), (-hy + bevel, 0), (hy - bevel, 0), (hy, bevel)):
            a, b = hx - inset, hz - inset
            cut = bevel - 0.5 * inset
            contour = ((-a + cut, -b), (a - cut, -b), (a, -b + cut), (a, b - cut),
                       (a - cut, b), (-a + cut, b), (-a, b - cut), (-a, -b + cut))
            rings.append([(x + u, y + level, z + v) for u, v in contour])

        blend = None if upper is None else (PALETTE[upper], y - hy, 2 * hy)
        slot = PALETTE[joint]
        self.face(rings[0], slot, tile, blend)
        self.face(rings[-1][::-1], slot, tile, blend)
        for row, (bottom, top) in enumerate(zip(rings, rings[1:])):
            for i in range(8):
                j = (i + 1) % 8
                face_tile = front if front is not None and row == 1 and i == 0 else tile
                self.face((bottom[i], top[i], top[j], bottom[j]), slot, face_tile, blend)

    def encode(self, glb, material):
        attributes = {
            "POSITION": glb.accessor(self.positions, "VEC3", target=34962, bounds=True),
            "NORMAL": glb.accessor(self.normals, "VEC3", target=34962),
            "JOINTS_0": glb.accessor(self.joints, "VEC4", 5121, target=34962),
            "WEIGHTS_0": glb.accessor(self.weights, "VEC4", target=34962),
        }
        if self.textured:
            attributes["TANGENT"] = glb.accessor(self.tangents, "VEC4", target=34962)
            attributes["TEXCOORD_0"] = glb.accessor(self.uvs, "VEC2", target=34962)
        return {
            "attributes": attributes,
            "indices": glb.accessor([(i,) for i in self.indices], "SCALAR", 5123, target=34963),
            "material": material,
        }


def robot_primitives(glb):
    enamel, alloy, rubber, cyan, amber = (Primitive(i == 0) for i in range(5))
    visor = Primitive()

    rubber.box((0, 0.731, 0.02), (0.236, 0.150, 0.178), "Pelvis", upper="Chassis")
    alloy.box((0, 0.664, 0.02), (0.348, 0.137, 0.239), "Pelvis")
    enamel.box((0, 0.936, 0.02), (0.468, 0.304, 0.302), "Chassis", bevel=0.036)
    alloy.box((0, 0.934, -0.134), (0.335, 0.188, 0.075), "Chassis")
    enamel.box((0, 0.954, -0.174), (0.233, 0.121, 0.032), "Chassis", tile=TEAL, front=BADGE)
    cyan.box((0, 0.872, -0.174), (0.124, 0.020, 0.019), "Chassis")
    amber.box((0.143, 0.921, -0.175), (0.027, 0.033, 0.016), "Chassis")
    alloy.box((0, 0.946, 0.178), (0.343, 0.231, 0.141), "Chassis", bevel=0.027)
    enamel.box((0, 0.964, 0.245), (0.244, 0.173, 0.064), "Chassis", bevel=0.018, tile=HAZARD)
    for y in (0.918, 0.954, 0.990):
        rubber.box((0, y, 0.276), (0.115, 0.012, 0.025), "Chassis")

    rubber.box((0, 1.113, 0.002), (0.166, 0.144, 0.151), "Chassis", upper="OpticHead")
    enamel.box((0, 1.239, -0.027), (0.408, 0.249, 0.279), "OpticHead", bevel=0.039)
    alloy.box((0, 1.236, -0.156), (0.358, 0.152, 0.079), "OpticHead", bevel=0.019)
    rubber.box((0, 1.237, -0.194), (0.319, 0.112, 0.025), "OpticHead")
    visor.box((-0.060, VISOR_Y, -0.209), (0.129, 0.058, 0.016), "OpticHead")
    visor.box((0.084, VISOR_Y, -0.209), (0.057, 0.035, 0.016), "OpticHead")
    # Repeat the optic state on the back of the helmet for the follow camera.
    rubber.box((0, VISOR_Y, 0.115), (0.240, 0.091, 0.032), "OpticHead")
    visor.box((0, VISOR_Y, 0.133), (0.181, 0.052, 0.022), "OpticHead")
    amber.box((0.138, 1.221, -0.207), (0.021, 0.022, 0.012), "OpticHead")
    alloy.box((0.119, 1.355, 0.065), (0.078, 0.057, 0.076), "OpticHead")
    alloy.box((0.120, 1.422, 0.065), (0.024, 0.104, 0.024), "SensorMast")
    amber.box((0.120, 1.478, 0.065), (0.052, 0.044, 0.049), "SensorMast")

    for side, sign in SIDES:
        arm, forearm = f"Arm.{side}", f"Forearm.{side}"
        thigh, shin, foot = f"Thigh.{side}", f"Shin.{side}", f"Foot.{side}"
        alloy.box((sign * 0.258, 1.043, 0.017), (0.148, 0.164, 0.185), arm)
        enamel.box((sign * 0.304, 0.980, 0.018), (0.186, 0.204, 0.194), arm,
                   bevel=0.028, tile=HAZARD)
        cyan.box((sign * 0.319, 1.000, -0.082), (0.064, 0.021, 0.017), arm)
        rubber.box((sign * 0.318, 0.838, 0.009), (0.105, 0.133, 0.121), forearm, upper=arm)
        enamel.box((sign * 0.326, 0.753, -0.001), (0.148, 0.147, 0.167), forearm, tile=TEAL)
        alloy.box((sign * 0.327, 0.656, 0.004), (0.116, 0.081, 0.111), forearm)
        for z in (-0.032, 0.038):
            rubber.box((sign * 0.331, 0.610, z), (0.067, 0.055, 0.037), forearm)

        alloy.box((sign * 0.116, 0.536, 0.014), (0.135, 0.205, 0.152), thigh)
        enamel.box((sign * 0.117, 0.506, -0.049), (0.121, 0.135, 0.084), thigh)
        rubber.box((sign * 0.117, 0.371, 0.003), (0.109, 0.146, 0.113), shin, upper=thigh)
        enamel.box((sign * 0.117, 0.255, 0.018), (0.159, 0.208, 0.174), shin, tile=TEAL)
        alloy.box((sign * 0.117, 0.360, -0.068), (0.113, 0.090, 0.051), shin)
        amber.box((sign * 0.117, 0.351, -0.095), (0.061, 0.023, 0.022), shin)
        rubber.box((sign * 0.117, 0.126, 0.020), (0.101, 0.116, 0.109), foot, upper=shin)
        enamel.box((sign * 0.117, 0.076, -0.049), (0.202, 0.103, 0.292), foot, bevel=0.024)
        rubber.box((sign * 0.117, 0.025, -0.045), (0.210, 0.050, 0.307), foot)
        cyan.box((sign * 0.117, 0.069, -0.195), (0.107, 0.020, 0.024), foot)

    assembly = [part.encode(glb, i) for i, part in enumerate((enamel, alloy, rubber, cyan, amber))]
    lenses = visor.encode(glb, material=3)
    closed_height = 0.12
    positions = [(0, (point[1] - VISOR_Y) * (closed_height - 1), 0) for point in visor.positions]
    normals = [subtract(unit((x, y / closed_height, z)), (x, y, z)) for x, y, z in visor.normals]
    lenses["targets"] = [{
        "POSITION": glb.accessor(positions, "VEC3", target=34962, bounds=True),
        "NORMAL": glb.accessor(normals, "VEC3", target=34962),
    }]
    return assembly, lenses


# Hand-lettered RV06 service tag. Each glyph is a four-by-six bitmap.
TAG = (
    ("1110", "1001", "1001", "1110", "1010", "1001"),
    ("1001", "1001", "1001", "1001", "1001", "0110"),
    ("0110", "1001", "1001", "1001", "1001", "0110"),
    ("0110", "1000", "1110", "1001", "1001", "0110"),
)


def panel_texel(tile, x, y):
    edge = min(x, y, TILE_SIZE - 1 - x, TILE_SIZE - 1 - y)
    screw = (min(abs(x - 10), abs(x - 53)) ** 2 + min(abs(y - 10), abs(y - 53)) ** 2) <= 5
    seam = edge in (4, 5)
    height = min(1, max(0, (edge - 4) / 4)) * 0.87
    shade = ((x * 131 + y * 197) ^ (x * y * 7) ^ (tile * 17)) % 11 - 5
    shade += 2 if y % 4 == 0 else 0

    if tile == ENAMEL:
        rgb = (205, 205, 177)
        if 12 <= y <= 17 and 14 <= x <= 49:
            rgb = (151, 168, 157)
    elif tile == HAZARD:
        rgb = (228, 135, 42) if (x + y) % 20 < 12 else (53, 59, 61)
    elif tile == BADGE:
        rgb = (53, 87, 86)
        glyph, column = divmod((x - 13) // 2, 5)
        row = (y - 26) // 2
        if 0 <= glyph < len(TAG) and column < 4 and 0 <= row < 6 and TAG[glyph][row][column] == "1":
            rgb = (236, 234, 191)
        elif 43 <= y <= 45 and 15 <= x <= 48 and (x - 15) % 12 < 10:
            rgb = (96, 211, 180)
    else:
        rgb = (99, 155, 148)
        if 13 <= x <= 50 and y in (15, 16, 47, 48):
            rgb = (62, 99, 100)
    if screw:
        rgb = (139, 153, 148) if (x + y) % 3 else (86, 99, 98)
        height = 0.41
    elif seam:
        rgb = (57, 72, 73)
    elif edge < 4:
        rgb = (110, 127, 123)
    occlusion = 181 if seam or screw else 229 + round(24 * height)
    return tuple(channel + shade for channel in rgb), height, occlusion


def rgba_png(rows):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", ATLAS_SIZE, ATLAS_SIZE, 8, 6, 0, 0, 0)
    payload = b"".join(b"\0" + bytes(row) for row in rows)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(payload, 9)) + chunk(b"IEND", b"")


def panel_maps():
    texels = [
        [panel_texel((y // TILE_SIZE) * 2 + x // TILE_SIZE, x % TILE_SIZE, y % TILE_SIZE)
         for x in range(ATLAS_SIZE)]
        for y in range(ATLAS_SIZE)
    ]
    albedo, normal, occlusion = [], [], []
    last = ATLAS_SIZE - 1
    for y, row in enumerate(texels):
        color_row, normal_row, ao_row = [], [], []
        for x, (rgb, _, ao) in enumerate(row):
            dx = row[max(0, x - 1)][1] - row[min(last, x + 1)][1]
            dy = texels[max(0, y - 1)][x][1] - texels[min(last, y + 1)][x][1]
            direction = unit((dx * 0.70, dy * 0.70, 1))
            color_row.extend((*rgb, 255))
            normal_row.extend(round((axis * 0.5 + 0.5) * 255) for axis in direction)
            normal_row.append(255)
            ao_row.extend((ao, ao, ao, 255))
        albedo.append(color_row)
        normal.append(normal_row)
        occlusion.append(ao_row)
    names = ("Safety panel albedo", "Recessed seams normal", "Seam occlusion")
    return [(name, rgba_png(rows)) for name, rows in zip(names, (albedo, normal, occlusion))]


def materials():
    paint = {
        "name": "Patterned safety enamel",
        "pbrMetallicRoughness": {
            "baseColorTexture": {"index": 0}, "metallicFactor": 0.23, "roughnessFactor": 0.49,
        },
        "normalTexture": {"index": 1, "scale": 0.76},
        "occlusionTexture": {"index": 2, "strength": 0.68},
    }
    solid = (
        ("Forged relay alloy", (0.115, 0.180, 0.213, 1), 0.75, 0.31, None),
        ("Graphite flex joints", (0.035, 0.050, 0.057, 1), 0.04, 0.76, None),
        ("Aqua optic lamps", (0.06, 0.63, 0.57, 1), 0.16, 0.29, (0.06, 0.84, 0.69)),
        ("Amber interlock lamps", (0.76, 0.26, 0.04, 1), 0.24, 0.32, (0.94, 0.31, 0.035)),
    )
    result = [paint]
    for name, color, metal, rough, emission in solid:
        material = {"name": name, "pbrMetallicRoughness": {
            "baseColorFactor": color, "metallicFactor": metal, "roughnessFactor": rough,
        }}
        if emission is not None:
            material["emissiveFactor"] = emission
        result.append(material)
    return result


def joint_node(name):
    return 2 + PALETTE[name]


def rig(glb):
    # Encode the authoring space's -Z front as glTF's +Z asset front. The pinned Baozi
    # adapter converts that basis back to Nara's -Z. Both mesh and skin share this node.
    nodes = [
        {"name": "Relay Vault RV-06", "rotation": [0, 1, 0, 0], "children": [1, 2, VISOR_NODE]},
        {"name": "RV-06 skinned assembly", "mesh": 0, "skin": 0},
    ]
    inverse_binds = []
    for name, parent, pivot in JOINTS:
        local = pivot if parent is None else subtract(pivot, PIVOTS[parent])
        if parent is not None:
            nodes[joint_node(parent)].setdefault("children", []).append(joint_node(name))
        nodes.append({"name": name, "translation": local})
        x, y, z = pivot
        inverse_binds.append((1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, -x, -y, -z, 1))
    nodes.append({"name": "RV-06 visor lamps", "mesh": 1, "skin": 0})
    return nodes, {
        "name": "RV-06 articulated maintenance rig",
        "inverseBindMatrices": glb.accessor(inverse_binds, "MAT4"),
        "joints": [joint_node(name) for name in PALETTE],
        "skeleton": joint_node("Pelvis"),
    }


def quaternion(angles):
    x, y, z = (radians(angle) / 2 for angle in angles)
    sx, sy, sz = sin(x), sin(y), sin(z)
    cx, cy, cz = cos(x), cos(y), cos(z)
    return (sx * cy * cz - cx * sy * sz, cx * sy * cz + sx * cy * sz,
            cx * cy * sz - sx * sy * cz, cx * cy * cz + sx * sy * sz)


def idle_pose(phase):
    sway = sin(phase)
    rise = (1 - cos(phase)) / 2
    angles = {
        "Pelvis": (0, 1.3 * sway, 0.85 * sway),
        "Chassis": (-2.2 * rise, -2.3 * sway, -1.6 * sway),
        "OpticHead": (1.5 * sin(phase * 2), 8 * sway, 2 * rise),
        "SensorMast": (5 * sin(phase - 0.45), 0, -3 * sway),
    }
    for side, sign in SIDES:
        shift = sign * sway
        angles[f"Arm.{side}"] = (2.6 * shift, 0, 2.8 * sign * rise)
        angles[f"Forearm.{side}"] = (4 * rise + shift, 0, 0)
        angles[f"Thigh.{side}"] = (1.8 * rise + 0.7 * shift, 0, 0.6 * shift)
        angles[f"Shin.{side}"] = (-3.6 * rise + 0.3 * shift, 0, 0)
        angles[f"Foot.{side}"] = (1.8 * rise - shift, 0, -0.6 * shift)
    return 0.008 * rise, angles


def run_pose(phase):
    # Delay heel contacts to 90 and 450 ms so the first step clears the 140 ms entry fade's midpoint.
    phase -= pi / 4
    stride = cos(phase)
    bounce = (1 - cos(2 * phase)) / 2
    angles = {
        "Pelvis": (3 + 2 * bounce, 7 * stride, 4 * sin(phase)),
        "Chassis": (-13 + 3 * bounce, -13 * stride, -6 * sin(phase)),
        "OpticHead": (6 - 3 * bounce, 4 * stride, 2 * sin(phase)),
        "SensorMast": (11 * sin(2 * phase - 0.55), 0, 6 * stride),
    }
    for side, sign in SIDES:
        step = sign * stride
        swing = max(0, -sign * sin(phase))
        hip = 5 + 36 * step
        knee = -13 - 54 * swing
        angles[f"Thigh.{side}"] = (hip, 0, 2.5 * sign * swing)
        angles[f"Shin.{side}"] = (knee, 0, 0)
        angles[f"Foot.{side}"] = (-0.65 * (hip + knee) - 14 * swing, 0, 0)
        angles[f"Arm.{side}"] = (-34 * step + 3, 0, sign * (4 + 3 * bounce))
        angles[f"Forearm.{side}"] = (29 - 13 * step, -sign * 3 * swing, 0)
    return -0.037 + 0.052 * bounce, angles


def jump_frames():
    # Anticipation, extension, airborne tuck and landing. Physics owns the ballistic arc.
    # Time, pelvis Y, chassis, thigh, shin, foot, arm, elbow, head, left/right split.
    keys = (
        (0.00, 0.000, 0, 0, 0, 0, 0, 0, 0, 0),
        (0.10, -0.076, -16, 31, -55, 20, -23, 22, -5, 4),
        (0.20, 0.006, -7, 9, -15, 14, 51, 34, 10, 8),
        (0.32, 0.021, 3, 36, -57, 15, 62, 45, -6, 15),
        (0.45, 0.015, -2, 43, -67, 17, 41, 38, -10, 12),
        (0.62, -0.006, -6, 14, -24, 10, 17, 21, -4, 6),
        (0.73, -0.071, -14, 32, -50, 16, -16, 25, 2, 3),
        (0.86, -0.015, -4, 13, -24, 10, -4, 12, -2, 1),
        (0.96, 0.000, 0, 0, 0, 0, 0, 0, 0, 0),
    )
    for time, height, chest, hip, knee, boot, arm, elbow, head, split in keys:
        angles = {
            "Pelvis": (-0.25 * chest, 0.4 * split, 0.25 * split),
            "Chassis": (chest, -0.5 * split, 0),
            "OpticHead": (head, 0.3 * split, 0),
            "SensorMast": (-0.7 * chest + head, 0, -0.45 * split),
        }
        for side, sign in SIDES:
            angles[f"Thigh.{side}"] = (hip + sign * split, 0, sign * split * 0.17)
            angles[f"Shin.{side}"] = (knee - sign * split * 0.5, 0, 0)
            angles[f"Foot.{side}"] = (boot - sign * split * 0.4, 0, 0)
            angles[f"Arm.{side}"] = (arm - sign * split, 0, sign * split * 0.5)
            angles[f"Forearm.{side}"] = (elbow + sign * split * 0.3, 0, 0)
        yield time, height, angles


def loop_frames(duration, steps, pose):
    # Reuse the first phase at the endpoint so loop poses close exactly in float storage.
    return [(duration * i / steps, *pose(tau * (i % steps) / steps)) for i in range(steps + 1)]


def animation(glb, name, frames, visor_keys=()):
    times = glb.accessor([(time,) for time, _, _ in frames], "SCALAR", bounds=True)
    samplers, channels = [], []

    def track(node, path, rows, kind, input_times=times):
        channels.append({"sampler": len(samplers), "target": {"node": node, "path": path}})
        samplers.append({"input": input_times, "output": glb.accessor(rows, kind), "interpolation": "LINEAR"})

    x, y, z = PIVOTS["Pelvis"]
    track(joint_node("Pelvis"), "translation", [(x, y + height, z) for _, height, _ in frames], "VEC3")
    for joint in PALETTE:
        track(joint_node(joint), "rotation", [quaternion(angles[joint]) for _, _, angles in frames], "VEC4")
    weights = ((0.0, 0.0), *visor_keys, (frames[-1][0], 0.0))
    weight_times = glb.accessor([(time,) for time, _ in weights], "SCALAR", bounds=True)
    track(VISOR_NODE, "weights", [(weight,) for _, weight in weights], "SCALAR", weight_times)
    return {"name": name, "channels": channels, "samplers": samplers}


def robot_glb():
    glb = Glb()
    assembly, lenses = robot_primitives(glb)
    nodes, skin = rig(glb)
    images = [{"name": name, "mimeType": "image/png", "bufferView": glb.view(data)}
              for name, data in panel_maps()]
    return glb.finish({
        "asset": {"version": "2.0", "generator": "Relay Vault asset generator"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": nodes,
        "meshes": [
            {"name": "RV-06 multi-material assembly", "primitives": assembly},
            {"name": "RV-06 visor", "primitives": [lenses], "weights": [0.0],
             "extras": {"targetNames": ["Blink"]}},
        ],
        "skins": [skin],
        "materials": materials(),
        "images": images,
        "textures": [{"sampler": 0, "source": i} for i in range(len(images))],
        "samplers": [{"magFilter": 9729, "minFilter": 9987, "wrapS": 33071, "wrapT": 33071}],
        "animations": [
            animation(glb, "Idle", loop_frames(2.40, 12, idle_pose),
                      ((0.125, 0), (0.185, 1), (0.235, 1), (0.340, 0))),
            animation(glb, "Run", loop_frames(0.72, 16, run_pose)),
            animation(glb, "Jump", list(jump_frames()), ((0.10, 0), (0.17, 0.68), (0.29, 0))),
        ],
    })


RATE = 48_000
BEAT_FRAMES = RATE // 2  # Both four-bar loops use 120 BPM for crossfades.
LOOP_FRAMES = 16 * BEAT_FRAMES
CHORDS = (
    (38, (57, 62, 64, 65)),  # D minor add9
    (34, (57, 60, 62, 65)),  # B-flat major 9
    (43, (55, 58, 62, 65)),  # G minor 7
    (45, (55, 57, 61, 64)),  # A7
)


def pcm16(samples):
    pcm = array("h", (round(value * 32767) for value in samples))
    if sys.byteorder == "big":
        pcm.byteswap()
    return pcm.tobytes()


class Score:
    def __init__(self):
        self.left = [0.0] * LOOP_FRAMES
        self.right = [0.0] * LOOP_FRAMES

    def voice(self, beat, beats, gain, pan, signal, attack, release):
        start = round(beat * BEAT_FRAMES)
        length = round(beats * BEAT_FRAMES)
        left_gain, right_gain = gain * sqrt((1 - pan) / 2), gain * sqrt((1 + pan) / 2)
        for offset in range(length):
            time = offset / RATE
            remaining = (length - 1 - offset) / RATE
            sample = signal(time) * smoothstep(min(1, time / attack, remaining / release))
            frame = (start + offset) % LOOP_FRAMES
            self.left[frame] += sample * left_gain
            self.right[frame] += sample * right_gain

    def note(self, beat, beats, midi, gain, pan, oscillator, *, attack=0.012, release=0.095):
        frequency = 440 * 2 ** ((midi - 69) / 12)
        self.voice(beat, beats, gain, pan, lambda t: oscillator(tau * frequency * t, t), attack, release)

    def pcm(self, peak):
        # Give both codecs a quiet, click-free boundary without adding to the loop length.
        taper = RATE * 6 // 1000
        for channel in (self.left, self.right):
            for i in range(taper):
                gain = smoothstep(i / taper)
                channel[i] *= gain
                channel[-1 - i] *= gain
        scale = peak / max(max(map(abs, self.left)), max(map(abs, self.right)))
        return pcm16(value * scale for frame in zip(self.left, self.right) for value in frame)


def pad(phase, time):
    return 0.74 * sin(phase) + 0.18 * sin(2 * phase) + 0.08 * sin(3 * phase + sin(6 * time))


def bell(phase, time):
    return exp(-2.2 * time) * (0.77 * sin(phase) + 0.18 * exp(-8 * time) * sin(2.76 * phase)
                              + 0.05 * exp(-25 * time) * sin(5.39 * phase))


def pulse(phase, time):
    return sin(phase + (0.56 + 0.46 * exp(-25 * time)) * sin(2 * phase)) * exp(-1.8 * time)


def standby_score():
    score = Score()
    for bar, (bass, notes) in enumerate(CHORDS):
        beat = bar * 4
        score.note(beat + 0.06, 3.8, bass, 0.19, 0, pad, attack=0.22, release=0.27)
        for i, note in enumerate(notes):
            score.note(beat + i * 0.16, 3.35, note, 0.065, (i - 1.5) * 0.37,
                       pad, attack=0.31, release=0.41)
    melody = ((0.75, 74), (2.25, 77), (3.25, 76), (4.75, 72), (6.5, 69), (7.25, 72),
              (8.5, 74), (10, 77), (11.25, 79), (12.75, 76), (14, 73), (15, 69))
    for i, (beat, note) in enumerate(melody):
        pan = 0.30 if i % 2 else -0.30
        score.note(beat, 1.38, note, 0.16, pan, bell)
        score.note(beat + 0.44, 1.28, note, 0.05, -pan, bell)
    return score.pcm(0.54)


def charged_score():
    score = Score()
    noise = Random(603)

    def kick(t):
        # Integrate the falling pitch to keep the transient phase continuous.
        return exp(-22 * t) * sin(tau * (48 * t + 1.65 * (1 - exp(-t / 0.027))))

    def tick(t):
        return (0.7 * noise.uniform(-1, 1) + 0.3 * sin(tau * 5617 * t)) * exp(-57 * t)

    for bar, (bass, notes) in enumerate(CHORDS):
        beat = bar * 4
        for offset, interval in ((0, 0), (0.75, 0), (1.25, 12), (2, 0), (2.75, 7), (3.5, 12)):
            score.note(beat + offset, 0.42, bass + interval, 0.25, 0, pulse)
        for offset in (0, 1.5, 2.5, 3.5):
            score.voice(beat + offset, 0.41, 0.25, 0, kick, 0.004, 0.032)
        for offset in (0.5, 1, 1.75, 2.25, 3, 3.75):
            score.voice(beat + offset, 0.17, 0.12, offset / 4 - 0.55, tick, 0.002, 0.025)
        for i, note in enumerate(notes):
            pan = (i - 1.5) * 0.37
            score.note(beat + 0.5, 0.44, note, 0.082, pan, pulse)
            score.note(beat + 2.25, 0.43, note + 12, 0.052, -pan, pulse)
    melody = ((0.25, 74), (1.75, 77), (2.5, 81), (3.25, 76), (4.5, 77), (6.25, 84),
              (7.25, 81), (8.75, 79), (9.75, 77), (10.5, 74), (12.25, 76), (13, 79),
              (14.75, 73), (15.5, 69))
    for beat, note in melody:
        score.note(beat, 0.63, note, 0.14, 0.23, pulse)
        score.note(beat + 0.37, 0.49, note, 0.043, -0.52, bell)
    return score.pcm(0.73)


def ogg(pcm, encoder, serial):
    result = subprocess.run([
        "ffmpeg", "-hide_banner", "-loglevel", "error",
        "-f", "s16le", "-ar", str(RATE), "-ac", "2", "-i", "pipe:0",
        "-map_metadata", "-1", "-fflags", "+bitexact", "-flags:a", "+bitexact", "-threads", "1",
        *encoder, "-serial_offset", str(serial), "-f", "ogg", "pipe:1",
    ], input=pcm, stdout=subprocess.PIPE, check=True)
    return result.stdout


def relay_cue():
    length = round(0.36 * RATE)
    signal = [0.0] * length
    # A short mechanical tick followed by two tuned relay contacts.
    for onset, frequency, gain, decay in ((0, 236, 0.32, 58), (0.022, 706, 0.37, 19), (0.069, 1057, 0.33, 21)):
        start = round(onset * RATE)
        for frame in range(start, length):
            time = (frame - start) / RATE
            phase = tau * (frequency * time + 1.18 * (1 - exp(-36 * time)))
            attack = smoothstep(min(1, time / 0.006))
            tail = smoothstep(min(1, (length - frame - 1) / (0.022 * RATE)))
            signal[frame] += gain * attack * tail * exp(-decay * time) * (sin(phase) + 0.20 * sin(2.08 * phase))
    return mono_wav(signal)


def pilot_footstep():
    length = round(0.145 * RATE)
    noise = Random(606)
    grit = 0.0
    signal = []
    for frame in range(length):
        time = frame / RATE
        grit += 0.24 * (noise.uniform(-1, 1) - grit)
        impact = 0.62 * exp(-35 * time) * sin(tau * (60 * time + 0.85 * (1 - exp(-48 * time))))
        plate = 0.19 * exp(-62 * time) * (sin(tau * 318 * time) + 0.34 * sin(tau * 587 * time))
        envelope = smoothstep(min(1, time / 0.003, (length - frame - 1) / (0.015 * RATE)))
        signal.append(envelope * (impact + plate + 0.48 * exp(-78 * time) * grit))
    return mono_wav(signal)


def mono_wav(signal):
    output = BytesIO()
    with wave.open(output, "wb") as wav:
        wav.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
        wav.writeframes(pcm16(signal))
    return output.getvalue()


def main():
    assets = (
        ("relay-robot.glb", 1, "nara.baozi", robot_glb),
        ("music-idle.ogg", 2, "nara.audio", lambda: ogg(standby_score(), ("-c:a", "libvorbis", "-q:a", "3"), 602)),
        ("music-charged.opus", 3, "nara.audio", lambda: ogg(charged_score(),
             ("-c:a", "libopus", "-b:a", "72k", "-vbr", "constrained", "-mapping_family", "0"), 603)),
        ("relay-cue.wav", 4, "nara.audio", relay_cue),
        ("pilot-footstep.wav", 5, "nara.audio", pilot_footstep),
    )
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--asset", action="append", choices=[name for name, *_ in assets])
    selected = parser.parse_args().asset
    ASSETS.mkdir(parents=True, exist_ok=True)
    for name, slot, importer, generate in assets:
        if selected and name not in selected:
            continue
        payload = generate()
        (ASSETS / name).write_bytes(payload)
        sidecar = ASSETS / f"{name}.meta"
        meta = (
            f'AssetMeta(\n    id: "0193f300-657f-7000-8000-{slot:012d}",\n'
            f'    importer: "{importer}",\n    settings: (),\n)\n'
        ).encode("ascii")
        if not sidecar.exists() or sidecar.read_bytes() != meta:
            sidecar.write_bytes(meta)
        print(f"{name} ({len(payload):,} bytes)")


if __name__ == "__main__":
    main()
