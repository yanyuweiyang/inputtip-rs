"""Exercise forced renderer exit, immediate takeover and final cursor restoration.
Use on a Windows desktop with InputTip closed. Only the test child is terminated.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import os
from pathlib import Path
import struct
import subprocess
import time
import winreg

from bench_idle import api, k, u, close_handle
from check_cursor_pixels import (Bitmap, Icon, ROLES, create_dc, delete, delete_dc, get_bits,
                                 get_object, icon_info, installed, load)
from check_parked_cursor import copy_cursor, destroy_cursor

draw = api(u, "DrawIconEx", w.BOOL, w.HDC, c.c_int, c.c_int, w.HANDLE, c.c_int, c.c_int,
           w.UINT, w.HBRUSH, w.UINT)
set_role = api(u, "SetSystemCursor", w.BOOL, w.HANDLE, w.DWORD)
from_file = api(u,"LoadImageW",w.HANDLE,w.HINSTANCE,w.LPCWSTR,w.UINT,c.c_int,c.c_int,w.UINT)


def pixels(handle):
    icon = Icon()
    if not handle or not icon_info(handle,c.byref(icon)):
        raise c.WinError(c.get_last_error())
    dc=create_dc(None)
    parts=[(icon.x,icon.y)]
    try:
        for bmp in (icon.mask,icon.colour):
            if not bmp:
                parts.append(None)
                continue
            b=Bitmap()
            assert get_object(bmp,c.sizeof(b),c.byref(b))
            header=c.create_string_buffer(struct.pack("<IiiHHIIiiII",40,b.width,-b.height,1,32,0,0,0,0,0,0))
            data=c.create_string_buffer(4*b.width*b.height)
            assert get_bits(dc,bmp,0,b.height,data,header,0)==b.height
            parts.append((b.width,b.height,data.raw))
        return parts
    finally:
        if icon.mask:delete(icon.mask)
        if icon.colour:delete(icon.colour)
        delete_dc(dc)


def snapshot():
    return [pixels(load(None,role)) for role in ROLES]


def wait(check, timeout=4):
    end=time.monotonic()+timeout
    while time.monotonic()<end:
        if check():return True
        time.sleep(.01)
    return False


def run(exe):
    api(u, "SetThreadDpiAwarenessContext", w.HANDLE, w.HANDLE)(w.HANDLE(-4))
    lock=api(k,"OpenMutexW",w.HANDLE,w.DWORD,w.BOOL,w.LPCWSTR)(0x100000,False,r"Local\InputTipRust.Pointer.v1")
    if lock:
        close_handle(lock)
        raise RuntimeError("Exit the running pointer manager before this test")
    original=snapshot()
    # An independent last-resort copy protects the desktop even if the test fails.
    backups=[]
    processes=[]
    si=subprocess.STARTUPINFO()
    si.dwFlags |= 0x80
    def start(native):
        p=subprocess.Popen([str(exe),"--cursor-worker"]+(["--native-pointer"] if native else []),
                           stdin=subprocess.PIPE,startupinfo=si,creationflags=subprocess.CREATE_NO_WINDOW)
        processes.append(p)
        p.stdin.write(bytes([2]))
        p.stdin.flush()
        return p
    def crash(p):
        p.terminate();p.wait(3);p.stdin.close()
    try:
        for i,(id,name) in enumerate(zip(ROLES,("Arrow","IBeam","Hand","AppStarting"))):
            h=load(None,id)
            dc=create_dc(None)
            try: animated=not draw(dc,0,0,h,1,1,0x10000,None,3)
            finally:delete_dc(dc)
            if animated:
                with winreg.OpenKey(winreg.HKEY_CURRENT_USER,r"Control Panel\Cursors") as key:
                    path=os.path.expandvars(winreg.QueryValueEx(key,name)[0])
                backup=from_file(None,path,2,original[i][1][0],original[i][1][0],0x10)
            else:
                backup=copy_cursor(h)
            if not backup:
                raise RuntimeError("Cannot obtain desktop test backup")
            if animated and pixels(backup) != original[i]:
                destroy_cursor(backup)
                raise RuntimeError("Configured animation differs from the live cursor")
            backups.append(backup)
        first=start(False)
        assert wait(lambda:all(s!=o for s,o in zip(snapshot(),original))),"worker did not install all slots"
        crash(first)
        assert wait(lambda:snapshot()==original),"renderer crash did not restore all bitmap planes and hotspots"
        second=start(False)
        assert wait(lambda:all(s!=o for s,o in zip(snapshot(),original)))
        crash(second)
        third=start(True)
        assert wait(lambda:all(colour=="EN" for colour,_ in installed())),"next worker did not take over"
        third.stdin.close();third.wait(4)
        assert wait(lambda:snapshot()==original),"replacement worker saved a managed slot as the original"
        print("Crash and immediate takeover restored four original colour/mask bitmaps and hotspots")
    finally:
        for p in processes:
            if p.poll() is None:
                p.stdin.close();p.wait(5)
        for i,h in enumerate(backups):
            if pixels(load(None,ROLES[i]))!=original[i]:
                # SetSystemCursor consumes the supplied handle.
                assert set_role(h,ROLES[i])
            else:destroy_cursor(h)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe",type=Path)
    run(parser.parse_args().exe.resolve())
