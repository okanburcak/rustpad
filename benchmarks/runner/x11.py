"""Minimal stdlib-only X11 observer and input injector for the T079 runner.

The runner must not require xdotool, python-xlib or any network package.  It
uses ``ctypes`` against the system X11 library to:

* find the mapped RustPad window belonging to the launched process;
* capture a sampled pixel grid with ``XGetImage`` from the root window region
  occupied by RustPad (works with software/cairo and GL windows under Xvfb);
* inject key events with XTest when ``libXtst`` is available and fall back to
  ``XSendEvent`` otherwise.

Only Python's standard library is imported.  Xlib prototypes are declared
explicitly for 64-bit Linux (the Ubuntu x86_64 target).
"""

from __future__ import annotations

import ctypes
import ctypes.util
import time
from ctypes import (
    POINTER,
    Structure,
    byref,
    c_char_p,
    c_int,
    c_long,
    c_ubyte,
    c_uint,
    c_ulong,
    c_void_p,
)

__all__ = [
    "X11Client",
    "X11Error",
    "document_change",
    "document_painted",
    "frame_colors",
    "frame_diff",
    "frame_region_diff",
    "shows_empty_editor",
]

ALL_PLANES = c_ulong(-1).value
ZPIXMAP = 2
IS_VIEWABLE = 2
XA_CARDINAL = 6

KEY_PRESS_MASK = 1 << 0
KEY_RELEASE_MASK = 1 << 1
SHIFT_MASK = 1 << 0
LOCK_MASK = 1 << 1
CONTROL_MASK = 1 << 2
MOD1_MASK = 1 << 3

KEY_PRESS = 2
KEY_RELEASE = 3
REVERT_TO_PARENT = 2


class X11Error(RuntimeError):
    """An X11 operation needed for measurement failed."""


class XWindowAttributes(Structure):
    _fields_ = [
        ("x", c_int),
        ("y", c_int),
        ("width", c_int),
        ("height", c_int),
        ("border_width", c_int),
        ("depth", c_int),
        ("visual", c_void_p),
        ("root", c_ulong),
        ("c_class", c_int),
        ("bit_gravity", c_int),
        ("win_gravity", c_int),
        ("backing_store", c_int),
        ("backing_planes", c_ulong),
        ("backing_pixel", c_ulong),
        ("save_under", c_int),
        ("colormap", c_ulong),
        ("map_installed", c_int),
        ("map_state", c_int),
        ("all_event_masks", c_long),
        ("your_event_mask", c_long),
        ("do_not_propagate_mask", c_long),
        ("override_redirect", c_int),
        ("screen", c_void_p),
    ]


class XImageFuncs(Structure):
    _fields_ = [
        ("create_image", c_void_p),
        ("destroy_image", c_void_p),
        ("get_pixel", c_void_p),
        ("put_pixel", c_void_p),
        ("sub_image", c_void_p),
        ("add_pixel", c_void_p),
    ]


class XImage(Structure):
    _fields_ = [
        ("width", c_int),
        ("height", c_int),
        ("xoffset", c_int),
        ("format", c_int),
        ("data", POINTER(c_ubyte)),
        ("byte_order", c_int),
        ("bitmap_unit", c_int),
        ("bitmap_bit_order", c_int),
        ("bitmap_pad", c_int),
        ("depth", c_int),
        ("bytes_per_line", c_int),
        ("bits_per_pixel", c_int),
        ("red_mask", c_ulong),
        ("green_mask", c_ulong),
        ("blue_mask", c_ulong),
        ("obdata", c_void_p),
        ("f", XImageFuncs),
    ]


class XKeyEvent(Structure):
    _fields_ = [
        ("type", c_int),
        ("serial", c_ulong),
        ("send_event", c_int),
        ("display", c_void_p),
        ("window", c_ulong),
        ("root", c_ulong),
        ("subwindow", c_ulong),
        ("time", c_ulong),
        ("x", c_int),
        ("y", c_int),
        ("x_root", c_int),
        ("y_root", c_int),
        ("state", c_uint),
        ("keycode", c_uint),
        ("same_screen", c_int),
    ]


