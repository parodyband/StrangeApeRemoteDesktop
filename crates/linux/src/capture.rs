//! Screen capture via xdg-desktop-portal + PipeWire (or, on X11 sessions
//! without a usable portal, MIT-SHM: see `x11.rs`), GPU colour conversion
//! and NVENC encode.
//!
//! ```text
//! PipeWire buffer (SHM / DMA-BUF) ─┐
//! X11 MIT-SHM image (CPU copy) ────┴▶ GL texture ─▶ CSC shader (BT.709, scale)
//!   ─▶ R8 NV12 texture ─▶ CUDA (GL interop, GPU copy) ─▶ NVENC input ─▶ bitstream
//! ```

use crate::gl::egl::{EGLImage, EglContext, Target, fourcc};
use crate::gl::{self, FULLSCREEN_VS, Gl};
use crate::nv::cuda::{CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY, CUgraphicsResource, Cuda, Mem};
use crate::nv::nvenc::{EncoderParams, NvEncoder};
use crate::portal::{self, PortalInput, Refusal, Session, StartError, StreamInfo};
use crate::pw::{self, Capture, FrameData, VideoFormat};
use crate::resolution::{self, Desktop};
use crate::unattended::{self, KeepAwake};
use crate::x11;
use sard_core::clock;
use sard_core::config;
use sard_core::input::wire_button_to_evdev;
use sard_core::media::{
    self, CaptureBackend, CursorMode, CursorShape, CursorUpdate, EncodedFrame, InputEvent, InputSink, SourceOptions,
    VideoSource,
};
use sard_core::proto::Codec;
use sard_core::{debug, info, warn};
use std::sync::Arc;
use std::time::Duration;

/// RGB → NV12 (BT.709 limited range) into an R8 target of size W x H*3/2.
const CSC_FS: &str = r#"#version 330 core
out float o;
uniform sampler2D src;
uniform vec2 out_size;
const vec3 KY = vec3(0.2126, 0.7152, 0.0722);
void main() {
    vec2 p = floor(gl_FragCoord.xy);
    if (p.y < out_size.y) {
        vec3 c = texture(src, (p + 0.5) / out_size).rgb;
        o = (16.0 + 219.0 * dot(c, KY)) / 255.0;
    } else {
        float row = p.y - out_size.y;
        float pair = floor(p.x * 0.5);
        vec3 c = texture(src, vec2(pair * 2.0 + 1.0, row * 2.0 + 1.0) / out_size).rgb;
        float y = dot(c, KY);
        float v = mod(p.x, 2.0) < 1.0 ? (c.b - y) / 1.8556 : (c.r - y) / 1.5748;
        o = (128.0 + 224.0 * v) / 255.0;
    }
}
"#;

const TOKEN_FILE: &str = "portal_restore_token";

/// A PipeWire DMA-BUF imported as a GL texture (cached per buffer).
struct DmaTex {
    key: (i32, u32, u32, u32, u32),
    image: EGLImage,
    tex: u32,
}

#[derive(Default)]
struct Timing {
    n: u32,
    wait_us: u64,
    import_us: u64,
    convert_us: u64,
    encode_us: u64,
}

struct Csc {
    dma: Vec<DmaTex>,
    gl: Gl,
    program: u32,
    vao: u32,
    u_size: i32,
    src: u32,
    src_size: (u32, u32),
    dst: u32,
    fbo: u32,
    dst_res: CUgraphicsResource,
}

/// Where frames come from.
enum Grab {
    /// xdg-desktop-portal ScreenCast over PipeWire.
    // Field order = drop order: stream before session.
    Portal { capture: Capture, session: Session, modifiers: Vec<u64> },
    /// Direct X11 (MIT-SHM of the root window).
    X11(x11::Grabber),
}

pub struct ScreenSource {
    grab: Grab,
    /// The monitors that can be shown (portal streams or X11 outputs).
    streams: Vec<StreamInfo>,
    /// Stream (monitor) being captured; shared with the input injector.
    active: Arc<std::sync::Mutex<StreamInfo>>,
    current: usize,
    names: Vec<String>,
    opts: SourceOptions,
    bitrate_kbps: u32,
    egl: EglContext,
    cuda: Arc<Cuda>,
    csc: Option<Csc>,
    enc: NvEncoder,
    codec: Codec,
    stream_size: (u32, u32),
    out_size: (u32, u32),
    last_input: Option<usize>,
    force_key: bool,
    gl_current: bool,
    frames: u64,
    timing: Timing,
    /// Monitor whose mode `fit_display` changed, to restore later.
    fitted: Option<Fitted>,
    /// No screen blanking or locking while someone is connected.
    _awake: Option<KeepAwake>,
}

/// A monitor switched to a smaller mode for a phone, and what to put back.
struct Fitted {
    desktop: Desktop,
    /// Index into `streams`.
    stream: usize,
    /// Connector ("DP-1").
    output: String,
    original: resolution::Mode,
}

// SAFETY: the source is created on the host thread and then used (and the GL
// context made current) only by the video thread.
unsafe impl Send for ScreenSource {}

fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    (((w as f64 * s) as u32) & !1, ((h as f64 * s) as u32) & !1)
}

/// The capture backend asked for: `--capture`, else `SARD_CAPTURE`, else auto.
fn requested_backend(opts: &SourceOptions) -> CaptureBackend {
    match opts.capture {
        CaptureBackend::Auto => CaptureBackend::from_env().unwrap_or(CaptureBackend::Auto),
        b => b,
    }
}

