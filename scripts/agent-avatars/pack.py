"""Packs the drawings that draw.ts made into the file the server draws from.

Little endian. "CAP1", then a drawing for each pose, view and size, in the
order of the lists below. A drawing is a count (u16) of shapes. A shape is:
  u8 paint: 0 a color, 1 the darker shell, 2 the colors of the palette, 3 a
    line of a color. Small drawings have no shell.
  u8 x 3 color; u8 opacity
  i16 x 4 where the colors of 1 and 2 begin and end; u16 the width of 3
  u8 count of clips, and for each u8 whether what is outside counts, and paths
  its paths
Paths are a count (u16), and for each a count (u16) of points, i16 x 2 each.
Lengths are in 1/32 of a unit, of which a drawing has 512 on each side.
"""

import json
import math
import re
import struct
import sys
import xml.etree.ElementTree as ElementTree
from pathlib import Path

POSES = ["rest", "idle", "listening", "thinking", "working", "success", "confused", "sleepy", "loading"]
VIEWS = ["front", "portrait"]
SIZES = [16, 20, 24, 32, 40, 64, 256]
UNIT = 32
SVG = "{http://www.w3.org/2000/svg}"
# The question mark of the original is a letter of whatever font there is.
# This one is ours: two lines around the same middle, of the same height.
ARC = [(27 * math.cos(math.radians(a)), -28 + 27 * math.sin(math.radians(a))) for a in range(-170, 51, 10)]
QUESTION = [(ARC + [(3, 6), (0, 14)], 20), ([(0, 38), (0, 38.1)], 25)]


def number(value):
    return max(-32768, min(32767, round(value * UNIT)))


def times(outer, inner):
    a, b, c, d, e, f = outer
    g, h, i, j, k, l = inner
    return (a * g + c * h, b * g + d * h, a * i + c * j, b * i + d * j, a * k + c * l + e, b * k + d * l + f)


def transform(said):
    whole = (1, 0, 0, 1, 0, 0)
    for name, values in re.findall(r"(\w+)\(([^)]*)\)", said or ""):
        v = [float(value) for value in re.split(r"[ ,]+", values.strip())]
        one = {"matrix": lambda: tuple(v), "translate": lambda: (1, 0, 0, 1, v[0], v[1]),
               "scale": lambda: (v[0], 0, 0, v[1], 0, 0)}[name]()
        whole = times(whole, one)
    return whole


def paths(d, matrix):
    found = []
    for command, x, y in re.findall(r"([MLZ])\s*(?:(-?[\d.]+)[ ,]+(-?[\d.]+))?", d):
        if command == "Z":
            continue
        if command == "M":
            found.append([])
        found[-1].append((float(x), float(y)))
    assert not re.search(r"[^MLZ\d\s.,-]", d), d[:80]
    a, b, c, d_, e, f = matrix
    return [[(a * x + c * y + e, b * x + d_ * y + f) for x, y in path] for path in found]


def packed_paths(all_paths):
    data = struct.pack("<H", len(all_paths))
    for path in all_paths:
        data += struct.pack("<H", len(path))
        for x, y in path:
            data += struct.pack("<hh", number(x), number(y))
    return data


def color(said):
    if said.startswith("#"):
        return bytes.fromhex(said[1:])
    return bytes(int(part) for part in re.fullmatch(r"rgb\((\d+),(\d+),(\d+)\)", said).groups())


def shape(paint, rgb, opacity, ends, width, clips, own):
    data = struct.pack("<B3sB4hHB", paint, rgb, round(opacity * 255), *map(number, ends), number(width), len(clips))
    assert not any(outside for outside, _ in clips[1:])
    for outside, clip in clips:
        data += struct.pack("<B", outside) + packed_paths(clip)
    return data + packed_paths(own)


def drawing(root, palette):
    named = {element.get("id"): element for element in root.iter() if element.get("id")}
    shapes = []

    def clip_of(reference):
        element = named[re.fullmatch(r"url\(#(.+)\)", reference)[1]]
        parts = element.findall(f"{SVG}path")
        assert len(parts) == 1
        outside = element.tag == f"{SVG}mask"
        assert not outside or parts[0].get("fill") == "black"
        return outside, paths(parts[0].get("d"), (1, 0, 0, 1, 0, 0))

    def walk(element, matrix, clips, opacity):
        name = element.tag.removeprefix(SVG)
        if name in ("defs", "title", "metadata"):
            return
        matrix = times(matrix, transform(element.get("transform")))
        opacity *= float(element.get("opacity", 1))
        for key in ("mask", "clip-path"):
            if element.get(key):
                clips = [*clips, clip_of(element.get(key))]
        scale = math.sqrt(abs(matrix[0] * matrix[3] - matrix[1] * matrix[2]))
        none = (0, 0, 0, 0)
        if name in ("svg", "g"):
            for child in element:
                walk(child, matrix, clips, opacity)
        elif name == "text":
            assert element.text == "?"
            for line, width in QUESTION:
                a, b, c, d, e, f = matrix
                line = [(a * x + c * y + e, b * x + d * y + f) for x, y in line]
                shapes.append(shape(3, color(element.get("fill")), opacity, none, width * scale, clips, [line]))
        else:
            assert name == "path", name
            own, fill = paths(element.get("d"), matrix), element.get("fill")
            if element.get("stroke"):
                assert fill == "none" and element.get("stroke-linecap") == "round"
                width = float(element.get("stroke-width")) * scale
                shapes.append(shape(3, color(element.get("stroke")), opacity, none, width, clips, own))
            elif fill.startswith("url("):
                name = fill[5:-1]
                ends = [float(named[name].get(key)) for key in ("x1", "y1", "x2", "y2")]
                stops = [stop.get("stop-color") for stop in named[name]]
                paint = {tuple(palette[:2]): 1, tuple(palette[2:]): 2}[tuple(stops)]
                shapes.append(shape(paint, bytes(3), opacity, ends, 0, clips, own))
            else:
                shapes.append(shape(0, color(fill), opacity, none, 0, clips, own))

    walk(root, (1, 0, 0, 1, 0, 0), [], 1.0)
    return struct.pack("<H", len(shapes)) + b"".join(shapes)


def main():
    source, target = map(Path, sys.argv[1:])
    palettes = json.loads((source / "colors.json").read_text())
    data = b"CAP1"
    for pose in POSES:
        for view in VIEWS:
            for size in SIZES:
                root = ElementTree.parse(source / f"{pose}.{view}.{size}.svg").getroot()
                data += drawing(root, palettes["deep-tide"])
    target.write_bytes(data)
    print(len(data), "bytes")
    for palette, colors in palettes.items():
        print(f'    ("{palette}", [{", ".join("0x" + one[1:] for one in colors)}]),')


main()
