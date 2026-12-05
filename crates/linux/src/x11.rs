//! Direct X11 screen capture and input, for X sessions without a working
//! ScreenCast portal (GNOME Flashback, Xfce, i3, Xvfb/automation boxes, ...).
//!
//! - Capture: MIT-SHM `XShmGetImage` of the root window, cropped to one
//!   RandR output's CRTC rectangle (plain `XGetImage` if SHM isn't usable,
//!   e.g. a forwarded display). XDamage, when present, skips unchanged frames.
//! - Cursor: XFixes cursor image (shape) + `XQueryPointer` (position), sent as
//!   metadata or blended into the frame.
//! - Monitors: RandR outputs with an active CRTC; mirrored outputs (`xrandr
//!   --same-as`) are listed separately and capture the same rectangle.
//! - Input: XTest. X keycodes are evdev codes + 8 on every evdev/libinput
//!   server, which is what Xorg uses today.
//!
//! All libraries are loaded at runtime like the rest of this crate. Xlib's
//! default error handler exits the process, so a chaining handler records
//! errors on our own connections and passes others on.

use crate::dylib;
use crate::portal::StreamInfo;
use sard_core::clock;
use sard_core::media::{CursorMode, CursorShape, CursorUpdate};
use sard_core::{debug, warn};
use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, String>;

type Display = c_void;
type Window = c_ulong;
type Bool = c_int;
type ErrorHandler = Option<unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int>;

#[repr(C)]
pub struct XErrorEvent {
    type_: c_int,
    display: *mut Display,
    resourceid: c_ulong,
    serial: c_ulong,
    error_code: u8,
    request_code: u8,
    minor_code: u8,
}

#[repr(C)]
struct Visual {
    ext_data: *mut c_void,
    visualid: c_ulong,
    class: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
    bits_per_rgb: c_int,
    map_entries: c_int,
}

#[repr(C)]
struct XImage {
    width: c_int,
    height: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut c_char,
    byte_order: c_int,
    bitmap_unit: c_int,
    bitmap_bit_order: c_int,
    bitmap_pad: c_int,
    depth: c_int,
    bytes_per_line: c_int,
    bits_per_pixel: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
    obdata: *mut c_char,
    create_image: *mut c_void,
    destroy_image: Option<unsafe extern "C" fn(*mut XImage) -> c_int>,
    get_pixel: *mut c_void,
    put_pixel: *mut c_void,
    sub_image: *mut c_void,
    add_pixel: *mut c_void,
}

#[repr(C)]
struct XShmSegmentInfo {
    shmseg: c_ulong,
    shmid: c_int,
    shmaddr: *mut c_char,
    read_only: Bool,
}

#[repr(C)]
struct XFixesCursorImage {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    cursor_serial: c_ulong,
    pixels: *mut c_ulong,
    atom: c_ulong,
    name: *const c_char,
}

#[repr(C)]
struct XRRScreenResources {
    timestamp: c_ulong,
    config_timestamp: c_ulong,
    ncrtc: c_int,
    crtcs: *mut c_ulong,
    noutput: c_int,
    outputs: *mut c_ulong,
    nmode: c_int,
    modes: *mut c_void,
}

#[repr(C)]
struct XRROutputInfo {
    timestamp: c_ulong,
    crtc: c_ulong,
    name: *mut c_char,
    name_len: c_int,
    mm_width: c_ulong,
    mm_height: c_ulong,
    connection: u16,
    subpixel_order: u16,
    ncrtc: c_int,
    crtcs: *mut c_ulong,
    nclone: c_int,
    clones: *mut c_ulong,
    nmode: c_int,
    npreferred: c_int,
    modes: *mut c_ulong,
}

#[repr(C)]
struct XRRCrtcInfo {
    timestamp: c_ulong,
    x: c_int,
    y: c_int,
    width: c_uint,
    height: c_uint,
    mode: c_ulong,
    rotation: u16,
    noutput: c_int,
    outputs: *mut c_ulong,
    rotations: u16,
    npossible: c_int,
    possible: *mut c_ulong,
}

/// `XEvent` is a union of 24 longs; only `type` (the first int) is read.
#[repr(C)]
struct XEvent {
    pad: [c_long; 24],
}

const ZPIXMAP: c_int = 2;
const LSB_FIRST: c_int = 0;
const ALL_PLANES: c_ulong = !0;
const RR_CONNECTED: u16 = 0;
const RR_SCREEN_CHANGE_NOTIFY_MASK: c_int = 1 << 0;
const RR_CRTC_CHANGE_NOTIFY_MASK: c_int = 1 << 1;
const RR_OUTPUT_CHANGE_NOTIFY_MASK: c_int = 1 << 2;
const XFIXES_DISPLAY_CURSOR_NOTIFY_MASK: c_ulong = 1;
const XFIXES_CURSOR_NOTIFY: c_int = 1;
const XDAMAGE_REPORT_NON_EMPTY: c_int = 3;
const RR_NOTIFY: c_int = 1;

dylib! { struct Xlib ["libX11.so.6", "libX11.so"] {
    fn XInitThreads() -> c_int;
    fn XOpenDisplay(*const c_char) -> *mut Display;
    fn XCloseDisplay(*mut Display) -> c_int;
    fn XDefaultScreen(*mut Display) -> c_int;
    fn XRootWindow(*mut Display, c_int) -> Window;
    fn XDefaultVisual(*mut Display, c_int) -> *mut Visual;
    fn XDefaultDepth(*mut Display, c_int) -> c_int;
    fn XDisplayString(*mut Display) -> *const c_char;
    fn XConnectionNumber(*mut Display) -> c_int;
    fn XGetGeometry(*mut Display, c_ulong, *mut Window, *mut c_int, *mut c_int, *mut c_uint, *mut c_uint, *mut c_uint, *mut c_uint) -> c_int;
    fn XSync(*mut Display, Bool) -> c_int;
    fn XFlush(*mut Display) -> c_int;
    fn XFree(*mut c_void) -> c_int;
    fn XPending(*mut Display) -> c_int;
    fn XNextEvent(*mut Display, *mut XEvent) -> c_int;
    fn XQueryPointer(*mut Display, Window, *mut Window, *mut Window, *mut c_int, *mut c_int, *mut c_int, *mut c_int, *mut c_uint) -> Bool;
    fn XGetImage(*mut Display, c_ulong, c_int, c_int, c_uint, c_uint, c_ulong, c_int) -> *mut XImage;
    fn XSetErrorHandler(ErrorHandler) -> ErrorHandler;
    fn XGetErrorText(*mut Display, c_int, *mut c_char, c_int) -> c_int;
} }