pub fn open(opts: &SourceOptions) -> media::Result<(Box<dyn VideoSource>, Box<dyn InputSink>)> {
    match requested_backend(opts) {
        CaptureBackend::X11 => {
            info!("capture backend: direct X11 (requested)");
            open_x11(opts)
        }
        CaptureBackend::Portal => {
            info!("capture backend: xdg-desktop-portal (requested)");
            let session = start_portal(opts).map_err(|e| media::err(unanswered_hint(e)))?;
            open_portal(opts, session)
        }
        CaptureBackend::Auto if !x11::is_x11_session() => {
            let session = start_portal(opts).map_err(|e| media::err(unanswered_hint(e)))?;
            info!("capture backend: xdg-desktop-portal");
            open_portal(opts, session)
        }
        CaptureBackend::Auto => {
            // X11: the portal stays first choice (it may be what the user
            // approved), but X11 can be captured directly when it can't serve.
            let session = match start_portal(opts) {
                Ok(s) => s,
                Err(e) if e.kind == Refusal::Unavailable => {
                    warn!("screen-share portal unavailable ({e}); capturing the X11 display directly");
                    info!("capture backend: direct X11 (portal fallback)");
                    return open_x11(opts);
                }
                Err(e) => return Err(media::err(unanswered_hint(e))),
            };
            info!("capture backend: xdg-desktop-portal");
            open_portal(opts, session).or_else(|e| {
                warn!("portal capture failed ({e}); capturing the X11 display directly");
                info!("capture backend: direct X11 (portal fallback)");
                open_x11(opts)
            })
        }
    }
}

/// Which capture backend a host would use here and why, for `sard info`.
pub fn backend_summary() -> Vec<String> {
    let requested = CaptureBackend::from_env();
    let x11_session = x11::is_x11_session();
    let mut lines = Vec::new();
    let portal = portal::probe();
    let portal_ok = matches!(&portal, Ok((_, _, Ok(()))));
    let portal_line = match &portal {
        Ok((0, _, _)) => "not available".to_string(),
        Ok((sc, rd, usable)) => {
            let rd = if *rd > 0 { format!("RemoteDesktop v{rd}") } else { "no RemoteDesktop".into() };
            match usable {
                Ok(()) => format!("ScreenCast v{sc}, {rd}"),
                Err(e) => format!("ScreenCast v{sc}, {rd}; refuses sessions: {e}"),
            }
        }
        Err(e) => format!("not reachable ({e})"),
    };
    let x11_line = (x11_session || requested == Some(CaptureBackend::X11)).then(|| match x11::probe() {
        Ok(s) => s,
        Err(e) => format!("unusable: {e}"),
    });
    let chosen = match requested {
        Some(CaptureBackend::X11) => "direct X11 (SARD_CAPTURE=x11)",
        Some(CaptureBackend::Portal) => "xdg-desktop-portal (SARD_CAPTURE=portal)",
        _ if !x11_session => "xdg-desktop-portal",
        _ if portal_ok => "xdg-desktop-portal; direct X11 if it refuses (--capture x11 skips the share dialog)",
        _ => "direct X11 (the portal can't share this X11 session)",
    };
    lines.push(format!("capture: {chosen}"));
    lines.push(format!("portal:  {portal_line}"));
    if let Some(x) = x11_line {
        lines.push(format!("x11:     {x}"));
    }
    lines
}

/// Add what to do when nobody can answer the portal's dialog.
fn unanswered_hint(e: StartError) -> String {
    if e.kind != Refusal::Unanswered || e.msg.contains("screen is locked") {
        return e.msg;
    }
    if x11::is_x11_session() {
        format!(
            "{}. On an unattended X11 host, run `sard host --capture x11` (or set SARD_CAPTURE=x11) to capture without the portal; or approve the dialog once and Sard remembers it",
            e.msg
        )
    } else {
        format!("{}. Approve the dialog once on the host; Sard remembers the approval", e.msg)
    }
}

