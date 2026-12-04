#!/usr/bin/env python3
"""Send real X11 shortcuts to the focused Coterm WebKit window under xvfb."""

import ctypes
import json
from pathlib import Path
import sys
import time


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: smoke-desktop-shortcuts.py USER_DATA_DIR APP_LOG")
    user_data = Path(sys.argv[1])
    app_log = Path(sys.argv[2])

    x11 = ctypes.CDLL("libX11.so.6")
    xtst = ctypes.CDLL("libXtst.so.6")
    display_p = ctypes.c_void_p
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = display_p
    x11.XCloseDisplay.argtypes = [display_p]
    x11.XKeysymToKeycode.argtypes = [display_p, ctypes.c_ulong]
    x11.XKeysymToKeycode.restype = ctypes.c_ubyte
    x11.XFlush.argtypes = [display_p]
    xtst.XTestFakeKeyEvent.argtypes = [
        display_p,
        ctypes.c_uint,
        ctypes.c_int,
        ctypes.c_ulong,
    ]
    xtst.XTestFakeKeyEvent.restype = ctypes.c_int

    display = x11.XOpenDisplay(None)
    if not display:
        raise RuntimeError("XOpenDisplay failed; the shortcut smoke requires xvfb/X11")

    def key_event(keysym: int, pressed: bool) -> None:
        keycode = x11.XKeysymToKeycode(display, keysym)
        if not keycode:
            raise RuntimeError(f"no X11 keycode for keysym {keysym:#x}")
        if not xtst.XTestFakeKeyEvent(display, keycode, int(pressed), 0):
            raise RuntimeError(f"XTestFakeKeyEvent failed for keysym {keysym:#x}")
        x11.XFlush(display)

    def shortcut(keysym: int, *, shift: bool = False) -> None:
        control = 0xFFE3
        left_shift = 0xFFE1
        key_event(control, True)
        if shift:
            key_event(left_shift, True)
        key_event(keysym, True)
        key_event(keysym, False)
        if shift:
            key_event(left_shift, False)
        key_event(control, False)

    def wait_for(description: str, predicate) -> None:
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(0.05)
        raise RuntimeError(f"timed out waiting for {description}")

    def saved_factor(expected: float) -> bool:
        try:
            value = json.loads((user_data / "ui-zoom.json").read_text(encoding="utf-8"))
        except (FileNotFoundError, json.JSONDecodeError):
            return False
        return value == {"factor": expected}

    def page_load_count() -> int:
        return app_log.read_text(encoding="utf-8").count("Coterm renderer page loaded")

    try:
        # Ctrl+Equal must update native zoom and persist the exact Electron shape.
        shortcut(ord("="))
        wait_for("Ctrl+Equal to persist 1.1", lambda: saved_factor(1.1))
        # Ctrl+Digit0 restores the default and exercises a second FIFO write.
        shortcut(ord("0"))
        wait_for("Ctrl+Digit0 to persist 1", lambda: saved_factor(1))
        # Only Ctrl+Shift+R reloads. The same-URL navigation policy must allow it.
        previous_loads = page_load_count()
        shortcut(ord("r"), shift=True)
        wait_for(
            "the manual same-window reload",
            lambda: page_load_count() > previous_loads,
        )
        print("PASS: native Ctrl+Equal, Ctrl+Digit0 and Ctrl+Shift+R delivered")
    finally:
        x11.XCloseDisplay(display)


if __name__ == "__main__":
    main()
