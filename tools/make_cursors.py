"""Render the InputTip cursor artwork and optionally a comparison with the upstream theme."""
import argparse
from io import BytesIO
import math
import os
from pathlib import Path
import struct
import tempfile

from PIL import Image, ImageDraw, ImageFont, PngImagePlugin

ASSETS = Path(__file__).resolve().parents[1] / "assets"
STATES = (
    ("cn", "中文", "default-red", (232, 78, 80)),
    ("en", "英文", "default-blue", (99, 112, 240)),
    ("caps", "大写", "default-green", (84, 143, 35)),
)
SIZES = (32, 40, 48, 56, 64, 80, 96, 128)
# The Rust tint function maps this pigment to the active state. All the other
# tones are mixtures with neutral greys so they keep their value after tinting.
PIGMENT = (255, 85, 85)
SUPERSAMPLE = 12

# Coordinates are in the original 32px canvas. A pair is a point on a straight
# segment, six numbers are the two controls and endpoint of a cubic Bezier.
ARROW = (
    (8.08, 1.02),
    (8.78, .72, 9.63, 1.00, 10.55, 1.48),
    (14.18, 3.42, 19.75, 7.35, 23.15, 11.28),
    (25.15, 13.60, 26.02, 15.79, 26.00, 18.21),
    (25.98, 23.59, 21.63, 27.99, 16.01, 27.99),
    (10.34, 27.99, 5.99, 23.47, 5.99, 18.00),
    (5.94, 13.40, 5.91, 8.34, 6.45, 4.81),
    (6.74, 2.93, 7.19, 1.41, 8.08, 1.02),
)
HAND = (
    (12.00, 17.92), (12.00, 6.27),
    (12.00, 4.93, 12.85, 4.00, 14.00, 4.00),
    (15.19, 4.00, 16.02, 4.91, 16.02, 6.23), (16.02, 12.70),
    (16.18, 11.59, 16.90, 10.83, 17.96, 10.83),
    (19.10, 10.83, 19.94, 11.71, 20.02, 13.25),
    (20.31, 12.49, 20.97, 12.02, 21.85, 12.02),
    (22.95, 12.02, 23.77, 12.80, 23.86, 14.24),
    (24.17, 13.55, 24.75, 13.18, 25.41, 13.18),
    (26.40, 13.18, 27.05, 14.02, 27.00, 15.31),
    (26.91, 18.16, 26.29, 22.50, 24.53, 24.92),
    (23.11, 26.85, 20.78, 27.98, 18.03, 27.98),
    (14.55, 27.98, 12.57, 26.41, 10.54, 23.69),
    (8.71, 21.19, 6.87, 18.95, 5.61, 17.48),
    (4.90, 16.64, 5.04, 15.72, 5.80, 15.13),
    (6.59, 14.52, 7.73, 14.75, 8.75, 15.52), (12.00, 17.92),
)
BEAM = (
    (13.04, 5.00), (17.96, 5.00),
    (18.54, 5.00, 18.86, 5.39, 18.86, 5.97), (18.86, 6.91),
    (18.86, 7.50, 18.54, 7.82, 17.95, 7.82),
    (17.32, 7.82, 17.13, 8.17, 17.13, 8.87), (17.13, 23.13),
    (17.13, 23.83, 17.32, 24.18, 17.95, 24.18),
    (18.54, 24.18, 18.86, 24.50, 18.86, 25.09), (18.86, 26.03),
    (18.86, 26.61, 18.54, 27.00, 17.96, 27.00), (13.04, 27.00),
    (12.46, 27.00, 12.14, 26.61, 12.14, 26.03), (12.14, 25.09),
    (12.14, 24.50, 12.46, 24.18, 13.05, 24.18),
    (13.68, 24.18, 13.87, 23.83, 13.87, 23.13), (13.87, 8.87),
    (13.87, 8.17, 13.68, 7.82, 13.05, 7.82),
    (12.46, 7.82, 12.14, 7.50, 12.14, 6.91), (12.14, 5.97),
    (12.14, 5.39, 12.46, 5.00, 13.04, 5.00),
)
PATHS = {"arrow": ARROW, "hand": HAND, "beam": BEAM}