/// Start a portal session, reusing the saved approval if there is one.
fn start_portal(opts: &SourceOptions) -> std::result::Result<Session, StartError> {
    let dir = config::config_dir();
    let token =
        std::fs::read_to_string(dir.join(TOKEN_FILE)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let cursor = match opts.cursor {
        CursorMode::Metadata => portal::cursor_mode::METADATA,
        CursorMode::Embedded => portal::cursor_mode::EMBEDDED,
    };
    // Nobody can answer a share dialog on a locked screen (it opens behind
    // the lock screen), so don't wait minutes for one. KDE's pre-authorization
    // needs no dialog at all.
    let preauthorized = unattended::can_preauthorize() && unattended::preauthorized();
    let locked = !preauthorized && unattended::screen_locked();
    let answer_within = if locked { Duration::from_secs(10) } else { Duration::from_secs(600) };
    if locked && token.is_none() {
        return Err(locked_error());
    }
    let session = match Session::start(cursor, token.as_deref(), true, answer_within) {
        Ok(s) => s,
        Err(e) if e.kind == Refusal::Unanswered && locked => return Err(locked_error()),
        // An unanswered dialog means the token was already refused and the
        // dialog shown; asking again would only show it again.
        Err(e) if token.is_some() && e.kind == Refusal::Unavailable => {
            warn!("portal session with saved token failed ({e}); asking again");
            let _ = std::fs::remove_file(dir.join(TOKEN_FILE));
            Session::start(cursor, None, true, answer_within)?
        }
        Err(e) => return Err(e),
    };
    if let Some(t) = &session.restore_token {
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = std::fs::write(dir.join(TOKEN_FILE), t) {
            warn!("could not save portal restore token: {e}");
        }
    }
    Ok(session)
}

fn locked_error() -> StartError {
    let fix = if unattended::can_preauthorize() {
        "turn on \u{201c}Allow Connections While Locked\u{201d} in Sard's menu there, or unlock it"
    } else {
        "unlock it and approve the share dialog once; Sard remembers the approval"
    };
    StartError {
        msg: format!("the host's screen is locked, so nobody can approve its screen-share dialog: {fix}"),
        kind: Refusal::Unanswered,
    }
}

fn open_portal(opts: &SourceOptions, session: Session) -> media::Result<(Box<dyn VideoSource>, Box<dyn InputSink>)> {
    let streams = session.streams.clone();
    // Initial monitor: the client's choice (1-based index), else the first.
    let current = (opts.display as usize).saturating_sub(1).min(streams.len() - 1);
    let active = Arc::new(std::sync::Mutex::new(streams[current].clone()));
    let input: Box<dyn InputSink> = if session.remote_input {
        let input = session.input(Arc::clone(&active));
        // A display the host turned off sends no frames until something
        // wakes it; any input does (on KDE it's swallowed while waking).
        let _ = input.move_rel(1.0, 0.0).and_then(|_| input.move_rel(-1.0, 0.0));
        Box::new(PortalSink { input })
    } else if x11::is_x11_session() {
        // Portals that share the screen but can't inject input (no
        // RemoteDesktop backend): on X11, XTest can. Stream positions are
        // root-window coordinates there.
        match x11::Input::open(Arc::clone(&active)) {
            Ok(i) => {
                info!("portal gave no remote input; using XTest");
                Box::new(X11Sink { input: i })
            }
            Err(e) => {
                warn!("no remote input from the portal or X11 ({e}); the client will be view-only");
                Box::new(NullSink)
            }
        }
    } else {
        warn!("portal did not grant remote input; the client will be view-only");
        Box::new(NullSink)
    };
    let names = monitor_names(&streams);
    if streams.len() > 1 {
        info!("portal granted {} displays: {}", streams.len(), names.join(", "));
    }
    let egl = EglContext::new(Target::Headless, 0, 0)?;
    let modifiers = if std::env::var_os("SARD_NO_DMABUF").is_some() {
        Vec::new()
    } else {
        let a = egl.dmabuf_modifiers(fourcc::XRGB8888);
        let b = egl.dmabuf_modifiers(fourcc::ARGB8888);
        a.into_iter().filter(|m| b.contains(m)).collect::<Vec<_>>()
    };
    debug!("offering {} DMA-BUF modifiers", modifiers.len());
    let (capture, format) = connect_stream(&session, streams[current].node_id, opts.fps, &modifiers)?;
    info!(
        "pipewire {}: {}x{} format {} ({})",
        pw::library_version().unwrap_or_default(),
        format.width,
        format.height,
        format.format,
        if format.modifier.is_some() { "dma-buf" } else { "shared memory" }
    );
    let grab = Grab::Portal { capture, session, modifiers };
    let src = ScreenSource::new(opts, grab, streams, names, current, active, egl, (format.width, format.height))?;
    Ok((Box::new(src), input))
}

fn open_x11(opts: &SourceOptions) -> media::Result<(Box<dyn VideoSource>, Box<dyn InputSink>)> {
    let (mut g, outputs) = x11::Grabber::new(opts.cursor, opts.fps).map_err(media::err)?;
    let current = x11::initial_output(&outputs, opts.display);
    let streams: Vec<StreamInfo> = outputs.iter().enumerate().map(|(i, o)| o.stream(i as u32 + 1)).collect();
    let names: Vec<String> = outputs.iter().map(|o| o.name.clone()).collect();
    let s = &streams[current];
    g.set_rect(s.position.0, s.position.1, s.size.0 as u32, s.size.1 as u32).map_err(media::err)?;
    let list: Vec<String> =
        outputs.iter().map(|o| format!("{} {}x{}+{}+{}", o.name, o.width, o.height, o.x, o.y)).collect();
    info!("x11 {}: {} display(s): {}; capturing {}", g.display_name(), outputs.len(), list.join(", "), names[current]);
    for group in x11::mirror_groups(&outputs) {
        info!("x11: {} mirror the same area", group.join(" and "));
    }
    let active = Arc::new(std::sync::Mutex::new(streams[current].clone()));
    let input: Box<dyn InputSink> = match x11::Input::open(Arc::clone(&active)) {
        Ok(i) => Box::new(X11Sink { input: i }),
        Err(e) => {
            warn!("{e}; the client will be view-only");
            Box::new(NullSink)
        }
    };
    let egl = EglContext::new(Target::Headless, 0, 0)?;
    let size = g.size();
    let src = ScreenSource::new(opts, Grab::X11(g), streams, names, current, active, egl, size)?;
    Ok((Box::new(src), input))
}

fn make_encoder(cuda: &Arc<Cuda>, opts: &SourceOptions, size: (u32, u32), kbps: u32) -> media::Result<NvEncoder> {
    Ok(NvEncoder::new(
        Arc::clone(cuda),
        EncoderParams {
            codec: opts.codec,
            width: size.0,
            height: size.1,
            fps: opts.fps,
            bitrate_kbps: kbps.max(1000),
            yuv444: false,
            preset: opts.preset,
            vbv_frames: 1.0,
        },
    )?)
}

/// Connect a PipeWire stream to portal stream `node_id`.
fn connect_stream(
    session: &Session,
    node_id: u32,
    fps: u32,
    modifiers: &[u64],
) -> media::Result<(Capture, crate::pw::VideoFormat)> {
    let fd = session.open_pipewire_remote()?;
    let capture = Capture::connect(fd, node_id, fps, modifiers.to_vec())?;
    let format = capture.wait_format(Duration::from_secs(10))?;
    Ok((capture, format))
}

/// Best-effort monitor names (e.g. "DP-1") by matching the portal's logical
/// geometry against KScreen's outputs; falls back to "Screen N".
fn monitor_names(streams: &[portal::StreamInfo]) -> Vec<String> {
    let out = std::process::Command::new("kscreen-doctor")
        .arg("-o")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    // Strip ANSI colour codes.
    let mut clean = String::with_capacity(out.len());
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c2 in chars.by_ref() {
                if c2.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            clean.push(c);
        }
    }
    let mut outputs: Vec<(String, i32, i32)> = Vec::new();
    let mut name = String::new();
    for line in clean.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Output:") {
            name = rest.split_whitespace().nth(1).unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("Geometry:") {
            let pos = rest.split_whitespace().next().unwrap_or("");
            if let Some((x, y)) = pos.split_once(',')
                && let (Ok(x), Ok(y)) = (x.parse(), y.parse())
            {
                outputs.push((name.clone(), x, y));
            }
        }
    }
    streams
        .iter()
        .enumerate()
        .map(|(i, s)| {
            outputs
                .iter()
                .find(|(_, x, y)| (*x, *y) == s.position)
                .map(|(n, _, _)| n.clone())
                .filter(|n| !n.is_empty() && streams.len() > 1)
                .unwrap_or_else(|| if streams.len() > 1 { format!("Screen {}", i + 1) } else { "Desktop".into() })
        })
        .collect()
}