dylib! { struct Xext ["libXext.so.6", "libXext.so"] {
    fn XShmQueryExtension(*mut Display) -> Bool;
    fn XShmCreateImage(*mut Display, *mut Visual, c_uint, c_int, *mut c_char, *mut XShmSegmentInfo, c_uint, c_uint) -> *mut XImage;
    fn XShmAttach(*mut Display, *mut XShmSegmentInfo) -> Bool;
    fn XShmDetach(*mut Display, *mut XShmSegmentInfo) -> Bool;
    fn XShmGetImage(*mut Display, c_ulong, *mut XImage, c_int, c_int, c_ulong) -> Bool;
} }

dylib! { struct Xfixes ["libXfixes.so.3", "libXfixes.so"] {
    fn XFixesQueryExtension(*mut Display, *mut c_int, *mut c_int) -> Bool;
    fn XFixesQueryVersion(*mut Display, *mut c_int, *mut c_int) -> c_int;
    fn XFixesSelectCursorInput(*mut Display, Window, c_ulong) -> ();
    fn XFixesGetCursorImage(*mut Display) -> *mut XFixesCursorImage;
} }

dylib! { struct Xrandr ["libXrandr.so.2", "libXrandr.so"] {
    fn XRRQueryExtension(*mut Display, *mut c_int, *mut c_int) -> Bool;
    fn XRRQueryVersion(*mut Display, *mut c_int, *mut c_int) -> c_int;
    fn XRRSelectInput(*mut Display, Window, c_int) -> ();
    fn XRRGetScreenResourcesCurrent(*mut Display, Window) -> *mut XRRScreenResources;
    fn XRRFreeScreenResources(*mut XRRScreenResources) -> ();
    fn XRRGetOutputInfo(*mut Display, *mut XRRScreenResources, c_ulong) -> *mut XRROutputInfo;
    fn XRRFreeOutputInfo(*mut XRROutputInfo) -> ();
    fn XRRGetCrtcInfo(*mut Display, *mut XRRScreenResources, c_ulong) -> *mut XRRCrtcInfo;
    fn XRRFreeCrtcInfo(*mut XRRCrtcInfo) -> ();
    fn XRRGetOutputPrimary(*mut Display, Window) -> c_ulong;
} }

dylib! { struct Xtst ["libXtst.so.6", "libXtst.so"] {
    fn XTestQueryExtension(*mut Display, *mut c_int, *mut c_int, *mut c_int, *mut c_int) -> Bool;
    fn XTestFakeKeyEvent(*mut Display, c_uint, Bool, c_ulong) -> c_int;
    fn XTestFakeButtonEvent(*mut Display, c_uint, Bool, c_ulong) -> c_int;
    fn XTestFakeMotionEvent(*mut Display, c_int, c_int, c_int, c_ulong) -> c_int;
    fn XTestFakeRelativeMotionEvent(*mut Display, c_int, c_int, c_ulong) -> c_int;
} }

dylib! { struct Xdamage ["libXdamage.so.1", "libXdamage.so"] {
    fn XDamageQueryExtension(*mut Display, *mut c_int, *mut c_int) -> Bool;
    fn XDamageCreate(*mut Display, c_ulong, c_int) -> c_ulong;
    fn XDamageSubtract(*mut Display, c_ulong, c_ulong, c_ulong) -> ();
    fn XDamageDestroy(*mut Display, c_ulong) -> ();
} }

struct Libs {
    x: Xlib,
    ext: Option<Xext>,
    fixes: Option<Xfixes>,
    rr: Option<Xrandr>,
    tst: Option<Xtst>,
    damage: Option<Xdamage>,
}