SELECTION_NOTIFY = 31


class XSelectionEvent(ctypes.Structure):
    _fields_ = [
        ("type", c_int),
        ("serial", c_ulong),
        ("send_event", c_int),
        ("display", c_void_p),
        ("requestor", c_ulong),
        ("selection", c_ulong),
        ("target", c_ulong),
        ("property", c_ulong),
        ("time", c_ulong),
    ]


class XSelectionNotify(ctypes.Union):
    _fields_ = [("selection", XSelectionEvent), ("pad", c_long * 24)]


def _load_library(names: list[str], required: bool = True):
    last_error = None
    candidates = list(names)
    for name in names:
        stem = name
        if stem.startswith("lib"):
            stem = stem[3:]
        stem = stem.split(".so", 1)[0]
        for probe in (name, stem):
            discovered = ctypes.util.find_library(probe)
            if discovered and discovered not in candidates:
                candidates.append(discovered)
    for name in candidates:
        try:
            return ctypes.CDLL(name)
        except OSError as error:  # pragma: no cover - platform dependent
            last_error = error
    if required:
        raise X11Error(f"could not load X11 library {names[0]}: {last_error}")
    return None


def _configure_xlib(lib) -> None:
    lib.XOpenDisplay.argtypes = [c_char_p]
    lib.XOpenDisplay.restype = c_void_p
    lib.XCloseDisplay.argtypes = [c_void_p]
    lib.XCloseDisplay.restype = c_int
    lib.XDefaultRootWindow.argtypes = [c_void_p]
    lib.XDefaultRootWindow.restype = c_ulong
    lib.XQueryTree.argtypes = [
        c_void_p,
        c_ulong,
        POINTER(c_ulong),
        POINTER(c_ulong),
        POINTER(POINTER(c_ulong)),
        POINTER(c_uint),
    ]
    lib.XQueryTree.restype = c_int
    lib.XFree.argtypes = [c_void_p]
    lib.XFree.restype = c_int
    lib.XInternAtom.argtypes = [c_void_p, c_char_p, c_int]
    lib.XInternAtom.restype = c_ulong
    lib.XGetWindowProperty.argtypes = [
        c_void_p,
        c_ulong,
        c_ulong,
        c_long,
        c_long,
        c_int,
        c_ulong,
        POINTER(c_ulong),
        POINTER(c_int),
        POINTER(c_ulong),
        POINTER(c_ulong),
        POINTER(POINTER(c_ubyte)),
    ]
    lib.XGetWindowProperty.restype = c_int
    lib.XFetchName.argtypes = [c_void_p, c_ulong, POINTER(c_char_p)]
    lib.XFetchName.restype = c_int
    lib.XGetWindowAttributes.argtypes = [
        c_void_p,
        c_ulong,
        POINTER(XWindowAttributes),
    ]
    lib.XGetWindowAttributes.restype = c_int
    lib.XGetImage.argtypes = [
        c_void_p,
        c_ulong,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_ulong,
        c_int,
    ]
    lib.XGetImage.restype = POINTER(XImage)
    lib.XSetInputFocus.argtypes = [c_void_p, c_ulong, c_int, c_ulong]
    lib.XSetInputFocus.restype = c_int
    lib.XRaiseWindow.argtypes = [c_void_p, c_ulong]
    lib.XRaiseWindow.restype = c_int
    lib.XTranslateCoordinates.argtypes = [
        c_void_p,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        POINTER(c_int),
        POINTER(c_int),
        POINTER(c_ulong),
    ]
    lib.XTranslateCoordinates.restype = c_int
    lib.XFlush.argtypes = [c_void_p]
    lib.XFlush.restype = c_int
    lib.XSync.argtypes = [c_void_p, c_int]
    lib.XSync.restype = c_int
    lib.XStringToKeysym.argtypes = [c_char_p]
    lib.XStringToKeysym.restype = c_ulong
    lib.XKeysymToKeycode.argtypes = [c_void_p, c_ulong]
    lib.XKeysymToKeycode.restype = c_uint
    lib.XSendEvent.argtypes = [c_void_p, c_ulong, c_int, c_long, c_void_p]
    lib.XSendEvent.restype = c_int
    lib.XCreateSimpleWindow.argtypes = [
        c_void_p, c_ulong, c_int, c_int, c_uint, c_uint, c_uint, c_ulong, c_ulong
    ]
    lib.XCreateSimpleWindow.restype = c_ulong
    lib.XDestroyWindow.argtypes = [c_void_p, c_ulong]
    lib.XDestroyWindow.restype = c_int
    lib.XGetSelectionOwner.argtypes = [c_void_p, c_ulong]
    lib.XGetSelectionOwner.restype = c_ulong
    lib.XCheckTypedWindowEvent.argtypes = [
        c_void_p, c_ulong, c_int, POINTER(XSelectionNotify)
    ]
    lib.XCheckTypedWindowEvent.restype = c_int
    lib.XConvertSelection.argtypes = [
        c_void_p,
        c_ulong,
        c_ulong,
        c_ulong,
        c_ulong,
        c_ulong,
    ]
    lib.XConvertSelection.restype = c_int
    lib.XDisplayWidth.argtypes = [c_void_p, c_int]
    lib.XDisplayWidth.restype = c_int
    lib.XDisplayHeight.argtypes = [c_void_p, c_int]
    lib.XDisplayHeight.restype = c_int
    lib.XServerVendor.argtypes = [c_void_p]
    lib.XServerVendor.restype = c_char_p