impl ScreenSource {
    #[allow(clippy::too_many_arguments)]
    fn new(
        opts: &SourceOptions,
        grab: Grab,
        streams: Vec<StreamInfo>,
        names: Vec<String>,
        current: usize,
        active: Arc<std::sync::Mutex<StreamInfo>>,
        egl: EglContext,
        stream_size: (u32, u32),
    ) -> media::Result<Self> {
        let out_size = fit(stream_size.0, stream_size.1, opts.max_width, opts.max_height);
        let cuda = Cuda::new()?;
        let enc = make_encoder(&cuda, opts, out_size, opts.bitrate_kbps)?;
        Ok(ScreenSource {
            grab,
            streams,
            active,
            current,
            names,
            opts: opts.clone(),
            bitrate_kbps: opts.bitrate_kbps.max(1000),
            egl,
            cuda,
            csc: None,
            enc,
            codec: opts.codec,
            stream_size,
            out_size,
            last_input: None,
            force_key: true,
            gl_current: false,
            frames: 0,
            timing: Timing::default(),
            fitted: None,
            _awake: KeepAwake::start(),
        })
    }

    fn is_x11(&self) -> bool {
        matches!(self.grab, Grab::X11(_))
    }

    /// The resolution-changing mechanism for the monitors we capture.
    fn desktop(&self) -> media::Result<Desktop> {
        // Outputs came from RandR, so xrandr is the matching tool (GNOME
        // Flashback's DisplayConfig is the thing that can't handle clones).
        if self.is_x11() { Ok(Desktop::X11) } else { Ok(resolution::desktop()?) }
    }

    /// (Re)connect the stream of monitor `idx` (also after its mode changed)
    /// and resize the encoder to match. If the stream can't be connected, the
    /// old one keeps running.
    fn connect(&mut self, idx: usize) -> media::Result<(u32, u32)> {
        let (size, idx) = match &mut self.grab {
            Grab::Portal { capture, session, modifiers } => {
                let (c, format) = connect_stream(session, self.streams[idx].node_id, self.opts.fps, modifiers)?;
                *capture = c;
                ((format.width, format.height), idx)
            }
            Grab::X11(g) => {
                // Re-read the layout: a mode change can move or resize outputs.
                let want = self.streams[idx].output.clone();
                let outputs = g.outputs();
                let streams: Vec<StreamInfo> =
                    outputs.iter().enumerate().map(|(i, o)| o.stream(i as u32 + 1)).collect();
                let idx = streams.iter().position(|s| s.output == want).unwrap_or(idx.min(streams.len() - 1));
                let s = &streams[idx];
                g.set_rect(s.position.0, s.position.1, s.size.0 as u32, s.size.1 as u32).map_err(media::err)?;
                self.names = outputs.iter().map(|o| o.name.clone()).collect();
                self.streams = streams;
                (g.size(), idx)
            }
        };
        self.drop_dma_cache();
        self.stream_size = size;
        self.resize_output(fit(size.0, size.1, self.opts.max_width, self.opts.max_height))?;
        self.current = idx;
        *self.active.lock().unwrap() = self.streams[idx].clone();
        self.force_key = true;
        Ok(size)
    }

    /// X11: outputs were added, removed, moved or changed mode. Keep showing
    /// the same output if it is still there.
    fn refresh_x11_layout(&mut self) -> media::Result<()> {
        let Grab::X11(g) = &mut self.grab else { return Ok(()) };
        let outputs = g.outputs();
        let streams: Vec<StreamInfo> = outputs.iter().enumerate().map(|(i, o)| o.stream(i as u32 + 1)).collect();
        if streams == self.streams {
            return Ok(());
        }
        let want = &self.streams[self.current].output;
        let idx = match streams.iter().position(|s| &s.output == want) {
            Some(i) => i,
            None => {
                let i = x11::initial_output(&outputs, 0);
                info!("x11: {} is gone; showing {}", self.names[self.current], outputs[i].name);
                i
            }
        };
        let list: Vec<String> =
            outputs.iter().map(|o| format!("{} {}x{}+{}+{}", o.name, o.width, o.height, o.x, o.y)).collect();
        info!("x11: display layout changed: {}", list.join(", "));
        self.streams = streams;
        self.names = outputs.iter().map(|o| o.name.clone()).collect();
        let (w, h) = self.connect(idx)?;
        info!("x11: capturing {} at {w}x{h} → {}x{}", self.names[self.current], self.out_size.0, self.out_size.1);
        Ok(())
    }

    /// New encoder (and CSC target) for a new output size.
    fn resize_output(&mut self, out: (u32, u32)) -> media::Result<()> {
        if out == self.out_size {
            return Ok(());
        }
        let enc = make_encoder(&self.cuda, &self.opts, out, self.bitrate_kbps)?;
        self.release_csc();
        self.out_size = out;
        self.enc = enc;
        self.last_input = None;
        self.force_key = true;
        Ok(())
    }

    /// The streamed monitor and its modes, as the desktop reports them.
    fn fit_monitor(&self, desk: Desktop) -> media::Result<resolution::Monitor> {
        let mons = resolution::monitors(desk)?;
        let stream = &self.streams[self.current];
        let mon = match (&self.fitted, &stream.output) {
            (Some(f), _) => mons.iter().find(|m| m.name == f.output),
            // Mirrored outputs share a position: go by name when we know it.
            (None, Some(name)) => mons.iter().find(|m| &m.name == name),
            (None, None) => resolution::find(&mons, stream.position),
        };
        mon.cloned().ok_or_else(|| media::err("couldn't tell which monitor is being shared"))
    }