def _rot(pts, deg, cx=16.0, cy=16.0):
    rad = math.radians(deg)
    ca, sa = math.cos(rad), math.sin(rad)
    return [(cx + (x - cx) * ca - (y - cy) * sa, cy + (x - cx) * sa + (y - cy) * ca) for x, y in pts]


def _flip_x(pts, cx=16.0):
    return [(2 * cx - x, y) for x, y in pts]


def _arrow_bar_poly(half_len=13.0, shaft_hw=1.7, head_len=4.6, head_hw=4.7):
    cx, cy = 16.0, 16.0
    x0, x1 = cx - half_len, cx + half_len
    return [
        (x0, cy),
        (x0 + head_len, cy - head_hw),
        (x0 + head_len, cy - shaft_hw),
        (x1 - head_len, cy - shaft_hw),
        (x1 - head_len, cy - head_hw),
        (x1, cy),
        (x1 - head_len, cy + head_hw),
        (x1 - head_len, cy + shaft_hw),
        (x0 + head_len, cy + shaft_hw),
        (x0 + head_len, cy + head_hw),
    ]


def _scale_pts(pts, scale):
    return [(round(x * scale), round(y * scale)) for x, y in pts]


def _draw_styled_polys(mask, polys, scale):
    side = mask.width
    tones = []
    for y in range(side):
        at = (y + .5) / scale
        if at < 13:
            tones.append(mix(PIGMENT, 255, .14 * (13 - at) / 13))
        else:
            tones.append(mix(PIGMENT, 34, .14 * min(1.0, max(0.0, (at - 19) / 10))))
    ramp = Image.new("RGB", (1, side))
    ramp.putdata(tones)
    image = ramp.resize((side, side), Image.Resampling.NEAREST)
    draw = ImageDraw.Draw(image)
    border = mix(PIGMENT, 27, .48)
    bw = max(1, round(1.55 * scale))
    for poly in polys:
        pts = _scale_pts(poly, scale)
        draw.line(pts + [pts[0]], fill=border, width=bw, joint="curve")
    image.putalpha(mask)
    return image