def _configure_xtst(xtst) -> None:
    xtst.XTestQueryExtension.argtypes = [
        c_void_p,
        POINTER(c_int),
        POINTER(c_int),
        POINTER(c_int),
        POINTER(c_int),
    ]
    xtst.XTestQueryExtension.restype = c_int
    xtst.XTestFakeKeyEvent.argtypes = [c_void_p, c_uint, c_int, c_ulong]
    xtst.XTestFakeKeyEvent.restype = c_int


def frame_diff(first, second) -> int:
    """Number of sampled cells that differ between two captured frames."""
    if first is None or second is None:
        return 1 << 30
    grid_a, cell_a = first
    grid_b, cell_b = second
    if cell_a != cell_b or len(grid_a) != len(grid_b):
        return 1 << 30
    changed = 0
    for offset in range(0, len(grid_a), cell_a):
        if grid_a[offset : offset + cell_a] != grid_b[offset : offset + cell_a]:
            changed += 1
    return changed


def frame_region_diff(
    first,
    second,
    region,
    columns: int = 128,
) -> int:
    """Number of changed sampled cells inside ``region``.

    ``region`` is ``(top, bottom, left, right)`` as fractions of the captured
    frame, matching ``DOCUMENT_REGION``. Unlike a whole-window diff, a title,
    menu, status line or dialog-panel repaint outside the region cannot satisfy
    a check that uses this helper.
    """
    if first is None or second is None:
        return 0
    grid_a, cell_a = first
    grid_b, cell_b = second
    if cell_a != cell_b or len(grid_a) != len(grid_b):
        return 0
    rows = _grid_shape(first, columns)
    if rows is None or rows <= 0:
        return 0
    top, bottom, left, right = region
    row_start = max(0, int(rows * top))
    row_end = min(rows, max(row_start + 1, int(rows * bottom)))
    column_start = max(0, int(columns * left))
    column_end = min(columns, max(column_start + 1, int(columns * right)))
    changed = 0
    for row in range(row_start, row_end):
        for column in range(column_start, column_end):
            offset = (row * columns + column) * cell_a
            if (
                grid_a[offset : offset + cell_a]
                != grid_b[offset : offset + cell_a]
            ):
                changed += 1
    return changed