    /// Mode `m` is now on the streamed monitor: the stream's logical size
    /// (input mapping) follows, and capture restarts at the new size.
    fn mode_changed(&mut self, stream: usize, m: &resolution::Mode, reconnect: bool) -> media::Result<()> {
        self.streams[stream].size = m.layout;
        if stream == self.current {
            *self.active.lock().unwrap() = self.streams[stream].clone();
            if reconnect {
                let f = self.connect(stream)?;
                info!("{}: capturing at {}x{} → {}x{}", m.mode.describe(), f.0, f.1, self.out_size.0, self.out_size.1);
            }
        }
        Ok(())
    }

    /// Put the original mode back (no-op if nothing was changed). `wait`:
    /// until the desktop reports it; `reconnect`: then restart capture at the
    /// restored size.
    fn restore_mode(&mut self, wait: bool, reconnect: bool) -> media::Result<String> {
        let Some(f) = self.fitted.take() else { return Ok(String::new()) };
        if let Err(e) = resolution::set_mode(f.desktop, &f.output, &f.original, wait || reconnect) {
            warn!(
                "could not restore {} to {}: {e}; to do it by hand: {}",
                f.output,
                f.original.mode.describe(),
                resolution::restore_hint(f.desktop, &f.output, &f.original)
            );
            self.fitted = Some(f);
            return Err(media::err(e));
        }
        info!("{} restored to {}", f.output, f.original.mode.describe());
        self.mode_changed(f.stream, &f.original, reconnect)?;
        Ok(f.original.mode.describe())
    }

    fn release_csc(&mut self) {
        self.drop_dma_cache();
        if let Some(c) = self.csc.take() {
            let _g = self.cuda.push();
            // SAFETY: resources created by us; context current on this thread.
            unsafe {
                (self.cuda.api.cuGraphicsUnregisterResource)(c.dst_res);
                (c.gl.glDeleteFramebuffers)(1, &c.fbo);
                (c.gl.glDeleteTextures)(1, &c.dst);
                if c.src != 0 {
                    (c.gl.glDeleteTextures)(1, &c.src);
                }
                (c.gl.glDeleteVertexArrays)(1, &c.vao);
                (c.gl.glDeleteProgram)(c.program);
            }
        }
    }

    fn ensure_gl(&mut self) -> media::Result<()> {
        if !self.gl_current {
            // The video thread owns the context from here on.
            self.egl.make_current()?;
            self.gl_current = true;
        }
        if self.csc.is_some() {
            return Ok(());
        }
        let gl = Gl::load(&self.egl)?;
        let program = gl.program(FULLSCREEN_VS, CSC_FS)?;
        let (w, h) = self.out_size;
        let dst = gl.texture(gl::R8, w, h * 3 / 2, gl::RED, gl::NEAREST);
        let mut fbo = 0;
        let mut vao = 0;
        // SAFETY: context current on this thread.
        unsafe {
            (gl.glGenVertexArrays)(1, &mut vao);
            (gl.glGenFramebuffers)(1, &mut fbo);
            (gl.glBindFramebuffer)(gl::FRAMEBUFFER, fbo);
            (gl.glFramebufferTexture2D)(gl::FRAMEBUFFER, gl::COLOR_ATTACHMENT0, gl::TEXTURE_2D, dst, 0);
            if (gl.glCheckFramebufferStatus)(gl::FRAMEBUFFER) != gl::FRAMEBUFFER_COMPLETE {
                return Err(media::err("CSC framebuffer incomplete"));
            }
            (gl.glUseProgram)(program);
            (gl.glUniform1i)(gl.uniform(program, "src"), 0);
        }
        let u_size = gl.uniform(program, "out_size");
        let _c = self.cuda.push();
        let mut dst_res = std::ptr::null_mut();
        // SAFETY: valid texture in the current GL context.
        let rc = unsafe {
            (self.cuda.api.cuGraphicsGLRegisterImage)(
                &mut dst_res,
                dst,
                gl::TEXTURE_2D,
                CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
            )
        };
        self.cuda.check(rc, "cuGraphicsGLRegisterImage")?;
        info!("capture pipeline: {} → {}x{} NV12 on {}", gl.string(gl::RENDERER), w, h, self.cuda.device_name);
        self.csc = Some(Csc { dma: Vec::new(), gl, program, vao, u_size, src: 0, src_size: (0, 0), dst, fbo, dst_res });
        Ok(())
    }

    /// Upload a shared-memory frame into the source texture.
    fn upload(&mut self, ptr: *const u8, stride: usize, len: usize, f: VideoFormat) -> media::Result<()> {
        let c = self.csc.as_mut().unwrap();
        let (w, h) = (f.width, f.height);
        if stride < w as usize * 4 || len < stride * (h as usize - 1) + w as usize * 4 {
            return Err(media::err(format!("short frame: stride {stride} len {len} for {w}x{h}")));
        }
        let gl = &c.gl;
        // SAFETY: context current; ptr valid for len bytes until the buffer is released.
        unsafe {
            if c.src_size != (w, h) {
                if c.src != 0 {
                    (gl.glDeleteTextures)(1, &c.src);
                }
                c.src = gl.texture(gl::RGBA8, w, h, gl::RGBA, gl::LINEAR);
                c.src_size = (w, h);
            }
            (gl.glBindTexture)(gl::TEXTURE_2D, c.src);
            (gl.glPixelStorei)(gl::UNPACK_ROW_LENGTH, (stride / 4) as i32);
            (gl.glPixelStorei)(gl::UNPACK_ALIGNMENT, 4);
            let fmt = if f.is_bgr() { gl::BGRA } else { gl::RGBA };
            (gl.glTexSubImage2D)(gl::TEXTURE_2D, 0, 0, 0, w as i32, h as i32, fmt, gl::UNSIGNED_BYTE, ptr.cast());
            (gl.glPixelStorei)(gl::UNPACK_ROW_LENGTH, 0);
        }
        Ok(())
    }