def master_extra(role, size):
    """Render auxiliary Windows system cursor shapes in the same 32px design space."""
    side = size * SUPERSAMPLE
    scale = side / 32
    mask = Image.new("L", (side, side))
    md = ImageDraw.Draw(mask)
    polys = []
    if role == "sizewe":
        polys = [_arrow_bar_poly()]
    elif role == "sizens":
        polys = [_rot(_arrow_bar_poly(), 90)]
    elif role == "sizenwse":
        polys = [_rot(_arrow_bar_poly(half_len=12.6, shaft_hw=1.75, head_len=4.7, head_hw=4.8), 45)]
    elif role == "sizenesw":
        polys = [_flip_x(_rot(_arrow_bar_poly(half_len=12.6, shaft_hw=1.75, head_len=4.7, head_hw=4.8), 45))]
    elif role == "sizeall":
        h = _arrow_bar_poly(half_len=13.0, shaft_hw=1.65, head_len=4.5, head_hw=4.5)
        v = _rot(h, 90)
        polys = [h, v]
        for poly in polys:
            md.polygon(_scale_pts(poly, scale), fill=255)
        tones = [
            mix(PIGMENT, 255, .14 * (13 - (y + .5) / scale) / 13) if (y + .5) / scale < 13
            else mix(PIGMENT, 34, .14 * min(1.0, max(0.0, ((y + .5) / scale - 19) / 10)))
            for y in range(side)
        ]
        ramp = Image.new("RGB", (1, side))
        ramp.putdata(tones)
        image = ramp.resize((side, side), Image.Resampling.NEAREST)
        draw = ImageDraw.Draw(image)
        border = mix(PIGMENT, 27, .48)
        bw = max(1, round(1.5 * scale))
        for poly in polys:
            pts = _scale_pts(poly, scale)
            draw.line(pts + [pts[0]], fill=border, width=bw, joint="curve")
        # Repaint central junction with clean pigment so internal cross borders do not show.
        inner = 2.0
        for rect in (
            (16 - inner, 16 - inner, 16 + inner, 16 + inner),
            (16 - 8.2, 16 - 1.0, 16 + 8.2, 16 + 1.0),
            (16 - 1.0, 16 - 8.2, 16 + 1.0, 16 + 8.2),
        ):
            draw.rectangle(tuple(round(v * scale) for v in rect), fill=PIGMENT)
        image.putalpha(mask)
        return image
    elif role == "cross":
        t = 1.95
        ext = 11.2
        h = [(16 - ext, 16 - t), (16 + ext, 16 - t), (16 + ext, 16 + t), (16 - ext, 16 + t)]
        v = [(16 - t, 16 - ext), (16 + t, 16 - ext), (16 + t, 16 + ext), (16 - t, 16 + ext)]
        polys = [h, v]
        for poly in polys:
            md.polygon(_scale_pts(poly, scale), fill=255)
        image = _draw_styled_polys(mask, polys, scale)
        draw = ImageDraw.Draw(image)
        inner = 1.15
        for rect in (
            (16 - ext + 0.9, 16 - inner, 16 + ext - 0.9, 16 + inner),
            (16 - inner, 16 - ext + 0.9, 16 + inner, 16 + ext - 0.9),
        ):
            draw.rectangle(tuple(round(v * scale) for v in rect), fill=PIGMENT)
        image.putalpha(mask)
        return image
    elif role == "no":
        cx = cy = 16.0
        outer, inner = 11.2 * scale, 7.6 * scale
        md.ellipse((cx * scale - outer, cy * scale - outer, cx * scale + outer, cy * scale + outer), fill=255)
        md.ellipse((cx * scale - inner, cy * scale - inner, cx * scale + inner, cy * scale + inner), fill=0)
        d = 6.9
        stroke(md, _scale_pts([(cx - d, cy - d), (cx + d, cy + d)], scale), 255, max(1, round(3.4 * scale)))
        tones = [
            mix(PIGMENT, 255, .14 * (13 - (y + .5) / scale) / 13) if (y + .5) / scale < 13
            else mix(PIGMENT, 34, .14 * min(1.0, max(0.0, ((y + .5) / scale - 19) / 10)))
            for y in range(side)
        ]
        ramp = Image.new("RGB", (1, side))
        ramp.putdata(tones)
        image = ramp.resize((side, side), Image.Resampling.NEAREST)
        draw = ImageDraw.Draw(image)
        border = mix(PIGMENT, 27, .48)
        bw = max(1, round(1.25 * scale))
        draw.ellipse((cx * scale - outer, cy * scale - outer, cx * scale + outer, cy * scale + outer), outline=border, width=bw)
        draw.ellipse((cx * scale - inner, cy * scale - inner, cx * scale + inner, cy * scale + inner), outline=border, width=bw)
        stroke(draw, _scale_pts([(cx - d, cy - d), (cx + d, cy + d)], scale), border, max(1, round(4.0 * scale)))
        stroke(draw, _scale_pts([(cx - d, cy - d), (cx + d, cy + d)], scale), PIGMENT, max(1, round(2.1 * scale)))
        image.putalpha(mask)
        return image
    else:
        raise ValueError(f"Unknown extra cursor role: {role}")

    for poly in polys:
        md.polygon(_scale_pts(poly, scale), fill=255)
    return _draw_styled_polys(mask, polys, scale)


def make_extra_cursor(role):
    return cursor_file(
        (master_extra(role, size).resize((size, size), Image.Resampling.BOX),
         (round(15 * size / 32), round(15 * size / 32)))
        for size in SIZES
    )