def frame_colors(frame) -> int:
    """Distinct sampled pixel values in a captured frame."""
    if frame is None:
        return 0
    grid, cell = frame
    return len({grid[offset : offset + cell] for offset in range(0, len(grid), cell)})


# --------------------------------------------------------------------------
# Document-area checks
#
# Window chrome (menu bar, toolbar, tab strip, header bar, status bar) always
# supplies several colours and changes with the window title, so neither
# ``frame_colors`` nor a whole-window diff proves that a document was drawn.
# These helpers compare only the document area of a captured frame against a
# settled empty-editor reference frame from the same binary and window size.

GRID_COLUMNS = 128
GRID_ROWS = 96
# Fractions of the window (top, bottom, left, right). The top 30 % holds the
# header bar, menu bar, toolbar and tab strip (the tab label carries the file
# name); the bottom 12 % holds the status bar and the viewer status line; the
# right 10 % holds the vertical scrollbar, which appears with any long
# document even before its text is drawn.
DOCUMENT_REGION = (0.30, 0.88, 0.02, 0.90)
# A grid row counts as drawn document content when at least this many sampled
# cells in the region differ from the empty-editor reference (a scrollbar,
# cursor or one-column widget edge cannot satisfy it).
MIN_DOCUMENT_CELLS_PER_ROW = 3
# The document is painted when at least this many region rows carry content:
# several lines of text, not one status line or banner.
MIN_DOCUMENT_ROWS = 12
# Drawn text contributes ink and anti-aliased shades; a plain background
# change contributes one value.
MIN_DOCUMENT_COLORS = 3
# A frame shows the settled empty editor when at most this many region cells
# differ from the reference.
EMPTY_EDITOR_TOLERANCE_CELLS = 4


def _grid_shape(frame, columns: int):
    grid, cell = frame
    if cell <= 0 or columns <= 0 or len(grid) % cell:
        return None
    cells = len(grid) // cell
    if cells % columns:
        return None
    return cells // columns


def document_change(frame, reference, region=DOCUMENT_REGION, columns: int = GRID_COLUMNS):
    """Compare the document area of ``frame`` with ``reference``.

    Returns ``(changed_cells, content_rows, changed_colors)`` for the region
    (``changed_colors`` is capped just above ``MIN_DOCUMENT_COLORS``), or
    ``None`` when
    the frames cannot be compared (missing frame, different pixel format or
    grid shape).
    """
    if frame is None or reference is None:
        return None
    grid_a, cell_a = frame
    grid_b, cell_b = reference
    if cell_a != cell_b or len(grid_a) != len(grid_b):
        return None
    rows = _grid_shape(frame, columns)
    if rows is None or rows <= 0:
        return None
    top, bottom, left, right = region
    row_start = max(0, int(rows * top))
    row_end = min(rows, max(row_start + 1, int(rows * bottom)))
    column_start = max(0, int(columns * left))
    column_end = min(columns, max(column_start + 1, int(columns * right)))
    changed = 0
    content_rows = 0
    values = set()
    for row in range(row_start, row_end):
        row_changed = 0
        for column in range(column_start, column_end):
            offset = (row * columns + column) * cell_a
            value = grid_a[offset : offset + cell_a]
            if value != grid_b[offset : offset + cell_a]:
                row_changed += 1
                if len(values) <= MIN_DOCUMENT_COLORS:
                    values.add(value)
        changed += row_changed
        if row_changed >= MIN_DOCUMENT_CELLS_PER_ROW:
            content_rows += 1
    return changed, content_rows, len(values)


def document_painted(frame, reference, region=DOCUMENT_REGION, columns: int = GRID_COLUMNS) -> bool:
    """True when the document area shows drawn content absent from the empty editor.

    Requires changed cells on at least ``MIN_DOCUMENT_ROWS`` region rows and at
    least ``MIN_DOCUMENT_COLORS`` distinct changed pixel values, so swapping
    the editor widget for another one with a different plain background (one
    colour) is not mistaken for drawn, anti-aliased text.
    """
    change = document_change(frame, reference, region, columns)
    return (
        change is not None
        and change[1] >= MIN_DOCUMENT_ROWS
        and change[2] >= MIN_DOCUMENT_COLORS
    )