    /// Run the CSC pass and copy the NV12 result into an NVENC input buffer.
    /// Import (or reuse) a DMA-BUF as a GL texture.
    fn import(&mut self, fd: i32, offset: u32, stride: u32, f: VideoFormat) -> media::Result<u32> {
        let key = (fd, offset, stride, f.width, f.height);
        let c = self.csc.as_mut().unwrap();
        if let Some(d) = c.dma.iter().find(|d| d.key == key) {
            return Ok(d.tex);
        }
        let fcc = if f.format == crate::pw::layout::VIDEO_FORMAT_BGRA { fourcc::ARGB8888 } else { fourcc::XRGB8888 };
        let image = self.egl.import_dmabuf(f.width, f.height, fcc, fd, offset, stride, f.modifier.unwrap_or(0))?;
        let gl = &c.gl;
        let mut tex = 0;
        // SAFETY: context current; image valid.
        unsafe {
            (gl.glGenTextures)(1, &mut tex);
            (gl.glBindTexture)(gl::TEXTURE_2D, tex);
            (gl.glTexParameteri)(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR);
            (gl.glTexParameteri)(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR);
            (gl.glTexParameteri)(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE);
            (gl.glTexParameteri)(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE);
            (gl.glEGLImageTargetTexture2DOES)(gl::TEXTURE_2D, image);
            if (gl.glGetError)() != 0 {
                (gl.glDeleteTextures)(1, &tex);
                self.egl.destroy_image(image);
                return Err(media::err("glEGLImageTargetTexture2DOES failed"));
            }
        }
        if c.dma.len() >= 16 {
            self.drop_dma_cache();
        }
        let c = self.csc.as_mut().unwrap();
        c.dma.push(DmaTex { key, image, tex });
        debug!("imported dma-buf fd {fd} ({}x{}, modifier {:#x})", f.width, f.height, f.modifier.unwrap_or(0));
        Ok(tex)
    }

    fn drop_dma_cache(&mut self) {
        let Some(c) = self.csc.as_mut() else { return };
        for d in c.dma.drain(..) {
            // SAFETY: objects created by import().
            unsafe { (c.gl.glDeleteTextures)(1, &d.tex) };
            self.egl.destroy_image(d.image);
        }
    }

    fn convert(&mut self, src_tex: u32) -> media::Result<usize> {
        let (w, h) = self.out_size;
        let c = self.csc.as_mut().unwrap();
        let gl = &c.gl;
        // SAFETY: context current; objects valid.
        unsafe {
            (gl.glBindFramebuffer)(gl::FRAMEBUFFER, c.fbo);
            (gl.glViewport)(0, 0, w as i32, (h * 3 / 2) as i32);
            (gl.glUseProgram)(c.program);
            (gl.glUniform2f)(c.u_size, w as f32, h as f32);
            (gl.glActiveTexture)(gl::TEXTURE0);
            (gl.glBindTexture)(gl::TEXTURE_2D, src_tex);
            (gl.glBindVertexArray)(c.vao);
            (gl.glDrawArrays)(gl::TRIANGLE_STRIP, 0, 4);
            (gl.glFlush)();
        }
        let (idx, dptr, pitch) = self.enc.next_input();
        let cuda = &self.cuda;
        let _g = cuda.push();
        // SAFETY: registered resource; mapping synchronizes with GL.
        unsafe {
            let mut res = c.dst_res;
            cuda.check((cuda.api.cuGraphicsMapResources)(1, &mut res, std::ptr::null_mut()), "map")?;
            let mut arr = std::ptr::null_mut();
            let r = cuda
                .check((cuda.api.cuGraphicsSubResourceGetMappedArray)(&mut arr, res, 0, 0), "mapped array")
                .and_then(|_| {
                    cuda.copy_2d(
                        Mem::Array(arr),
                        0,
                        Mem::Device(dptr),
                        pitch,
                        w as usize,
                        (h * 3 / 2) as usize,
                        std::ptr::null_mut(),
                    )
                });
            (cuda.api.cuGraphicsUnmapResources)(1, &mut res, std::ptr::null_mut());
            r?;
        }
        Ok(idx)
    }

    fn account(&mut self, wait_us: u64, t0: std::time::Instant, t1: std::time::Instant, t2: std::time::Instant) {
        let t = &mut self.timing;
        t.n += 1;
        t.wait_us += wait_us;
        t.import_us += (t1 - t0).as_micros() as u64;
        t.convert_us += (t2 - t1).as_micros() as u64;
        t.encode_us += t2.elapsed().as_micros() as u64;
        if t.n == 300 {
            let n = t.n as f64 * 1000.0;
            debug!(
                "capture stages (avg ms): compositor→us {:.2} | upload/import {:.2} | convert {:.2} | encode {:.2}",
                t.wait_us as f64 / n,
                t.import_us as f64 / n,
                t.convert_us as f64 / n,
                t.encode_us as f64 / n
            );
            *t = Timing::default();
        }
    }

    fn encode(&mut self, idx: usize, capture_us: u64) -> media::Result<EncodedFrame> {
        let mut data = Vec::with_capacity(256 * 1024);
        let key = std::mem::take(&mut self.force_key);
        let keyframe = self.enc.encode(idx, self.frames, key, &mut data)?;
        self.frames += 1;
        self.last_input = Some(idx);
        Ok(EncodedFrame { data, keyframe, capture_us, width: self.out_size.0, height: self.out_size.1 })
    }
}

impl ScreenSource {
    fn portal_capture(&self) -> &Capture {
        match &self.grab {
            Grab::Portal { capture, .. } => capture,
            Grab::X11(_) => unreachable!("portal capture on the X11 backend"),
        }
    }