fn libs() -> Result<&'static Libs> {
    static L: OnceLock<std::result::Result<Libs, String>> = OnceLock::new();
    L.get_or_init(|| {
        let x = Xlib::load()?;
        // SAFETY: no Xlib state yet on this path; harmless if already done
        // (libX11 >= 1.8 calls it from XOpenDisplay anyway).
        unsafe { (x.XInitThreads)() };
        Ok(Libs {
            x,
            ext: Xext::load().map_err(|e| debug!("x11: {e}")).ok(),
            fixes: Xfixes::load().map_err(|e| debug!("x11: {e}")).ok(),
            rr: Xrandr::load().map_err(|e| debug!("x11: {e}")).ok(),
            tst: Xtst::load().map_err(|e| debug!("x11: {e}")).ok(),
            damage: Xdamage::load().map_err(|e| debug!("x11: {e}")).ok(),
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

// ---------------------------------------------------------------------------
// Error handling
// ---------------------------------------------------------------------------

/// Errors on our connections, by display pointer: (error code, request, minor).
/// (display pointer, first unread error: code, request, minor request).
type ErrorSlot = (usize, Option<(u8, u8, u8)>);
static ERRORS: Mutex<Vec<ErrorSlot>> = Mutex::new(Vec::new());
static PREVIOUS: OnceLock<ErrorHandler> = OnceLock::new();

unsafe extern "C" fn on_error(dpy: *mut Display, e: *mut XErrorEvent) -> c_int {
    if let Ok(mut errs) = ERRORS.lock()
        && let Some(slot) = errs.iter_mut().find(|(d, _)| *d == dpy as usize)
    {
        // SAFETY: Xlib passes a valid event.
        let e = unsafe { &*e };
        slot.1.get_or_insert((e.error_code, e.request_code, e.minor_code));
        return 0;
    }
    match PREVIOUS.get().copied().flatten() {
        // SAFETY: the handler that was installed before ours.
        Some(prev) => unsafe { prev(dpy, e) },
        None => 0,
    }
}

/// One Xlib connection, used by a single thread at a time.
struct Conn {
    l: &'static Libs,
    dpy: *mut Display,
    screen: c_int,
    root: Window,
}

// SAFETY: a connection is created on one thread and then used only by the
// thread that owns the capture source / input sink.
unsafe impl Send for Conn {}

impl Conn {
    fn open() -> Result<Conn> {
        let l = libs()?;
        // SAFETY: NULL = $DISPLAY.
        let dpy = unsafe { (l.x.XOpenDisplay)(std::ptr::null()) };
        if dpy.is_null() {
            let name = std::env::var("DISPLAY").unwrap_or_default();
            return Err(if name.is_empty() {
                "no X display ($DISPLAY is not set)".into()
            } else {
                format!("cannot open X display {name} (check $DISPLAY / $XAUTHORITY)")
            });
        }
        PREVIOUS.get_or_init(|| {
            // SAFETY: installing a process-wide handler that chains to the old one.
            unsafe { (l.x.XSetErrorHandler)(Some(on_error)) }
        });
        ERRORS.lock().unwrap().push((dpy as usize, None));
        // SAFETY: valid display.
        let screen = unsafe { (l.x.XDefaultScreen)(dpy) };
        let root = unsafe { (l.x.XRootWindow)(dpy, screen) };
        Ok(Conn { l, dpy, screen, root })
    }

    fn name(&self) -> String {
        // SAFETY: valid display; returns a static string.
        let p = unsafe { (self.l.x.XDisplayString)(self.dpy) };
        if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
    }

    /// Round-trip and return the first X error since the last check, if any.
    fn check(&self, what: &str) -> Result<()> {
        // SAFETY: valid display.
        unsafe { (self.l.x.XSync)(self.dpy, 0) };
        let e = {
            let mut errs = ERRORS.lock().unwrap();
            errs.iter_mut().find(|(d, _)| *d == self.dpy as usize).and_then(|s| s.1.take())
        };
        match e {
            None => Ok(()),
            Some((code, req, minor)) => {
                let mut buf = [0 as c_char; 128];
                // SAFETY: buffer of the given length.
                unsafe { (self.l.x.XGetErrorText)(self.dpy, code as c_int, buf.as_mut_ptr(), buf.len() as c_int) };
                let text = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
                Err(format!("{what}: X error {text} (request {req}.{minor})"))
            }
        }
    }

    fn root_size(&self) -> (u32, u32) {
        let (mut r, mut x, mut y, mut w, mut h, mut b, mut d) = (0, 0, 0, 0, 0, 0, 0);
        // SAFETY: valid display and root window.
        unsafe { (self.l.x.XGetGeometry)(self.dpy, self.root, &mut r, &mut x, &mut y, &mut w, &mut h, &mut b, &mut d) };
        (w, h)
    }

    fn pointer(&self) -> Option<(i32, i32)> {
        let (mut r, mut c, mut rx, mut ry, mut wx, mut wy, mut m) = (0, 0, 0, 0, 0, 0, 0);
        // SAFETY: valid display and root window.
        let same = unsafe {
            (self.l.x.XQueryPointer)(self.dpy, self.root, &mut r, &mut c, &mut rx, &mut ry, &mut wx, &mut wy, &mut m)
        };
        (same != 0).then_some((rx, ry))
    }

    fn extension(&self, f: impl FnOnce(&mut c_int, &mut c_int) -> Bool) -> Option<c_int> {
        let (mut ev, mut err) = (0, 0);
        (f(&mut ev, &mut err) != 0).then_some(ev)
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        ERRORS.lock().unwrap().retain(|(d, _)| *d != self.dpy as usize);
        // SAFETY: we own the connection.
        unsafe { (self.l.x.XCloseDisplay)(self.dpy) };
    }
}

// ---------------------------------------------------------------------------
// Session detection and monitors
// ---------------------------------------------------------------------------

/// This login session is an X11 one (so capturing the root window is the
/// real desktop, unlike Xwayland's).
pub fn is_x11_session() -> bool {
    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("x11") => true,
        Ok("wayland") => false,
        _ => std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some(),
    }
}

/// One RandR output with an active CRTC (or the whole screen without RandR).
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// Connector name ("HDMI-0"), or "Desktop".
    pub name: String,
    /// Rectangle on the root window, in pixels.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl Output {
    pub fn stream(&self, id: u32) -> StreamInfo {
        StreamInfo {
            node_id: id,
            position: (self.x, self.y),
            size: (self.width as i32, self.height as i32),
            output: Some(self.name.clone()),
        }
    }
}

fn outputs_of(c: &Conn) -> Vec<Output> {
    let mut v = Vec::new();
    if let Some(rr) = &c.l.rr
        && c.extension(|e, r| unsafe { (rr.XRRQueryExtension)(c.dpy, e, r) }).is_some()
    {
        // SAFETY: valid display/root; everything returned is freed below.
        unsafe {
            let res = (rr.XRRGetScreenResourcesCurrent)(c.dpy, c.root);
            if !res.is_null() {
                let primary = (rr.XRRGetOutputPrimary)(c.dpy, c.root);
                let r = &*res;
                for i in 0..r.noutput.max(0) as usize {
                    let id = *r.outputs.add(i);
                    let oi = (rr.XRRGetOutputInfo)(c.dpy, res, id);
                    if oi.is_null() {
                        continue;
                    }
                    let o = &*oi;
                    if o.connection == RR_CONNECTED && o.crtc != 0 {
                        let ci = (rr.XRRGetCrtcInfo)(c.dpy, res, o.crtc);
                        if !ci.is_null() {
                            let cr = &*ci;
                            if cr.mode != 0 && cr.width > 0 && cr.height > 0 {
                                let bytes = std::slice::from_raw_parts(o.name.cast::<u8>(), o.name_len.max(0) as usize);
                                v.push(Output {
                                    name: String::from_utf8_lossy(bytes).into_owned(),
                                    x: cr.x,
                                    y: cr.y,
                                    width: cr.width,
                                    height: cr.height,
                                    primary: id == primary,
                                });
                            }
                            (rr.XRRFreeCrtcInfo)(ci);
                        }
                    }
                    (rr.XRRFreeOutputInfo)(oi);
                }
                (rr.XRRFreeScreenResources)(res);
            }
        }
        let _ = c.check("RandR");
    }
    if v.is_empty() {
        let (w, h) = c.root_size();
        v.push(Output { name: "Desktop".into(), x: 0, y: 0, width: w, height: h, primary: true });
    }
    v
}

/// Index of the output to start with: `display` is 1-based (0 = primary).
pub fn initial_output(outputs: &[Output], display: u32) -> usize {
    match display {
        0 => outputs.iter().position(|o| o.primary).unwrap_or(0),
        n => (n as usize - 1).min(outputs.len().saturating_sub(1)),
    }
}

/// Outputs that show the same rectangle (`xrandr --same-as`), for the log.
pub fn mirror_groups(outputs: &[Output]) -> Vec<Vec<String>> {
    type Rect = (i32, i32, u32, u32);
    let mut groups: Vec<(Rect, Vec<String>)> = Vec::new();
    for o in outputs {
        let k = (o.x, o.y, o.width, o.height);
        match groups.iter_mut().find(|(g, _)| *g == k) {
            Some((_, names)) => names.push(o.name.clone()),
            None => groups.push((k, vec![o.name.clone()])),
        }
    }
    groups.into_iter().map(|(_, n)| n).filter(|n| n.len() > 1).collect()
}

/// What the X11 backend can use here, for `sard info` and logs.
pub fn probe() -> Result<String> {
    let c = Conn::open()?;
    let l = c.l;
    let mut have = Vec::new();
    let shm = l.ext.as_ref().is_some_and(|e| unsafe { (e.XShmQueryExtension)(c.dpy) } != 0);
    have.push(if shm { "MIT-SHM" } else { "XGetImage (no MIT-SHM)" });
    if l.fixes.as_ref().is_some_and(|f| c.extension(|e, r| unsafe { (f.XFixesQueryExtension)(c.dpy, e, r) }).is_some())
    {
        have.push("XFixes cursor");
    }
    if l.damage
        .as_ref()
        .is_some_and(|d| c.extension(|e, r| unsafe { (d.XDamageQueryExtension)(c.dpy, e, r) }).is_some())
    {
        have.push("XDamage");
    }
    if l.rr.as_ref().is_some_and(|rr| c.extension(|e, r| unsafe { (rr.XRRQueryExtension)(c.dpy, e, r) }).is_some()) {
        have.push("RandR");
    }
    let input = if Input::supported(&c) { "XTest input" } else { "no XTest: view-only" };
    let outs = outputs_of(&c);
    let names: Vec<String> =
        outs.iter().map(|o| format!("{} {}x{}+{}+{}", o.name, o.width, o.height, o.x, o.y)).collect();
    Ok(format!("{} ({}, {input}); outputs: {}", c.name(), have.join(", "), names.join(", ")))
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// Shared-memory image of one capture rectangle.
struct Shm {
    info: Box<XShmSegmentInfo>,
    image: *mut XImage,
}

/// A captured frame; valid until the next call into the grabber.
pub struct Grabbed {
    pub ptr: *const u8,
    pub stride: usize,
    pub len: usize,
    pub width: u32,
    pub height: u32,
    pub capture_us: u64,
}

/// Cursor image (premultiplied ARGB → straight RGBA) and where it is.
#[derive(Default)]
struct CursorState {
    serial: u32,
    hot: (u32, u32),
    size: (u32, u32),
    rgba: Vec<u8>,
    transparent: bool,
    /// Root position of the pointer.
    pos: Option<(i32, i32)>,
    /// Last reported (position relative to the rect, visible).
    sent: Option<((i32, i32), bool)>,
    shape_dirty: bool,
    /// The image changed since the last fetch (CursorNotify).
    stale: bool,
}

pub struct Grabber {
    c: Conn,
    visual: *mut Visual,
    depth: c_int,
    shm: Option<Shm>,
    use_shm: bool,
    /// Capture rectangle on the root window.
    rect: (i32, i32, u32, u32),
    /// XGetImage fallback: last image (freed on the next grab).
    plain: *mut XImage,
    interval: Duration,
    next_due: Instant,
    last_grab: Instant,
    damage: Option<(c_ulong, c_int)>,
    damaged: bool,
    fixes_event: Option<c_int>,
    rr_event: Option<c_int>,
    layout_changed: bool,
    pub cursor_mode: CursorMode,
    cursor: CursorState,
}

// SAFETY: see `Conn`; the raw images belong to this grabber's connection.
unsafe impl Send for Grabber {}

impl Grabber {
    pub fn new(cursor_mode: CursorMode, fps: u32) -> Result<(Grabber, Vec<Output>)> {
        let c = Conn::open()?;
        let l = c.l;
        // SAFETY: valid display/screen.
        let (visual, depth) = unsafe { ((l.x.XDefaultVisual)(c.dpy, c.screen), (l.x.XDefaultDepth)(c.dpy, c.screen)) };
        // SAFETY: non-null visual of this display.
        let v = unsafe { &*visual };
        if !(depth == 24 || depth == 32) || v.red_mask != 0xff0000 || v.green_mask != 0xff00 || v.blue_mask != 0xff {
            return Err(format!(
                "unsupported X visual (depth {depth}, masks {:#x}/{:#x}/{:#x}); need 24-bit TrueColor",
                v.red_mask, v.green_mask, v.blue_mask
            ));
        }
        let use_shm = std::env::var_os("SARD_X11_NO_SHM").is_none()
            && l.ext.as_ref().is_some_and(|e| unsafe { (e.XShmQueryExtension)(c.dpy) } != 0);
        if !use_shm {
            warn!("x11: MIT-SHM unavailable (remote display?); using XGetImage, which is slower");
        }
        let damage = l.damage.as_ref().and_then(|d| {
            let ev = c.extension(|e, r| unsafe { (d.XDamageQueryExtension)(c.dpy, e, r) })?;
            // SAFETY: valid display and root.
            let dmg = unsafe { (d.XDamageCreate)(c.dpy, c.root, XDAMAGE_REPORT_NON_EMPTY) };
            c.check("XDamageCreate").ok().map(|_| (dmg, ev))
        });
        let fixes_event = l.fixes.as_ref().and_then(|f| {
            let ev = c.extension(|e, r| unsafe { (f.XFixesQueryExtension)(c.dpy, e, r) })?;
            let (mut maj, mut min) = (6, 0);
            // SAFETY: valid display and root.
            unsafe {
                (f.XFixesQueryVersion)(c.dpy, &mut maj, &mut min);
                (f.XFixesSelectCursorInput)(c.dpy, c.root, XFIXES_DISPLAY_CURSOR_NOTIFY_MASK);
            }
            Some(ev)
        });
        if fixes_event.is_none() {
            warn!("x11: no XFixes; the cursor isn't captured");
        }
        let rr_event = l.rr.as_ref().and_then(|rr| {
            let ev = c.extension(|e, r| unsafe { (rr.XRRQueryExtension)(c.dpy, e, r) })?;
            // SAFETY: valid display and root.
            unsafe {
                (rr.XRRSelectInput)(
                    c.dpy,
                    c.root,
                    RR_SCREEN_CHANGE_NOTIFY_MASK | RR_CRTC_CHANGE_NOTIFY_MASK | RR_OUTPUT_CHANGE_NOTIFY_MASK,
                )
            };
            Some(ev)
        });
        c.check("x11 setup")?;
        let outputs = outputs_of(&c);
        let g = Grabber {
            c,
            visual,
            depth,
            shm: None,
            use_shm,
            rect: (0, 0, 0, 0),
            plain: std::ptr::null_mut(),
            interval: Duration::from_secs_f64(1.0 / fps.clamp(1, 240) as f64),
            next_due: Instant::now(),
            last_grab: Instant::now(),
            damage,
            damaged: true,
            fixes_event,
            rr_event,
            layout_changed: false,
            cursor_mode,
            cursor: CursorState { stale: true, ..Default::default() },
        };
        debug!(
            "x11: {} depth {} shm {} damage {} xfixes {} randr {}",
            g.c.name(),
            depth,
            use_shm,
            g.damage.is_some(),
            fixes_event.is_some(),
            rr_event.is_some()
        );
        Ok((g, outputs))
    }

    pub fn display_name(&self) -> String {
        self.c.name()
    }

    pub fn outputs(&self) -> Vec<Output> {
        outputs_of(&self.c)
    }

    /// The monitor layout changed since the last call (RandR event).
    pub fn take_layout_change(&mut self) -> bool {
        std::mem::take(&mut self.layout_changed)
    }

    /// Capture `rect` (root coordinates) from now on.
    pub fn set_rect(&mut self, x: i32, y: i32, w: u32, h: u32) -> Result<()> {
        let rect = (x, y, w & !1, h & !1);
        if rect.2 == 0 || rect.3 == 0 {
            return Err(format!("empty capture area {w}x{h}"));
        }
        if rect != self.rect {
            self.free_images();
            self.rect = rect;
            if self.use_shm
                && let Err(e) = self.make_shm()
            {
                warn!("x11: {e}; falling back to XGetImage");
                self.free_images();
                self.use_shm = false;
            }
        }
        self.damaged = true;
        self.cursor.sent = None;
        Ok(())
    }

    pub fn size(&self) -> (u32, u32) {
        (self.rect.2, self.rect.3)
    }

    fn make_shm(&mut self) -> Result<()> {
        let ext = self.c.l.ext.as_ref().ok_or("no libXext")?;
        let (w, h) = (self.rect.2, self.rect.3);
        let mut info = Box::new(XShmSegmentInfo { shmseg: 0, shmid: -1, shmaddr: std::ptr::null_mut(), read_only: 0 });
        // SAFETY: valid display/visual; info outlives the image (owned by Shm).
        let image = unsafe {
            (ext.XShmCreateImage)(
                self.c.dpy,
                self.visual,
                self.depth as c_uint,
                ZPIXMAP,
                std::ptr::null_mut(),
                &mut *info,
                w,
                h,
            )
        };
        if image.is_null() {
            return Err("XShmCreateImage failed".into());
        }
        // SAFETY: image just created.
        let im = unsafe { &mut *image };
        let free_image = |im: *mut XImage| unsafe {
            if let Some(d) = (*im).destroy_image {
                d(im);
            }
        };
        if im.bits_per_pixel != 32 || im.byte_order != LSB_FIRST {
            let msg = format!("unsupported image layout ({} bpp, byte order {})", im.bits_per_pixel, im.byte_order);
            free_image(image);
            return Err(msg);
        }
        let size = im.bytes_per_line as usize * h as usize;
        // SAFETY: plain SysV shared memory calls.
        unsafe {
            info.shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
            if info.shmid < 0 {
                free_image(image);
                return Err(format!("shmget({size}): {}", std::io::Error::last_os_error()));
            }
            let addr = libc::shmat(info.shmid, std::ptr::null(), 0);
            if addr as isize == -1 {
                libc::shmctl(info.shmid, libc::IPC_RMID, std::ptr::null_mut());
                free_image(image);
                return Err(format!("shmat: {}", std::io::Error::last_os_error()));
            }
            info.shmaddr = addr.cast();
            im.data = info.shmaddr;
            (ext.XShmAttach)(self.c.dpy, &mut *info);
        }
        let attached = self.c.check("XShmAttach");
        // Removed once both sides detach (also if we crash).
        // SAFETY: valid id.
        unsafe { libc::shmctl(info.shmid, libc::IPC_RMID, std::ptr::null_mut()) };
        if let Err(e) = attached {
            // SAFETY: undo shmat; data must not be freed by Xlib.
            unsafe {
                libc::shmdt(info.shmaddr.cast());
                im.data = std::ptr::null_mut();
            }
            free_image(image);
            return Err(e);
        }
        self.shm = Some(Shm { info, image });
        Ok(())
    }

    fn free_images(&mut self) {
        let l = self.c.l;
        if let Some(mut s) = self.shm.take() {
            // SAFETY: segment attached by make_shm on this display.
            unsafe {
                if let Some(ext) = &l.ext {
                    (ext.XShmDetach)(self.c.dpy, &mut *s.info);
                    (l.x.XSync)(self.c.dpy, 0);
                }
                libc::shmdt(s.info.shmaddr.cast());
                (*s.image).data = std::ptr::null_mut();
                if let Some(d) = (*s.image).destroy_image {
                    d(s.image);
                }
            }
        }
        if !self.plain.is_null() {
            // SAFETY: image returned by XGetImage.
            unsafe {
                if let Some(d) = (*self.plain).destroy_image {
                    d(self.plain);
                }
            }
            self.plain = std::ptr::null_mut();
        }
    }

    /// Handle queued X events (damage, cursor shape, layout).
    fn pump(&mut self) {
        let l = self.c.l;
        let mut ev = XEvent { pad: [0; 24] };
        let mut damage = false;
        // SAFETY: valid display; events read into a correctly sized union.
        unsafe {
            while (l.x.XPending)(self.c.dpy) > 0 {
                (l.x.XNextEvent)(self.c.dpy, &mut ev);
                let ty = ev.pad[0] as c_int;
                if self.damage.is_some_and(|(_, base)| ty == base) {
                    damage = true;
                } else if self.fixes_event.is_some_and(|base| ty == base + XFIXES_CURSOR_NOTIFY) {
                    self.cursor.stale = true;
                } else if self.rr_event.is_some_and(|base| ty == base || ty == base + RR_NOTIFY) {
                    self.layout_changed = true;
                }
            }
            if damage && let (Some(d), Some((dmg, _))) = (&l.damage, self.damage) {
                (d.XDamageSubtract)(self.c.dpy, dmg, 0, 0);
            }
        }
        if damage || self.damage.is_none() {
            self.damaged = true;
        }
    }

    fn refresh_cursor(&mut self) {
        let Some(f) = &self.c.l.fixes else { return };
        if self.fixes_event.is_none() {
            return;
        }
        if std::mem::take(&mut self.cursor.stale) {
            // SAFETY: valid display; result freed with XFree.
            unsafe {
                let ci = (f.XFixesGetCursorImage)(self.c.dpy);
                if !ci.is_null() {
                    let ci_ref = &*ci;
                    let (w, h) = (ci_ref.width as usize, ci_ref.height as usize);
                    let px = std::slice::from_raw_parts(ci_ref.pixels, w * h);
                    let rgba = argb_to_rgba(px);
                    let transparent = rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 0);
                    let cur = &mut self.cursor;
                    if rgba != cur.rgba || (w as u32, h as u32) != cur.size {
                        cur.serial = cur.serial.wrapping_add(1);
                        cur.rgba = rgba;
                        cur.size = (w as u32, h as u32);
                        cur.shape_dirty = true;
                    }
                    cur.hot = (ci_ref.xhot as u32, ci_ref.yhot as u32);
                    cur.transparent = transparent;
                    (self.c.l.x.XFree)(ci.cast());
                }
            }
        }
        let pos = self.c.pointer();
        if pos != self.cursor.pos {
            self.cursor.pos = pos;
            if self.cursor_mode == CursorMode::Embedded && self.cursor_overlaps() {
                self.damaged = true;
            }
        }
        if self.cursor_mode == CursorMode::Embedded && self.cursor.shape_dirty {
            self.cursor.shape_dirty = false;
            self.damaged |= self.cursor_overlaps();
        }
    }

    /// The cursor image touches the capture rectangle (or did last frame).
    fn cursor_overlaps(&self) -> bool {
        let Some((px, py)) = self.cursor.pos else { return false };
        let (x, y, w, h) = self.rect;
        let (cw, ch) = (self.cursor.size.0.max(1) as i32, self.cursor.size.1.max(1) as i32);
        let (cx, cy) = (px - self.cursor.hot.0 as i32, py - self.cursor.hot.1 as i32);
        // Generous: also repaint when it just left (its old image is in the last frame).
        let m = cw.max(ch) * 2;
        cx + cw + m > x && cy + ch + m > y && cx - m < x + w as i32 && cy - m < y + h as i32
    }

    /// A metadata-mode cursor update is waiting for [`Grabber::take_cursor`].
    fn cursor_pending(&self) -> bool {
        if self.cursor_mode != CursorMode::Metadata || self.fixes_event.is_none() {
            return false;
        }
        self.cursor.shape_dirty || self.cursor.pos.is_some_and(|p| Some(self.cursor_report(p)) != self.cursor.sent)
    }

    /// (Position relative to the rect, visible) for a root pointer position.
    fn cursor_report(&self, (px, py): (i32, i32)) -> ((i32, i32), bool) {
        let (x, y, w, h) = self.rect;
        let rel = (px - x, py - y);
        let inside = rel.0 >= 0 && rel.1 >= 0 && rel.0 < w as i32 && rel.1 < h as i32;
        (rel, inside && !self.cursor.transparent)
    }

    /// Wait for a changed frame (paced to the frame rate) and capture it.
    /// Returns `None` at the timeout, when the monitor layout changed, or
    /// early when the cursor moved (metadata mode).
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<Grabbed>> {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            self.refresh_cursor();
            let now = Instant::now();
            // In case damage isn't reported for something: refresh now and then.
            if now.duration_since(self.last_grab) >= Duration::from_secs(1) {
                self.damaged = true;
            }
            if self.damaged && now >= self.next_due && !self.layout_changed {
                let (x, y, w, h) = self.rect;
                let (rw, rh) = self.c.root_size();
                if x < 0 || y < 0 || x as u32 + w > rw || y as u32 + h > rh {
                    // Mid mode change; the RandR event follows (or already came).
                    debug!("x11: capture area {w}x{h}+{x}+{y} is outside the {rw}x{rh} screen");
                    self.layout_changed = true;
                    return Ok(None);
                }
                self.next_due = (self.next_due + self.interval).max(now);
                self.damaged = false;
                self.last_grab = now;
                return self.grab().map(Some);
            }
            if now >= deadline || self.layout_changed || self.cursor_pending() {
                return Ok(None);
            }
            // Pointer motion has no event here: poll at the frame rate.
            let until = if self.damaged { self.next_due } else { now + self.interval };
            let wait = until.min(deadline).saturating_duration_since(now);
            let mut pfd = libc::pollfd {
                // SAFETY: valid display.
                fd: unsafe { (self.c.l.x.XConnectionNumber)(self.c.dpy) },
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut pfd, 1, wait.as_millis().clamp(1, 1000) as c_int) };
        }
    }

    fn grab(&mut self) -> Result<Grabbed> {
        let (x, y, w, h) = self.rect;
        let capture_us = clock::now_us();
        let l = self.c.l;
        let image = if let Some(s) = &self.shm {
            let ext = l.ext.as_ref().unwrap();
            // SAFETY: attached segment sized for the rect.
            let ok = unsafe { (ext.XShmGetImage)(self.c.dpy, self.c.root, s.image, x, y, ALL_PLANES) };
            if ok == 0 {
                self.c.check("XShmGetImage")?;
                return Err("XShmGetImage failed".into());
            }
            s.image
        } else {
            if !self.plain.is_null() {
                // SAFETY: previous XGetImage result.
                unsafe {
                    if let Some(d) = (*self.plain).destroy_image {
                        d(self.plain);
                    }
                }
                self.plain = std::ptr::null_mut();
            }
            // SAFETY: valid display/root; rect checked above.
            let im = unsafe { (l.x.XGetImage)(self.c.dpy, self.c.root, x, y, w, h, ALL_PLANES, ZPIXMAP) };
            if im.is_null() {
                self.c.check("XGetImage")?;
                return Err("XGetImage failed".into());
            }
            // SAFETY: non-null image.
            let i = unsafe { &*im };
            if i.bits_per_pixel != 32 || i.byte_order != LSB_FIRST {
                // SAFETY: as above.
                unsafe {
                    if let Some(d) = i.destroy_image {
                        d(im);
                    }
                }
                return Err(format!("unsupported image layout ({} bpp)", i.bits_per_pixel));
            }
            self.plain = im;
            im
        };
        // SAFETY: valid image with w x h pixels of bytes_per_line stride.
        let (data, stride) = unsafe { ((*image).data.cast::<u8>(), (*image).bytes_per_line as usize) };
        if self.cursor_mode == CursorMode::Embedded
            && let Some((px, py)) = self.cursor.pos
            && !self.cursor.transparent
        {
            let c = &self.cursor;
            // SAFETY: the image is ours until the next grab.
            let frame = unsafe { std::slice::from_raw_parts_mut(data, stride * h as usize) };
            blend_cursor(frame, stride, (w, h), &c.rgba, c.size, (px - x - c.hot.0 as i32, py - y - c.hot.1 as i32));
        }
        Ok(Grabbed { ptr: data, stride, len: stride * h as usize, width: w, height: h, capture_us })
    }

    /// Cursor position/shape for metadata mode, if it changed.
    pub fn take_cursor(&mut self) -> Option<CursorUpdate> {
        if self.cursor_mode != CursorMode::Metadata || self.fixes_event.is_none() {
            return None;
        }
        let (_, _, w, h) = self.rect;
        let (rel, visible) = self.cursor_report(self.cursor.pos?);
        let shape_dirty = std::mem::take(&mut self.cursor.shape_dirty);
        if !shape_dirty && self.cursor.sent == Some((rel, visible)) {
            return None;
        }
        self.cursor.sent = Some((rel, visible));
        let c = &self.cursor;
        Some(CursorUpdate {
            x: rel.0 as f32 / w.max(1) as f32,
            y: rel.1 as f32 / h.max(1) as f32,
            visible,
            shape: (shape_dirty && !c.rgba.is_empty()).then(|| CursorShape {
                serial: c.serial,
                hot_x: c.hot.0 as u16,
                hot_y: c.hot.1 as u16,
                width: c.size.0 as u16,
                height: c.size.1 as u16,
                rgba: c.rgba.clone(),
            }),
        })
    }

    /// Re-send the cursor shape with the next update (new display, keyframe).
    pub fn resend_cursor(&mut self) {
        self.cursor.shape_dirty = !self.cursor.rgba.is_empty();
        self.cursor.sent = None;
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.free_images();
        if let (Some(d), Some((dmg, _))) = (&self.c.l.damage, self.damage) {
            // SAFETY: damage object created on this display.
            unsafe { (d.XDamageDestroy)(self.c.dpy, dmg) };
        }
    }
}

