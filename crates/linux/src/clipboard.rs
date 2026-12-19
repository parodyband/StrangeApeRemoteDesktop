//! Clipboard access on Linux desktops.
//!
//! * Text: KDE Klipper over D-Bus, falling back to the `wl-clipboard` tools
//!   (wl-paste / wl-copy) on other Wayland desktops.
//! * Images (PNG): read and written with `wl-clipboard` (Klipper's D-Bus API
//!   is text-only), once per copy rather than on every poll. What says the
//!   clipboard changed:
//!   - `wl-paste --watch`, which needs the wlroots data-control protocol
//!     (wlroots desktops, older Plasma; not GNOME);
//!   - otherwise Klipper's `clipboardHistoryUpdated` signal. Plasma 6.6+
//!     only offers the newer ext-data-control, which wl-clipboard 2.2
//!     doesn't speak; there an image copy shows up in Klipper as a
//!     "▨ 1920x1080 32bpp" label.

use crate::dbus::{self, Connection, Message, Value};
use sard_core::media::Clipboard;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

enum Backend {
    Klipper(Connection),
    WlClipboard,
}

/// Where change notifications come from.
enum Source {
    /// `wl-paste --watch`; also lists the offered types.
    WlPaste(Child),
    /// Klipper's history signal, on its own bus connection; the offered
    /// types are inferred from Klipper's text.
    Klipper(Arc<AtomicBool>),
}

/// Clipboard change notifications, and what the clipboard offered at the
/// last change.
struct Watch {
    source: Source,
    changes: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    seen: u64,
    has_text: bool,
    has_png: bool,
    /// None: not read since the last change.
    image: Option<Option<Arc<[u8]>>>,
}