EXTRA_ROLES = ("sizeall", "sizewe", "sizens", "sizenwse", "sizenesw", "cross", "no")


def mix(base, grey, weight):
    return tuple(round(v + (grey - v) * weight) for v in base)


def points(path, scale):
    x0, y0 = path[0]
    result = [(round(x0 * scale), round(y0 * scale))]
    for segment in path[1:]:
        if len(segment) == 2:
            x0, y0 = segment
            result.append((round(x0 * scale), round(y0 * scale)))
            continue
        x1, y1, x2, y2, x3, y3 = segment
        controls = ((x0, y0), (x1, y1), (x2, y2), (x3, y3))
        length = sum(math.dist(a, b) for a, b in zip(controls, controls[1:]))
        steps = max(4, math.ceil(length * scale / 3))
        for i in range(1, steps + 1):
            t = i / steps
            u = 1 - t
            x = u**3 * x0 + 3 * u*u*t * x1 + 3 * u*t*t * x2 + t**3 * x3
            y = u**3 * y0 + 3 * u*u*t * y1 + 3 * u*t*t * y2 + t**3 * y3
            result.append((round(x * scale), round(y * scale)))
        x0, y0 = x3, y3
    return result


def stroke(draw, pts, fill, width):
    draw.line(pts, fill=fill, width=width, joint="curve")
    radius = (width - 1) / 2
    for x, y in (pts[0], pts[-1]):
        draw.ellipse((x-radius, y-radius, x+radius, y+radius), fill=fill)


def master(role, colour, size):
    """Keep all edge detail inside one coverage mask, including finger creases."""
    side = size * SUPERSAMPLE
    scale = side / 32
    outline = points(PATHS[role], scale)
    mask = Image.new("L", (side, side))
    ImageDraw.Draw(mask).polygon(outline, fill=255)

    # A quiet centre keeps the exact input-state pigment; only the shoulders
    # grade toward a light or dark neutral. The edge is under one logical pixel.
    tones = []
    for y in range(side):
        at = (y + .5) / scale
        if at < 12:
            tones.append(mix(colour, 255, .12 * (12-at)/12))
        else:
            tones.append(mix(colour, 34, .14 * min(1.0, max(0.0, (at-19)/9))))
    ramp = Image.new("RGB", (1, side))
    ramp.putdata(tones)
    image = ramp.resize((side, side), Image.Resampling.NEAREST)
    draw = ImageDraw.Draw(image)
    beam = role == "beam"
    draw.line(outline, fill=mix(colour, 27, .40 if beam else .48),
              width=max(1, round((1.02 if beam else 1.60) * scale)), joint="curve")
    light = mix(colour, 255, .52)
    crease = mix(colour, 33, .43)

    def detail(path, width, fill):
        stroke(draw, points(path, scale), fill, max(1, round(width * scale)))

    if role == "arrow":
        detail(((7.08, 11.12), (7.13, 7.43, 7.35, 3.69, 8.24, 2.27),
                (8.59, 1.72, 9.15, 1.90, 9.84, 2.26), (13.92, 4.86)), .64, light)
    elif role == "hand":
        detail(((12.88, 10.24), (12.86, 6.45),
                (12.87, 5.50, 13.24, 4.99, 13.98, 4.97)), .58, light)
        for x, top, bottom in ((16.05, 12.25, 15.66), (20.04, 12.92, 15.93), (23.87, 14.03, 16.25)):
            detail(((x, top), (x+.10, top+.83, x+.12, bottom-.53, x+.05, bottom)), .68, crease)
        detail(((11.96, 17.90), (12.67, 18.36, 13.05, 19.00, 13.34, 19.73)), .64, crease)
    else:
        for y in (5.63, 24.80):
            detail(((13.08, y), (17.84, y)), .42, light)
        detail(((14.38, 8.96), (14.38, 23.04)), .39, light)

    image.putalpha(mask)
    return image