    fn next_frame_portal(&mut self, timeout: Duration) -> media::Result<Option<EncodedFrame>> {
        let Some(frame) = self.portal_capture().next_frame(timeout) else {
            if let Some(e) = self.portal_capture().error() {
                return Err(media::err(format!("screen capture stopped: {e}")));
            }
            // Static screen: honour keyframe requests by re-encoding the last image.
            if self.force_key
                && let Some(idx) = self.last_input
            {
                return self.encode(idx, clock::now_us()).map(Some);
            }
            return Ok(None);
        };
        let now = clock::now_us();
        // Use the compositor's timestamp when it is plausible (CLOCK_MONOTONIC ns).
        let capture_us =
            frame.pts_ns.map(|p| (p / 1000) as u64).filter(|&p| p <= now && now - p < 200_000).unwrap_or(now);
        if (frame.format.width, frame.format.height) != self.stream_size {
            let (w, h) = (frame.format.width, frame.format.height);
            debug!("stream resized to {w}x{h}");
            self.stream_size = (w, h);
            // e.g. the monitor's mode changed: encode at the new size rather than scale.
            let out = fit(w, h, self.opts.max_width, self.opts.max_height);
            if out != self.out_size {
                info!("screen is now {w}x{h}; encoding {}x{}", out.0, out.1);
                if let Err(e) = self.resize_output(out).and_then(|_| self.ensure_gl()) {
                    self.portal_capture().release(frame);
                    return Err(e);
                }
            }
        }
        let t0 = std::time::Instant::now();
        let src_tex = match frame.data {
            FrameData::Mem { ptr, stride, len } => {
                let r = self.upload(ptr, stride, len, frame.format);
                // glTexSubImage2D has copied the pixels; give the buffer back now.
                self.portal_capture().release(frame);
                r?;
                self.csc.as_ref().unwrap().src
            }
            FrameData::DmaBuf { fd, offset, stride } => match self.import(fd, offset, stride, frame.format) {
                Ok(t) => {
                    let t1 = std::time::Instant::now();
                    // The CUDA map in convert() waits for the GL read of the buffer.
                    let idx = self.convert(t);
                    self.portal_capture().release(frame);
                    let idx = idx?;
                    let t2 = std::time::Instant::now();
                    let out = self.encode(idx, capture_us)?;
                    self.account(now.saturating_sub(capture_us), t0, t1, t2);
                    return Ok(Some(out));
                }
                Err(e) => {
                    warn!("DMA-BUF import failed ({e}); falling back to shared memory");
                    self.portal_capture().release(frame);
                    self.drop_dma_cache();
                    self.portal_capture().fall_back_to_shm();
                    self.force_key = true;
                    return Ok(None);
                }
            },
        };
        let t1 = std::time::Instant::now();
        let idx = self.convert(src_tex)?;
        let t2 = std::time::Instant::now();
        let out = self.encode(idx, capture_us)?;
        self.account(now.saturating_sub(capture_us), t0, t1, t2);
        Ok(Some(out))
    }

    fn next_frame_x11(&mut self, timeout: Duration) -> media::Result<Option<EncodedFrame>> {
        let Grab::X11(g) = &mut self.grab else { unreachable!() };
        if g.take_layout_change() {
            self.refresh_x11_layout()?;
            self.ensure_gl()?;
        }
        let Grab::X11(g) = &mut self.grab else { unreachable!() };
        let Some(f) = g.next_frame(timeout).map_err(media::err)? else {
            if self.force_key
                && let Some(idx) = self.last_input
            {
                return self.encode(idx, clock::now_us()).map(Some);
            }
            return Ok(None);
        };
        let grabbed_us = clock::now_us();
        if (f.width, f.height) != self.stream_size {
            self.stream_size = (f.width, f.height);
            let out = fit(f.width, f.height, self.opts.max_width, self.opts.max_height);
            if out != self.out_size {
                info!("screen is now {}x{}; encoding {}x{}", f.width, f.height, out.0, out.1);
                self.resize_output(out)?;
                self.ensure_gl()?;
            }
        }
        let format = VideoFormat {
            format: crate::pw::layout::VIDEO_FORMAT_BGRX,
            width: f.width,
            height: f.height,
            modifier: None,
        };
        let t0 = std::time::Instant::now();
        self.upload(f.ptr, f.stride, f.len, format)?;
        let t1 = std::time::Instant::now();
        let idx = self.convert(self.csc.as_ref().unwrap().src)?;
        let t2 = std::time::Instant::now();
        let out = self.encode(idx, f.capture_us)?;
        // "compositor→us" is the X server copy here.
        self.account(grabbed_us.saturating_sub(f.capture_us), t0, t1, t2);
        Ok(Some(out))
    }
}

impl VideoSource for ScreenSource {
    fn next_frame(&mut self, timeout: Duration) -> media::Result<Option<EncodedFrame>> {
        self.ensure_gl()?;
        if self.is_x11() { self.next_frame_x11(timeout) } else { self.next_frame_portal(timeout) }
    }