impl Watch {
    fn start() -> Option<Watch> {
        // The command gets the contents on stdin at every change: drain them
        // (so the source app never sees a broken pipe) and print a line.
        let mut child = Command::new("wl-paste")
            .args(["--watch", "sh", "-c", "cat >/dev/null; echo"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // Without wlroots data-control it prints an error and exits at once.
        for _ in 0..20 {
            if !matches!(child.try_wait(), Ok(None)) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = child.stdout.take()?;
        let changes = Arc::new(AtomicU64::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let (c, a) = (Arc::clone(&changes), Arc::clone(&alive));
        std::thread::Builder::new()
            .name("sard-clipboard-watch".into())
            .spawn(move || {
                for line in BufReader::new(out).lines() {
                    if line.is_err() {
                        break;
                    }
                    c.fetch_add(1, Ordering::Relaxed);
                }
                // wl-paste exited: no data-control protocol, or we're shutting down.
                a.store(false, Ordering::Relaxed);
            })
            .ok()?;
        Some(Watch::new(Source::WlPaste(child), changes, alive))
    }

    fn new(source: Source, changes: Arc<AtomicU64>, alive: Arc<AtomicBool>) -> Watch {
        Watch { source, changes, alive, seen: u64::MAX, has_text: false, has_png: false, image: None }
    }

    /// Count Klipper's `clipboardHistoryUpdated` signals.
    fn start_klipper() -> Option<Watch> {
        let conn = Connection::session().ok()?;
        conn.add_match(
            "type='signal',interface='org.kde.klipper.klipper',path='/klipper',member='clipboardHistoryUpdated'",
        )
        .ok()?;
        let changes = Arc::new(AtomicU64::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let (c, a, s) = (Arc::clone(&changes), Arc::clone(&alive), Arc::clone(&stop));
        std::thread::Builder::new()
            .name("sard-clipboard-klipper".into())
            .spawn(move || {
                let is_update =
                    |m: &Message| m.msg_type == dbus::SIGNAL && m.member.as_deref() == Some("clipboardHistoryUpdated");
                while !s.load(Ordering::Relaxed) {
                    match conn.wait(is_update, Instant::now() + Duration::from_millis(500)) {
                        Ok(_) => {
                            c.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) if e.starts_with("timed out") => {}
                        Err(_) => break,
                    }
                }
                a.store(false, Ordering::Relaxed);
            })
            .ok()?;
        Some(Watch::new(Source::Klipper(stop), changes, alive))
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Re-read the offered types if the clipboard changed.
    fn refresh(&mut self, klipper: Option<&Connection>) {
        let n = self.changes.load(Ordering::Relaxed);
        if n == self.seen {
            return;
        }
        self.seen = n;
        self.image = None;
        if let Source::Klipper(_) = self.source {
            // Asking wl-paste for the types on every copy would flash a
            // focus-grabbing surface without data-control: go by Klipper.
            let image = klipper.and_then(klipper_text).is_some_and(|t| is_klipper_image_label(&t));
            (self.has_text, self.has_png) = (!image, image);
            return;
        }
        let types = Command::new("wl-paste")
            .arg("--list-types")
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let types: Vec<&str> = types.lines().map(str::trim).collect();
        self.has_text = types.iter().any(|t| is_text_type(t));
        self.has_png = types.contains(&"image/png");
    }

    fn image(&mut self, klipper: Option<&Connection>) -> Option<Arc<[u8]>> {
        self.refresh(klipper);
        if self.has_text || !self.has_png {
            return None;
        }
        self.image
            .get_or_insert_with(|| {
                let out = Command::new("wl-paste")
                    .args(["--no-newline", "--type", "image/png"])
                    .stderr(Stdio::null())
                    .output()
                    .ok()?;
                (out.status.success() && out.stdout.starts_with(b"\x89PNG")).then(|| out.stdout.into())
            })
            .clone()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        match &mut self.source {
            Source::WlPaste(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Source::Klipper(stop) => stop.store(true, Ordering::Relaxed),
        }
    }
}

fn klipper_text(c: &Connection) -> Option<String> {
    c.call("org.kde.klipper", "/klipper", "org.kde.klipper.klipper", "getClipboardContents", &[])
        .ok()
        .and_then(|m| m.body.into_iter().next())
        .and_then(|v| v.as_str().map(String::from))
}

fn is_text_type(t: &str) -> bool {
    t.starts_with("text/plain") || matches!(t, "UTF8_STRING" | "STRING" | "TEXT")
}

/// Klipper describes an image as text like "▨ 1920x1080 32bpp": that's not
/// something to paste.
fn is_klipper_image_label(t: &str) -> bool {
    t.starts_with('▨') && t.len() < 64 && !t.contains('\n')
}

pub struct LinuxClipboard {
    backend: Backend,
    watch: Option<Watch>,
    /// wl-clipboard is installed (images can be read and written).
    wl: bool,
}

fn has_wl_clipboard() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && Command::new("wl-paste")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

impl LinuxClipboard {
    pub fn open() -> Option<Self> {
        let wl = has_wl_clipboard();
        let watch = if wl { Watch::start() } else { None };
        if let Ok(c) = Connection::session()
            && c.call("org.kde.klipper", "/klipper", "org.kde.klipper.klipper", "getClipboardContents", &[]).is_ok()
        {
            let watch = watch.or_else(|| wl.then(Watch::start_klipper).flatten());
            return Some(Self { backend: Backend::Klipper(c), watch, wl });
        }
        wl.then_some(Self { backend: Backend::WlClipboard, watch, wl })
    }

    pub fn backend_name(&self) -> &'static str {
        match (&self.backend, self.wl) {
            (Backend::Klipper(_), true) => "Klipper (D-Bus), images via wl-clipboard",
            (Backend::Klipper(_), false) => "Klipper (D-Bus); install wl-clipboard to sync images",
            (Backend::WlClipboard, _) => "wl-clipboard",
        }
    }

    /// The change watcher, while it's running. `wl-paste --watch` exits at
    /// once when the compositor lacks wlroots data-control: under Klipper,
    /// watch Klipper's signal instead.
    fn watch(&mut self) -> Option<(&mut Watch, Option<&Connection>)> {
        let klipper = match &self.backend {
            Backend::Klipper(c) => Some(c),
            Backend::WlClipboard => None,
        };
        let dead = self.watch.as_ref().is_some_and(|w| !w.alive() && matches!(w.source, Source::WlPaste(_)));
        if dead && klipper.is_some() {
            self.watch = Watch::start_klipper();
        }
        let w = self.watch.as_mut().filter(|w| w.alive())?;
        Some((w, klipper))
    }
}

impl Clipboard for LinuxClipboard {
    fn get(&mut self) -> Option<String> {
        // An image with no text: nothing to read as text.
        if let Some((w, k)) = self.watch() {
            w.refresh(k);
            if !w.has_text && w.has_png {
                return None;
            }
        }
        match &self.backend {
            Backend::Klipper(c) => klipper_text(c).filter(|t| !is_klipper_image_label(t)),
            Backend::WlClipboard => {
                let out = Command::new("wl-paste")
                    .args(["--no-newline", "--type", "text/plain"])
                    .stderr(Stdio::null())
                    .output()
                    .ok()?;
                out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
            }
        }
    }

    fn set(&mut self, text: &str) {
        match &self.backend {
            Backend::Klipper(c) => {
                let _ = c.call(
                    "org.kde.klipper",
                    "/klipper",
                    "org.kde.klipper.klipper",
                    "setClipboardContents",
                    &[Value::Str(text.to_string())],
                );
            }
            Backend::WlClipboard => wl_copy("text/plain", text.as_bytes()),
        }
    }

    fn get_image(&mut self) -> Option<Arc<[u8]>> {
        let (w, k) = self.watch()?;
        w.image(k)
    }

    fn set_image(&mut self, png: &[u8]) -> bool {
        if !self.wl {
            return false;
        }
        wl_copy("image/png", png);
        true
    }
}

/// Offer `data` as the clipboard. wl-copy keeps serving it from a background
/// process until something else is copied.
fn wl_copy(mime: &str, data: &[u8]) {
    if let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(data);
        }
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_rules() {
        assert!(is_text_type("text/plain;charset=utf-8"));
        assert!(is_text_type("UTF8_STRING"));
        assert!(!is_text_type("text/html"));
        assert!(!is_text_type("image/png"));
        assert!(is_klipper_image_label("▨ 1920x1080 32bpp"));
        assert!(!is_klipper_image_label("hello"));
    }

    /// Read-only look at the real desktop clipboard (never writes to it):
    /// `cargo test -p sard-linux clipboard::tests::live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live() {
        let Some(mut c) = LinuxClipboard::open() else { return eprintln!("no clipboard") };
        let source = c.watch().map(|(w, _)| match w.source {
            Source::WlPaste(_) => "wl-paste --watch",
            Source::Klipper(_) => "Klipper signal",
        });
        eprintln!("{} — changes from {source:?}", c.backend_name());
        eprintln!("text: {:?}", c.get().map(|t| t.chars().take(40).collect::<String>()));
        eprintln!("image: {:?} bytes", c.get_image().map(|p| p.len()));
    }
}