def shows_empty_editor(frame, reference, region=DOCUMENT_REGION, columns: int = GRID_COLUMNS) -> bool:
    """True when the document area matches the settled empty-editor reference."""
    change = document_change(frame, reference, region, columns)
    return change is not None and change[0] <= EMPTY_EDITOR_TOLERANCE_CELLS


class X11Client:
    """One X11 display connection used only by the benchmark process."""

    def __init__(self) -> None:
        self.lib = _load_library(["libX11.so.6", "libX11.so"])
        _configure_xlib(self.lib)
        self.xtst = _load_library(["libXtst.so.6", "libXtst.so"], required=False)
        if self.xtst is not None:
            _configure_xtst(self.xtst)
        display_name = None
        try:
            import os

            display_name = os.environ.get("DISPLAY")
        except Exception:  # pragma: no cover
            display_name = None
        encoded = display_name.encode("utf-8") if display_name else None
        self.display = self.lib.XOpenDisplay(encoded)
        if not self.display:
            raise X11Error(
                "could not open the X11 display "
                f"(DISPLAY={display_name!r}); run under Xvfb or a desktop session"
            )
        self.root = self.lib.XDefaultRootWindow(self.display)
        self.pid_atom = self.lib.XInternAtom(self.display, b"_NET_WM_PID", 0)
        self.primary_atom = self.lib.XInternAtom(self.display, b"PRIMARY", 0)
        self.utf8_atom = self.lib.XInternAtom(self.display, b"UTF8_STRING", 0)
        self.transfer_atom = self.lib.XInternAtom(
            self.display, b"RUSTPAD_BENCH_SELECTION", 0
        )
        self.input_backend = "XSendEvent"
        if self.xtst is not None:
            event_base = c_int(0)
            error_base = c_int(0)
            major = c_int(0)
            minor = c_int(0)
            try:
                available = self.xtst.XTestQueryExtension(
                    self.display,
                    byref(event_base),
                    byref(error_base),
                    byref(major),
                    byref(minor),
                )
            except Exception:  # pragma: no cover - defensive
                available = 0
            if available:
                self.input_backend = "XTest"
        self.focus_window = None

    # -- display metadata -------------------------------------------------

    def server_info(self) -> dict:
        vendor = self.lib.XServerVendor(self.display)
        vendor_text = vendor.decode("utf-8", "replace") if vendor else ""
        return {
            "vendor": vendor_text,
            "width": int(self.lib.XDisplayWidth(self.display, 0)),
            "height": int(self.lib.XDisplayHeight(self.display, 0)),
            "input_backend": self.input_backend,
        }

    def close(self) -> None:
        if getattr(self, "display", None):
            self.lib.XCloseDisplay(self.display)
            self.display = None

    # -- window discovery -------------------------------------------------

    def _children(self, window: int) -> list[int]:
        root_return = c_ulong(0)
        parent_return = c_ulong(0)
        children = POINTER(c_ulong)()
        count = c_uint(0)
        ok = self.lib.XQueryTree(
            self.display,
            window,
            byref(root_return),
            byref(parent_return),
            byref(children),
            byref(count),
        )
        if not ok:
            return []
        result = [int(children[index]) for index in range(count.value)]
        if children:
            self.lib.XFree(ctypes.cast(children, c_void_p))
        return result

    def window_attributes(self, window: int):
        attributes = XWindowAttributes()
        if not self.lib.XGetWindowAttributes(
            self.display, window, byref(attributes)
        ):
            return None
        return attributes

    def window_size(self, window: int):
        """Return ``(width, height)`` of a viewable window, else ``None``."""
        attributes = self.window_attributes(window)
        if attributes is None or attributes.map_state != IS_VIEWABLE:
            return None
        return int(attributes.width), int(attributes.height)

    def _window_title(self, window: int) -> str:
        name = c_char_p()
        if self.lib.XFetchName(self.display, window, byref(name)) and name.value:
            try:
                return name.value.decode("utf-8", "replace")
            finally:
                self.lib.XFree(ctypes.cast(name, c_void_p))
        return ""

    def _window_pid(self, window: int):
        actual_type = c_ulong(0)
        actual_format = c_int(0)
        nitems = c_ulong(0)
        bytes_after = c_ulong(0)
        prop = POINTER(c_ubyte)()
        status = self.lib.XGetWindowProperty(
            self.display,
            window,
            self.pid_atom,
            0,
            1,
            0,
            XA_CARDINAL,
            byref(actual_type),
            byref(actual_format),
            byref(nitems),
            byref(bytes_after),
            byref(prop),
        )
        if status != 0 or not prop:
            return None
        try:
            if actual_format.value != 32 or nitems.value < 1:
                return None
            return int(ctypes.cast(prop, POINTER(c_ulong))[0])
        finally:
            self.lib.XFree(ctypes.cast(prop, c_void_p))

    def find_window_now(self, pid: int, title_hint: str):
        """Return the best mapped window belonging to ``pid`` or ``None``.

        Only viewable candidate windows whose ``_NET_WM_PID`` equals ``pid``
        and (when ``title_hint`` is non-empty) whose title contains
        ``title_hint`` qualify. A stale window from another process with the
        same document title, and unrelated unscored mapped windows, are never
        returned as candidates.
        """
        candidates = []

        def consider(window: int, depth: int) -> None:
            attributes = self.window_attributes(window)
            if attributes is not None and attributes.map_state == IS_VIEWABLE:
                width = attributes.width
                height = attributes.height
                if (
                    width >= 80
                    and height >= 80
                    and self._window_pid(window) == pid
                ):
                    title = self._window_title(window)
                    title_matches = bool(title_hint) and (
                        title_hint.lower() in title.lower()
                    )
                    if not title_hint or title_matches:
                        score = 2 if title_matches else 0
                        candidates.append(
                            (score, width * height, int(window), title)
                        )
            if depth <= 0:
                return
            for child in self._children(window):
                consider(child, depth - 1)

        for child in self._children(self.root):
            consider(child, 3)
        if not candidates:
            return None
        candidates.sort(reverse=True)
        return candidates[0][2]

    # -- focus and capture ------------------------------------------------

    def focus(self, window: int) -> None:
        self.focus_window = int(window)
        self.lib.XRaiseWindow(self.display, window)
        self.lib.XSetInputFocus(self.display, window, REVERT_TO_PARENT, 0)
        self.lib.XSync(self.display, 0)

    def capture_grid(self, window: int, columns: int = 128, rows: int = 96):
        """Capture a sampled pixel grid from the window's root region."""
        attributes = self.window_attributes(window)
        if attributes is None or attributes.map_state != IS_VIEWABLE:
            return None
        width = int(attributes.width)
        height = int(attributes.height)
        if width <= 0 or height <= 0:
            return None
        dest_x = c_int(0)
        dest_y = c_int(0)
        child = c_ulong(0)
        if not self.lib.XTranslateCoordinates(
            self.display,
            window,
            self.root,
            0,
            0,
            byref(dest_x),
            byref(dest_y),
            byref(child),
        ):
            dest_x = c_int(int(attributes.x))
            dest_y = c_int(int(attributes.y))
        screen_width = int(self.lib.XDisplayWidth(self.display, 0))
        screen_height = int(self.lib.XDisplayHeight(self.display, 0))
        x0 = max(0, int(dest_x.value))
        y0 = max(0, int(dest_y.value))
        width = min(width, screen_width - x0)
        height = min(height, screen_height - y0)
        if width <= 0 or height <= 0:
            return None
        image = self.lib.XGetImage(
            self.display,
            self.root,
            x0,
            y0,
            width,
            height,
            ALL_PLANES,
            ZPIXMAP,
        )
        if not image:
            return None
        try:
            image_width = int(image.contents.width)
            image_height = int(image.contents.height)
            bytes_per_line = int(image.contents.bytes_per_line)
            bits_per_pixel = int(image.contents.bits_per_pixel)
            if image_width <= 0 or image_height <= 0 or bits_per_pixel <= 0:
                return None
            cell = max(1, bits_per_pixel // 8)
            data_pointer = ctypes.cast(image.contents.data, c_void_p).value
            if not data_pointer:
                return None
            raw = ctypes.string_at(data_pointer, bytes_per_line * image_height)
            sampled = bytearray()
            for row in range(rows):
                y = min(image_height - 1, (row * image_height) // rows)
                row_offset = y * bytes_per_line
                for column in range(columns):
                    x = min(image_width - 1, (column * image_width) // columns)
                    offset = row_offset + x * cell
                    sampled.extend(raw[offset : offset + cell])
            return (bytes(sampled), cell)
        finally:
            self._destroy_image(image)

    def _destroy_image(self, image) -> None:
        destroy_pointer = image.contents.f.destroy_image
        if destroy_pointer:
            destroy = ctypes.CFUNCTYPE(c_int, POINTER(XImage))(destroy_pointer)
            destroy(image)
            return
        # Defensive fallback if a platform returns a custom XImage without the
        # destroy callback: release both the buffer and the struct.
        if image.contents.data:
            self.lib.XFree(ctypes.cast(image.contents.data, c_void_p))
        self.lib.XFree(ctypes.cast(image, c_void_p))

    # -- input ------------------------------------------------------------

    def _read_primary_property(self, requestor: int, max_bytes: int):
        actual_type = c_ulong()
        actual_format = c_int()
        nitems = c_ulong()
        bytes_after = c_ulong()
        data = POINTER(c_ubyte)()
        status = self.lib.XGetWindowProperty(
            self.display, requestor, self.transfer_atom, 0,
            (max_bytes + 3) // 4, 0, self.utf8_atom, byref(actual_type),
            byref(actual_format), byref(nitems), byref(bytes_after), byref(data),
        )
        try:
            if (
                status != 0
                or actual_type.value != self.utf8_atom
                or actual_format.value != 8
                or bytes_after.value
                or nitems.value > max_bytes
            ):
                return None
            try:
                return ctypes.string_at(data, nitems.value).decode("utf-8")
            except UnicodeDecodeError:
                return None
        finally:
            if data:
                self.lib.XFree(ctypes.cast(data, c_void_p))

    def read_primary_text(self, timeout_ms: int = 250, max_bytes: int = 4096):
        """Read a bounded UTF-8 PRIMARY selection on a private X11 requestor.

        Return None on a refused, timed out, or oversized conversion. Each
        request gets its own unmapped window and never changes the owner.
        """
        lib, display = self.lib, self.display
        if not display or not lib.XGetSelectionOwner(display, self.primary_atom):
            return None
        requestor = lib.XCreateSimpleWindow(display, self.root, 0, 0, 1, 1, 0, 0, 0)
        try:
            lib.XConvertSelection(
                display, self.primary_atom, self.utf8_atom, self.transfer_atom, requestor, 0
            )
            lib.XFlush(display)
            event = XSelectionNotify()
            deadline = time.monotonic() + timeout_ms / 1000.0
            while True:
                if lib.XCheckTypedWindowEvent(display, requestor, SELECTION_NOTIFY, byref(event)):
                    if event.selection.property != self.transfer_atom:
                        return None
                    return self._read_primary_property(requestor, max_bytes)
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                time.sleep(min(0.005, remaining))
        finally:
            lib.XDestroyWindow(display, requestor)
            lib.XFlush(display)

    def _keycode(self, keysym_name: str) -> int:
        aliases = {"Page_Down": "Next", "Page_Up": "Prior"}
        names = [keysym_name]
        if keysym_name in aliases:
            names.append(aliases[keysym_name])
        keycode = 0
        for name in names:
            keysym = self.lib.XStringToKeysym(name.encode("ascii"))
            if keysym:
                keycode = int(self.lib.XKeysymToKeycode(self.display, keysym))
                if keycode:
                    return keycode
        if not keycode:
            raise X11Error(f"no keycode for keysym {keysym_name!r}")
        return keycode

    def _send_event_key(self, keycode: int, pressed: bool, state: int) -> None:
        if not self.focus_window:
            raise X11Error("no focused window for XSendEvent input")
        event = XKeyEvent()
        event.type = KEY_PRESS if pressed else KEY_RELEASE
        event.serial = 0
        event.send_event = 1
        event.display = ctypes.c_void_p(self.display)
        event.window = self.focus_window
        event.root = self.root
        event.subwindow = 0
        event.time = 0
        event.x = 0
        event.y = 0
        event.x_root = 0
        event.y_root = 0
        event.state = state
        event.keycode = keycode
        event.same_screen = 1
        mask = KEY_PRESS_MASK if pressed else KEY_RELEASE_MASK
        self.lib.XSendEvent(
            self.display,
            self.focus_window,
            1,
            mask,
            ctypes.byref(event),
        )

    def send_key(
        self,
        keysym_name: str,
        *,
        ctrl: bool = False,
        shift: bool = False,
        alt: bool = False,
    ) -> None:
        """Inject one key press/release with the requested modifiers."""
        keycode = self._keycode(keysym_name)
        if self.input_backend == "XTest":
            modifiers = []
            if ctrl:
                modifiers.append(self._keycode("Control_L"))
            if shift:
                modifiers.append(self._keycode("Shift_L"))
            if alt:
                modifiers.append(self._keycode("Alt_L"))
            for modifier in modifiers:
                self.xtst.XTestFakeKeyEvent(self.display, modifier, 1, 0)
            self.xtst.XTestFakeKeyEvent(self.display, keycode, 1, 0)
            self.xtst.XTestFakeKeyEvent(self.display, keycode, 0, 0)
            for modifier in reversed(modifiers):
                self.xtst.XTestFakeKeyEvent(self.display, modifier, 0, 0)
            self.lib.XFlush(self.display)
            return
        state = 0
        if shift:
            state |= SHIFT_MASK
        if ctrl:
            state |= CONTROL_MASK
        if alt:
            state |= MOD1_MASK
        self._send_event_key(keycode, True, state)
        self._send_event_key(keycode, False, state)
        self.lib.XFlush(self.display)

    def send_text(self, text: str) -> None:
        shift_map = {
            "!": "1",
            "@": "2",
            "#": "3",
            "$": "4",
            "%": "5",
            "^": "6",
            "&": "7",
            "*": "8",
            "(": "9",
            ")": "0",
            "_": "minus",
            "+": "equal",
            "{": "bracketleft",
            "}": "bracketright",
            "|": "backslash",
            ":": "semicolon",
            '"': "apostrophe",
            "<": "comma",
            ">": "period",
            "?": "slash",
            "~": "grave",
        }
        for character in text:
            if character == " ":
                self.send_key("space")
            elif "A" <= character <= "Z":
                self.send_key(character.lower(), shift=True)
            elif character in shift_map:
                self.send_key(shift_map[character], shift=True)
            elif character.isascii() and character.isprintable():
                self.send_key(character)
            else:
                raise X11Error(
                    f"cannot inject non-ASCII query character {character!r}"
                )


def wait_until(deadline_seconds: float, poll_seconds: float, check):
    """Poll ``check`` until truthy or the deadline expires."""
    deadline = time.monotonic() + deadline_seconds
    while True:
        value = check()
        if value:
            return value
        if time.monotonic() >= deadline:
            return None
        time.sleep(poll_seconds)