    fn request_keyframe(&mut self) {
        self.force_key = true;
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
        if let Err(e) = self.enc.set_bitrate(kbps) {
            warn!("set_bitrate: {e}");
        }
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn size(&self) -> (u32, u32) {
        self.out_size
    }

    fn cursor_mode(&self) -> CursorMode {
        match &self.grab {
            Grab::Portal { session, .. } if session.cursor_mode == portal::cursor_mode::METADATA => {
                CursorMode::Metadata
            }
            Grab::Portal { .. } => CursorMode::Embedded,
            Grab::X11(g) => g.cursor_mode,
        }
    }

    fn take_cursor(&mut self) -> Option<CursorUpdate> {
        let c = match &mut self.grab {
            Grab::Portal { capture, .. } => capture.take_cursor()?,
            Grab::X11(g) => return g.take_cursor(),
        };
        let (sw, sh) = self.stream_size;
        Some(CursorUpdate {
            x: c.x as f32 / sw.max(1) as f32,
            y: c.y as f32 / sh.max(1) as f32,
            visible: c.visible,
            shape: c.shape.map(|(serial, hx, hy, w, h, rgba)| CursorShape {
                serial,
                hot_x: hx as u16,
                hot_y: hy as u16,
                width: w as u16,
                height: h as u16,
                rgba,
            }),
        })
    }

    fn displays(&self) -> Vec<sard_core::media::DisplayInfo> {
        self.streams
            .iter()
            .zip(&self.names)
            .map(|(s, name)| sard_core::media::DisplayInfo {
                id: s.node_id,
                name: name.clone(),
                width: s.size.0.max(0) as u32,
                height: s.size.1.max(0) as u32,
                x: s.position.0,
                y: s.position.1,
            })
            .collect()
    }

    fn current_display(&self) -> Option<u32> {
        Some(self.streams[self.current].node_id)
    }

    fn select_display(&mut self, id: u32) -> media::Result<()> {
        let idx = self
            .streams
            .iter()
            .position(|s| s.node_id == id)
            .ok_or_else(|| media::err(format!("no display with id {id}")))?;
        if idx == self.current {
            self.force_key = true;
            return Ok(());
        }
        // The monitor being left gets its own mode back (the caller fits the new one).
        if let Err(e) = self.restore_mode(true, false) {
            warn!("switching displays anyway: {e}");
        }
        let (w, h) = self.connect(idx)?;
        let out = self.out_size;
        info!("switched to display {} ({w}x{h} → {}x{})", self.names[self.current], out.0, out.1);
        Ok(())
    }

    fn fit_display(&mut self, size: Option<(u32, u32)>) -> media::Result<String> {
        let Some(target) = size else {
            if self.fitted.is_some() {
                return self.restore_mode(true, true);
            }
            // Nothing changed: report the current mode.
            let stream = &self.streams[self.current];
            let fallback = format!("{}×{}", stream.size.0, stream.size.1);
            let mon = self.desktop().ok().and_then(|d| self.fit_monitor(d).ok());
            return Ok(mon.map(|m| m.current_mode().mode.describe()).unwrap_or(fallback));
        };
        // A monitor left fitted by a failed restore must be put back first.
        if self.fitted.as_ref().is_some_and(|f| f.stream != self.current) {
            self.restore_mode(true, false)?;
        }
        let desk = self.desktop()?;
        let mon = self.fit_monitor(desk)?;
        // Choose relative to the mode the monitor had before Sard touched it,
        // so a new target (phone rotated) can also mean a larger mode.
        let original = match &self.fitted {
            Some(f) => mon.modes.iter().position(|m| m.id == f.original.id).unwrap_or(mon.current),
            None => mon.current,
        };
        let modes: Vec<media::DisplayMode> = mon.modes.iter().map(|m| m.mode).collect();
        let want = match media::pick_mode(&modes, &modes[original], target) {
            Some(i) => i,
            None if self.fitted.is_some() => original,
            None => return Ok(mon.current_mode().mode.describe()),
        };
        if want == mon.current {
            return Ok(mon.current_mode().mode.describe());
        }
        if want == original {
            return self.restore_mode(true, true);
        }
        let new = mon.modes[want].clone();
        if self.fitted.is_none() {
            let orig = &mon.modes[original];
            info!(
                "fitting {} to {}x{}: {} → {} for this session; if it isn't restored, run: {}",
                mon.name,
                target.0,
                target.1,
                orig.mode.describe(),
                new.mode.describe(),
                resolution::restore_hint(desk, &mon.name, orig)
            );
            // Remember before switching: even a half-applied change gets restored.
            self.fitted =
                Some(Fitted { desktop: desk, stream: self.current, output: mon.name.clone(), original: orig.clone() });
        }
        if let Err(e) = resolution::set_mode(desk, &mon.name, &new, true) {
            // Nothing to restore if the monitor is still in its original mode.
            let original_id = self.fitted.as_ref().map(|f| f.original.id.clone());
            if self.fit_monitor(desk).is_ok_and(|m| Some(&m.current_mode().id) == original_id.as_ref()) {
                self.fitted = None;
            }
            return Err(e.into());
        }
        self.mode_changed(self.current, &new, true)?;
        Ok(new.mode.describe())
    }

    fn describe(&self) -> String {
        format!(
            "{} screen {}x{} → {}x{} NVENC {} on {}",
            if self.is_x11() { "X11" } else { "portal" },
            self.stream_size.0,
            self.stream_size.1,
            self.out_size.0,
            self.out_size.1,
            self.codec.name(),
            self.cuda.device_name
        )
    }
}

impl Drop for ScreenSource {
    fn drop(&mut self) {
        // The session is over: the shared monitor gets its own mode back.
        let _ = self.restore_mode(false, false);
        self.release_csc();
    }
}

struct PortalSink {
    input: PortalInput,
}

impl InputSink for PortalSink {
    fn inject(&mut self, ev: &InputEvent) -> media::Result<()> {
        let r = match *ev {
            InputEvent::Key { code, down } => self.input.key(code, down),
            InputEvent::KeyRepeat { .. } => Ok(()), // apps repeat held keys themselves
            InputEvent::Button { button, down } => match wire_button_to_evdev(button) {
                Some(b) => self.input.button(b, down),
                None => Ok(()),
            },
            InputEvent::MoveAbs { x, y } => self.input.move_abs(x, y),
            InputEvent::MoveRel { dx, dy } => self.input.move_rel(dx, dy),
            InputEvent::Scroll { dx, dy, discrete } => self.input.scroll(dx, dy, discrete),
        };
        r.map_err(media::err)
    }
}

struct X11Sink {
    input: x11::Input,
}

impl InputSink for X11Sink {
    fn inject(&mut self, ev: &InputEvent) -> media::Result<()> {
        let r = match *ev {
            InputEvent::Key { code, down } => self.input.key(code, down),
            InputEvent::KeyRepeat { .. } => Ok(()), // the X server autorepeats held keys
            InputEvent::Button { button, down } => match wire_button_to_evdev(button) {
                Some(b) => self.input.button(b, down),
                None => Ok(()),
            },
            InputEvent::MoveAbs { x, y } => self.input.move_abs(x, y),
            InputEvent::MoveRel { dx, dy } => self.input.move_rel(dx, dy),
            InputEvent::Scroll { dx, dy, discrete } => self.input.scroll(dx, dy, discrete),
        };
        r.map_err(media::err)
    }
}

struct NullSink;

impl InputSink for NullSink {
    fn inject(&mut self, _ev: &InputEvent) -> media::Result<()> {
        Ok(())
    }
}
