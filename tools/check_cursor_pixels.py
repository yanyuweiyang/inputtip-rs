"""Read Windows' installed cursor bitmaps during the opt-in pointer regression test."""
import ctypes as c
from ctypes import wintypes as w
import struct
from bench_idle import api, u

gdi = c.WinDLL("gdi32", use_last_error=True)


class Icon(c.Structure):
    _fields_ = [("icon", w.BOOL), ("x", w.DWORD), ("y", w.DWORD),
                ("mask", w.HANDLE), ("colour", w.HANDLE)]


class Bitmap(c.Structure):
    _fields_ = [("type", w.LONG), ("width", w.LONG), ("height", w.LONG),
                ("stride", w.LONG), ("planes", w.WORD), ("bits", w.WORD), ("data", w.LPVOID)]


load = api(u, "LoadCursorW", w.HANDLE, w.HINSTANCE, w.LPVOID)
selected = api(u, "GetCursor", w.HANDLE)
select_cursor = api(u, "SetCursor", w.HANDLE, w.HANDLE)
icon_info = api(u, "GetIconInfo", w.BOOL, w.HANDLE, c.POINTER(Icon))
get_object = api(gdi, "GetObjectW", c.c_int, w.HANDLE, c.c_int, w.LPVOID)
get_bits = api(gdi, "GetDIBits", c.c_int, w.HDC, w.HANDLE, w.UINT, w.UINT, w.LPVOID, w.LPVOID, w.UINT)
delete = api(gdi, "DeleteObject", w.BOOL, w.HANDLE)
create_dc = api(gdi, "CreateCompatibleDC", w.HDC, w.HDC)
delete_dc = api(gdi, "DeleteDC", w.BOOL, w.HDC)
ROLES = (32512, 32513, 32649, 32650)


def sample(handle):
    info = Icon()
    if not handle or not icon_info(handle, c.byref(info)):
        return None, None
    dc = create_dc(None)
    try:
        bmp = Bitmap()
        if not get_object(info.mask, c.sizeof(bmp), c.byref(bmp)):
            raise c.WinError(c.get_last_error())
        width, height = bmp.width, bmp.height if info.colour else bmp.height // 2
        shape = (width, height, info.x, info.y)
        if not info.colour:
            return "system", shape
        header = c.create_string_buffer(struct.pack("<IiiHHIIiiII", 40, width, -height,
                                                    1, 32, 0, 0, 0, 0, 0, 0))
        buf = c.create_string_buffer(width * height * 4)
        if get_bits(dc, info.colour, 0, height, buf, header, 0) != height:
            raise c.WinError(c.get_last_error())
        # System scaling and premultiplication can slightly change exact RGB values.
        votes = {"CN": 0, "EN": 0, "Caps": 0}
        data = buf.raw
        for b, g, r in zip(data[0::4], data[1::4], data[2::4]):
            if r > max(g, b) + 22:
                votes["CN"] += 1
            elif b > max(r, g) + 22:
                votes["EN"] += 1
            elif g > max(r, b) + 22:
                votes["Caps"] += 1
        winner = max(votes, key=votes.get)
        return (winner if votes[winner] >= max(3, sum(votes.values()) * .6) else "system"), shape
    finally:
        if info.mask:
            delete(info.mask)
        if info.colour:
            delete(info.colour)
        delete_dc(dc)


def installed():
    return tuple(sample(load(None, role)) for role in ROLES)


def matches(expected):
    return all(mode == expected for mode, _ in installed()) and sample(selected())[0] == expected