/// XFixes cursor pixels (premultiplied ARGB in the low 32 bits of each long)
/// to straight-alpha RGBA.
fn argb_to_rgba(px: &[c_ulong]) -> Vec<u8> {
    let mut out = Vec::with_capacity(px.len() * 4);
    for &p in px {
        let p = p as u32;
        let a = p >> 24;
        let un = |c: u32| (c * 255 + a / 2).checked_div(a).map_or(0, |v| v.min(255) as u8);
        out.extend_from_slice(&[un((p >> 16) & 0xff), un((p >> 8) & 0xff), un(p & 0xff), a as u8]);
    }
    out
}

/// Alpha-blend a straight RGBA cursor onto a BGRX frame at `at` (may be
/// partly or fully outside).
fn blend_cursor(frame: &mut [u8], stride: usize, size: (u32, u32), rgba: &[u8], csize: (u32, u32), at: (i32, i32)) {
    let (fw, fh) = (size.0 as i32, size.1 as i32);
    let (cw, ch) = (csize.0 as i32, csize.1 as i32);
    if rgba.len() < (cw * ch * 4) as usize {
        return;
    }
    for cy in 0..ch {
        let y = at.1 + cy;
        if y < 0 || y >= fh {
            continue;
        }
        for cx in 0..cw {
            let x = at.0 + cx;
            if x < 0 || x >= fw {
                continue;
            }
            let s = &rgba[((cy * cw + cx) * 4) as usize..][..4];
            let a = s[3] as u32;
            if a == 0 {
                continue;
            }
            let d = &mut frame[y as usize * stride + x as usize * 4..][..4];
            // BGRX in memory.
            for (di, si) in [(0, 2), (1, 1), (2, 0)] {
                d[di] = ((s[si] as u32 * a + d[di] as u32 * (255 - a) + 127) / 255) as u8;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

/// Pointer and keyboard injection with XTest, mapped onto the captured output.
pub struct Input {
    c: Conn,
    /// Output being shown (root coordinates); updated on display switches.
    stream: Arc<Mutex<StreamInfo>>,
    scroll_acc: (f32, f32),
}

/// Logical pixels of continuous (touchpad) scrolling per wheel click.
const SCROLL_PX_PER_CLICK: f32 = 40.0;

impl Input {
    fn supported(c: &Conn) -> bool {
        let Some(t) = &c.l.tst else { return false };
        let (mut a, mut b, mut maj, mut min) = (0, 0, 0, 0);
        // SAFETY: valid display.
        unsafe { (t.XTestQueryExtension)(c.dpy, &mut a, &mut b, &mut maj, &mut min) != 0 }
    }

    pub fn open(stream: Arc<Mutex<StreamInfo>>) -> Result<Input> {
        let c = Conn::open()?;
        if !Self::supported(&c) {
            return Err(format!("the X server {} has no XTest extension", c.name()));
        }
        Ok(Input { c, stream, scroll_acc: (0.0, 0.0) })
    }

    fn tst(&self) -> &Xtst {
        self.c.l.tst.as_ref().unwrap()
    }

    fn flush(&self) -> Result<()> {
        // SAFETY: valid display.
        unsafe { (self.c.l.x.XFlush)(self.c.dpy) };
        Ok(())
    }

    pub fn move_abs(&mut self, x: f32, y: f32) -> Result<()> {
        let s = self.stream.lock().unwrap().clone();
        let (px, py) = abs_to_root(&s, x, y);
        // SAFETY: valid display.
        unsafe { (self.tst().XTestFakeMotionEvent)(self.c.dpy, self.c.screen, px, py, 0) };
        self.flush()
    }

    pub fn move_rel(&mut self, dx: f32, dy: f32) -> Result<()> {
        // SAFETY: valid display.
        unsafe { (self.tst().XTestFakeRelativeMotionEvent)(self.c.dpy, dx.round() as c_int, dy.round() as c_int, 0) };
        self.flush()
    }

    pub fn button(&mut self, evdev: u16, down: bool) -> Result<()> {
        let Some(b) = evdev_to_x_button(evdev) else { return Ok(()) };
        // SAFETY: valid display.
        unsafe { (self.tst().XTestFakeButtonEvent)(self.c.dpy, b, down as Bool, 0) };
        self.flush()
    }

    pub fn key(&mut self, evdev: u16, down: bool) -> Result<()> {
        let code = evdev as c_uint + 8;
        if code > 255 {
            return Ok(());
        }
        // SAFETY: valid display.
        unsafe { (self.tst().XTestFakeKeyEvent)(self.c.dpy, code, down as Bool, 0) };
        self.flush()
    }

    /// Wire convention: `dy > 0` scrolls up, `dx > 0` left. X11 has only
    /// wheel clicks (buttons 4-7), so continuous scrolling is accumulated.
    pub fn scroll(&mut self, dx: f32, dy: f32, discrete: bool) -> Result<()> {
        let per = if discrete { 1.0 } else { SCROLL_PX_PER_CLICK };
        self.scroll_acc.0 += dx / per;
        self.scroll_acc.1 += dy / per;
        let (sx, sy) = (self.scroll_acc.0.trunc(), self.scroll_acc.1.trunc());
        self.scroll_acc.0 -= sx;
        self.scroll_acc.1 -= sy;
        let clicks = |n: f32, pos: c_uint, neg: c_uint| (if n > 0.0 { pos } else { neg }, n.abs().min(50.0) as u32);
        for (button, n) in [clicks(sy, 4, 5), clicks(sx, 6, 7)] {
            for _ in 0..n {
                // SAFETY: valid display.
                unsafe {
                    (self.tst().XTestFakeButtonEvent)(self.c.dpy, button, 1, 0);
                    (self.tst().XTestFakeButtonEvent)(self.c.dpy, button, 0, 0);
                }
            }
        }
        self.flush()
    }
}

/// Normalized position on the stream to root-window pixels.
fn abs_to_root(s: &StreamInfo, x: f32, y: f32) -> (i32, i32) {
    let (w, h) = (s.size.0.max(1), s.size.1.max(1));
    let px = ((x.clamp(0.0, 1.0) * w as f32) as i32).min(w - 1);
    let py = ((y.clamp(0.0, 1.0) * h as f32) as i32).min(h - 1);
    (s.position.0 + px, s.position.1 + py)
}

fn evdev_to_x_button(code: u16) -> Option<c_uint> {
    use sard_core::input::btn;
    Some(match code {
        btn::LEFT => 1,
        btn::MIDDLE => 2,
        btn::RIGHT => 3,
        btn::SIDE => 8,
        btn::EXTRA => 9,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(name: &str, x: i32, y: i32, w: u32, h: u32, primary: bool) -> Output {
        Output { name: name.into(), x, y, width: w, height: h, primary }
    }

    #[test]
    fn struct_layouts_match_xlib() {
        // LP64 offsets printed by a C program built against the Xlib headers.
        use std::mem::{offset_of, size_of};
        assert_eq!(offset_of!(XImage, data), 16);
        assert_eq!(offset_of!(XImage, bytes_per_line), 44);
        assert_eq!(offset_of!(XImage, red_mask), 56);
        assert_eq!(offset_of!(XImage, destroy_image), 96);
        assert_eq!(size_of::<XImage>(), 136);
        assert_eq!(offset_of!(XFixesCursorImage, cursor_serial), 16);
        assert_eq!(offset_of!(XFixesCursorImage, pixels), 24);
        assert_eq!(offset_of!(XFixesCursorImage, name), 40);
        assert_eq!(offset_of!(XRROutputInfo, name), 16);
        assert_eq!(offset_of!(XRROutputInfo, connection), 48);
        assert_eq!(offset_of!(XRROutputInfo, ncrtc), 52);
        assert_eq!(offset_of!(XRROutputInfo, modes), 88);
        assert_eq!(offset_of!(XRRCrtcInfo, mode), 24);
        assert_eq!(offset_of!(XRRCrtcInfo, rotation), 32);
        assert_eq!(offset_of!(XRRCrtcInfo, noutput), 36);
        assert_eq!(offset_of!(XRRCrtcInfo, possible), 56);
        assert_eq!(offset_of!(XRRScreenResources, outputs), 40);
        assert_eq!(offset_of!(XRRScreenResources, modes), 56);
        assert_eq!(offset_of!(Visual, red_mask), 24);
        assert_eq!(offset_of!(Visual, map_entries), 52);
        assert_eq!(offset_of!(XShmSegmentInfo, shmid), 8);
        assert_eq!(offset_of!(XShmSegmentInfo, read_only), 24);
        assert_eq!(offset_of!(XErrorEvent, error_code), 32);
        assert_eq!(offset_of!(XErrorEvent, minor_code), 34);
        assert_eq!(size_of::<XEvent>(), 192);
    }

    #[test]
    fn mirrored_outputs() {
        let outs = [
            out("HDMI-0", 0, 0, 1920, 1080, true),
            out("eDP-1-2", 0, 0, 1920, 1080, false),
            out("DP-1", 1920, 0, 2560, 1440, false),
        ];
        assert_eq!(mirror_groups(&outs), vec![vec!["HDMI-0".to_string(), "eDP-1-2".to_string()]]);
        assert_eq!(initial_output(&outs, 0), 0);
        assert_eq!(initial_output(&outs, 2), 1);
        assert_eq!(initial_output(&outs, 3), 2);
        assert_eq!(initial_output(&outs, 9), 2);
        let not_first = [out("DP-1", 0, 0, 800, 600, false), out("DP-2", 800, 0, 800, 600, true)];
        assert_eq!(initial_output(&not_first, 0), 1);
    }

    #[test]
    fn pointer_mapping() {
        let s = out("DP-1", 1920, 0, 2560, 1440, false).stream(3);
        assert_eq!(abs_to_root(&s, 0.0, 0.0), (1920, 0));
        assert_eq!(abs_to_root(&s, 0.5, 0.5), (1920 + 1280, 720));
        assert_eq!(abs_to_root(&s, 1.0, 1.0), (1920 + 2559, 1439));
        assert_eq!(abs_to_root(&s, -3.0, 7.0), (1920, 1439));
    }

    #[test]
    fn cursor_pixels() {
        // Premultiplied half-transparent red, opaque blue, transparent.
        let px: [c_ulong; 3] = [0x8080_0000, 0xff00_00ff, 0];
        assert_eq!(argb_to_rgba(&px), vec![255, 0, 0, 128, 0, 0, 255, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn cursor_blend_clips() {
        let mut frame = vec![0u8; 4 * 4 * 4];
        let cursor = [255u8, 255, 255, 255].repeat(4); // 2x2 white
        blend_cursor(&mut frame, 16, (4, 4), &cursor, (2, 2), (3, -1));
        // Only (3,0) is inside.
        assert_eq!(&frame[12..16], &[255, 255, 255, 0]);
        assert_eq!(frame.iter().filter(|&&b| b == 255).count(), 3);
    }

    #[test]
    fn buttons() {
        use sard_core::input::btn;
        assert_eq!(evdev_to_x_button(btn::LEFT), Some(1));
        assert_eq!(evdev_to_x_button(btn::RIGHT), Some(3));
        assert_eq!(evdev_to_x_button(btn::MIDDLE), Some(2));
        assert_eq!(evdev_to_x_button(0x200), None);
    }
}