def artwork(role, colour, size):
    return master(role, colour, size).resize((size, size), Image.Resampling.BOX)


def dib(image):
    side = image.width
    flipped = image.transpose(Image.Transpose.FLIP_TOP_BOTTOM)
    pixels = flipped.tobytes("raw", "BGRA")
    # DIB scan lines run bottom-up, and one-bit AND mask rows align to a DWORD.
    stride = ((side + 31) // 32) * 4
    alpha = flipped.getchannel("A").tobytes()
    mask = bytearray(stride * side)
    for i, a in enumerate(alpha):
        if a == 0:
            mask[i // side * stride + (i % side) // 8] |= 0x80 >> (i % side % 8)
    header = struct.pack("<IiiHHIIiiII", 40, side, 2*side, 1, 32, 0, len(pixels), 0, 0, 0, 0)
    return header + pixels + mask


def hotspot(role, side):
    # Match the old CUR directory and USER32's nearest-frame hotspot rounding,
    # including the 48px arrow's y=1 and the 48px hand's x=19.
    if role == "beam":
        pos = round(15 * side / 32)
        return pos, pos
    anchors = {32: (8, 1), 48: (12, 1), 64: (16, 2)} if role == "arrow" else {
        32: (13, 4), 48: (19, 6), 64: (26, 8)}
    ref = min(anchors, key=lambda n: (abs(n-side), n < side))
    return tuple((v * side + ref // 2) // ref for v in anchors[ref])


def cursor_file(frames):
    frames = list(frames)
    entries = bytearray(struct.pack("<HHH", 0, 2, len(frames)))
    images = bytearray()
    offset = 6 + len(frames) * 16
    for icon, (hx, hy) in frames:
        data = dib(icon)
        entries.extend(struct.pack("<BBBBHHII", icon.width, icon.height, 0, 0, hx, hy, len(data), offset+len(images)))
        images.extend(data)
    return entries + images


def make_cursor(role, colour):
    return cursor_file((artwork(role, colour, size), hotspot(role, size)) for size in SIZES)


def riff_chunk(tag, data):
    return tag + struct.pack("<I", len(data)) + data + b"\0" * (len(data) % 2)


def working_cursor():
    # Same 48 phases / 60 Hz loop as the upstream indicator: grow the sweep,
    # rotate a half circle, then close it at twelve o'clock. Keep the moving
    # mark inside the arrow, so the bounding box and hotspot stay stationary.
    # A 2x master retains the upstream hotspot ratio exactly, even when
    # USER32 requests a different final size.
    side = 64
    scale = side * SUPERSAMPLE / 32
    body = master("arrow", PIGMENT, side)
    icons = bytearray()
    for step in range(48):
        tail = -90 + max(0, min(step-18, 12)) * 15 + max(0, step-30) * 10
        head = -90 + min(step, 18) * 10 + max(0, min(step-18, 12)) * 15
        pts = []
        for degrees in range(tail, head + 1):
            angle = math.radians(degrees)
            pts.append((round((16 + 5 * math.cos(angle)) * scale),
                        round((18 + 5 * math.sin(angle)) * scale)))
        im = body.copy()
        stroke(ImageDraw.Draw(im), pts, (255, 255, 255, 255), round(1.86*scale))
        frame = im.resize((side, side), Image.Resampling.BOX)
        icons.extend(riff_chunk(b"icon", cursor_file([(frame, (16, 2))])))
    header = struct.pack("<9I", 36, 48, 48, side, side, 32, 1, 1, 3)
    return riff_chunk(b"RIFF", b"ACON" + riff_chunk(b"anih", header)
                      + riff_chunk(b"rate", struct.pack("<48I", *([1]*48)))
                      + riff_chunk(b"seq ", struct.pack("<48I", *range(48)))
                      + riff_chunk(b"LIST", b"fram" + icons))


def read_frames(data):
    frames = {}
    kind, count = struct.unpack_from("<HH", data, 2)
    if kind != 2:
        raise ValueError("Expected a Windows cursor")
    for i in range(count):
        s, h, _, _, hx, hy, length, offset = struct.unpack_from("<BBBBHHII", data, 6+16*i)
        header, width, height, _, bits, compression = struct.unpack_from("<IiiHHI", data, offset)
        if (width, height, bits, compression) != (s, 2*h, 32, 0):
            raise ValueError("Expected an uncompressed colour cursor")
        pixels = data[offset+header:offset+length]
        frames[s] = Image.frombytes("RGBA", (s, h), pixels, "raw", "BGRA", 0, -1), hx, hy
    return frames


def comparison(reference):
    width, height = 376, 322
    sheet = Image.new("RGB", (2*width, height))
    draw = ImageDraw.Draw(sheet)
    title = ImageFont.truetype("msyhbd.ttc", 18)
    label = ImageFont.truetype("msyh.ttc", 15)
    small = ImageFont.truetype("msyh.ttc", 13)
    panels = (("浅色背景", "#F6F7F8", "#24303A", "#51616B", "#D8DDE1"),
              ("深色背景", "#20242B", "#EBEEF2", "#B1BAC5", "#414951"))
    rows = (("箭头", "arrow", "Arrow", STATES[0]), ("文本", "beam", "IBeam", STATES[1]),
            ("手形", "hand", "Hand", STATES[2]))
    for i, (caption, bg, fg, muted, rule) in enumerate(panels):
        x = i*width
        draw.rectangle((x, 0, x+width-1, height), fill=bg)
        draw.text((x+18, 22), caption, font=title, fill=fg, anchor="lm")
        draw.text((x+width-18, 22), "32 / 48 px", font=small, fill=muted, anchor="rm")
        for column, heading in ((139, "InputTip 原版"), (286, "优化后")):
            draw.text((x+column, 61), heading, font=small, fill=muted, anchor="mm")
        draw.line((x+18, 78, x+width-18, 78), fill=rule)
        for row, (name, role, filename, (_, state, folder, colour)) in enumerate(rows):
            y = 112 + row*80
            draw.text((x+18, y), name, font=label, fill=fg, anchor="lm")
            draw.text((x+18, y+20), state, font=small, fill=muted, anchor="lm")
            old = read_frames((reference / folder / (filename+".cur")).read_bytes())
            for size, dx in ((32, -25), (48, 23)):
                icon, hx, hy = old[size]
                origin = y-10 if role != "beam" else y+5
                sheet.paste(icon, (x+139+dx-hx, origin-hy), icon)
                icon = artwork(role, colour, size)
                hx, hy = hotspot(role, size)
                sheet.paste(icon, (x+286+dx-hx, origin-hy), icon)
    out = BytesIO()
    metadata = PngImagePlugin.PngInfo()
    metadata.add_text("Reference", "abgox/InputTip v3.6.12, default-red/blue/green. See InputTip-reference-LICENSE.txt.")
    sheet.save(out, format="PNG", pnginfo=metadata)
    return out.getvalue()


def write_atomic(path, data):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as file:
        temp = Path(file.name)
        file.write(data)
    try:
        os.replace(temp, path)
    finally:
        temp.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path, metavar="DIR",
                        help="InputTip v3.6.12 src/temp/cursor folder for the visual comparison")
    args = parser.parse_args()
    outputs = {state+".cur": make_cursor("beam", colour) for state, _, _, colour in STATES}
    for role in ("arrow", "hand"):
        outputs["base-"+role+".cur"] = make_cursor(role, PIGMENT)
    for role in EXTRA_ROLES:
        outputs["base-"+role+".cur"] = make_extra_cursor(role)
    outputs["base-working.ani"] = working_cursor()
    if args.reference:
        outputs["pointer-preview.png"] = comparison(args.reference)
    ASSETS.mkdir(exist_ok=True)
    for filename, data in outputs.items():
        write_atomic(ASSETS / filename, data)


if __name__ == "__main__":
    main()
