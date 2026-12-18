//! `sard app` (also `sard` with no arguments on a desktop, and the macOS app
//! bundle): a menu-bar / system-tray app that shares this computer and opens
//! viewer windows to paired hosts, with quick switching between their screens.

use crate::args::Args;
use crate::client;
use crate::connecting::{Pending, Reply};
use crate::host::{HostService, HostStatus};
use crate::session::{AppEvent, Outcome, Session, SessionEvent, SessionOpts};
use crate::{Result, platform};
use sard_core::config::{self, Aliases, KnownHosts, TrustStore};
use sard_core::media::{MenuEntry, Rgba, Tray, TrayIcons};
use sard_core::proto::Control;
use sard_core::{error, info, warn};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::WindowId;

fn rgba(size: u32, bytes: &[u8]) -> Rgba {
    Rgba { width: size, height: size, pixels: bytes.to_vec() }
}

fn tray_icons() -> TrayIcons {
    TrayIcons {
        mono: rgba(44, include_bytes!("../assets/tray/mono.rgba")),
        mono_active: rgba(44, include_bytes!("../assets/tray/mono_active.rgba")),
        color: rgba(64, include_bytes!("../assets/tray/color.rgba")),
        color_active: rgba(64, include_bytes!("../assets/tray/color_active.rgba")),
    }
}

/// Show a message without blocking the event loop (macOS dialogs are modal
/// `osascript` runs that only return when dismissed).
fn notify(title: &str, message: &str) {
    let (t, m) = (title.to_string(), message.to_string());
    std::thread::spawn(move || platform::show_message(&t, &m));
}

/// `settings.txt`: `key=value` lines.
struct Settings {
    share: bool,
    /// Paired devices may open terminals here (off unless turned on).
    terminal: bool,
    /// An update the user chose "Skip This Version" for.
    skip_version: Option<String>,
}

impl Settings {
    fn path() -> std::path::PathBuf {
        config::config_dir().join("settings.txt")
    }

    fn load() -> Settings {
        let mut s = Settings { share: true, terminal: false, skip_version: None };
        if let Ok(text) = std::fs::read_to_string(Self::path()) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let on = matches!(v.trim(), "on" | "true" | "1" | "yes");
                    match k.trim() {
                        "share" => s.share = on,
                        "terminal" => s.terminal = on,
                        "skip_version" if !v.trim().is_empty() => s.skip_version = Some(v.trim().to_string()),
                        _ => {}
                    }
                }
            }
        }
        s
    }

    fn save(&self) {
        let onoff = |b: bool| if b { "on" } else { "off" };
        let mut text = format!("# sard app settings\nshare={}\nterminal={}\n", onoff(self.share), onoff(self.terminal));
        if let Some(v) = &self.skip_version {
            text += &format!("skip_version={v}\n");
        }
        if let Err(e) = config::write_private_file(&config::config_dir(), "settings.txt", &text) {
            warn!("cannot save settings: {e}");
        }
    }
}

/// Without a terminal (launcher, login item, app bundle), log to a file
/// instead of nowhere: Linux `~/.local/state/sard/app.log`, macOS
/// `~/Library/Logs/Sard/app.log`, Windows `%LOCALAPPDATA%\Sard\app.log`.
#[cfg(windows)]
fn log_to_file() {
    // Started from the desktop: close the console window Windows opened for us.
    if sard_windows::os::console_is_ours() {
        sard_windows::os::detach_console();
    }
    if sard_windows::os::stderr_is_console() {
        return;
    }
    let Some(base) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) else { return };
    let dir = base.join("Sard");
    let path = dir.join("app.log");
    let _ = std::fs::create_dir_all(&dir);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 << 20) {
        let _ = std::fs::rename(&path, dir.join("app.log.1"));
    }
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        sard_windows::os::redirect_stderr(f);
    }
}

#[cfg(unix)]
fn log_to_file() {
    // SAFETY: isatty on a standard descriptor.
    if unsafe { libc::isatty(2) } == 1 {
        return;
    }
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else { return };
    let dir = if cfg!(target_os = "macos") {
        home.join("Library/Logs/Sard")
    } else {
        std::env::var_os("XDG_STATE_HOME").map_or_else(|| home.join(".local/state"), Into::into).join("sard")
    };
    let path = dir.join("app.log");
    let _ = std::fs::create_dir_all(&dir);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 << 20) {
        let _ = std::fs::rename(&path, dir.join("app.log.1"));
    }
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::os::fd::AsRawFd;
        // SAFETY: duplicate our log file onto stderr; both descriptors are valid.
        unsafe {
            libc::dup2(f.as_raw_fd(), 2);
        }
    }
}

pub fn run(args: &Args) -> Result<()> {
    log_to_file();
    info!("Sard {} starting", env!("CARGO_PKG_VERSION"));
    crate::update::remove_replaced();
    // After an update, the new process starts while the old one is still exiting.
    let mut lock = crate::lock_file("app.lock")?;
    if lock.is_none() && std::env::var_os(crate::update::RESTARTED_ENV).is_some() {
        let deadline = Instant::now() + Duration::from_secs(15);
        while lock.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
            lock = crate::lock_file("app.lock")?;
        }
    }
    let Some(_lock) = lock else {
        println!("Sard is already running (look for it in the menu bar / system tray).");
        return Ok(());
    };
    let event_loop = crate::event_loop()?;
    let mut app = App {
        args: args.clone(),
        proxy: event_loop.create_proxy(),
        tray: None,
        host: None,
        host_error: None,
        settings: Settings::load(),
        sessions: Vec::new(),
        connecting: Vec::new(),
        next_id: 1,
        actions: Vec::new(),
        action_base: 1,
        started: false,
        pairing_busy: false,
        next_refresh: None,
        update: None,
        update_busy: false,
        update_installing: false,
        reconnect_after_update: false,
        offered: Vec::new(),
        // First check shortly after start, then twice a day.
        next_update_check: Instant::now() + Duration::from_secs(15),
        missing_permissions: Vec::new(),
        next_permission_check: None,
        next_share_retry: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

#[derive(Clone, Debug)]
enum Action {
    Connect(String),
    Focus(u64),
    SelectDisplay(u64, u32),
    Fullscreen(u64),
    Disconnect(u64),
    Pair,
    ToggleShare,
    ToggleTerminal,
    KickViewer,
    ChooseScreens,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ToggleUnlockedAccess,
    ToggleLogin,
    CheckUpdates,
    InstallUpdate,
    OpenPermission(&'static str),
    SetUpAnywhere,
    AnywhereOff,
    AirDropSettings,
    ForgetHost([u8; 32], String),
    RemoveDevice([u8; 32], String),
    Quit,
}

const UPDATE_INTERVAL: Duration = Duration::from_secs(12 * 3600);

struct App {
    args: Args,
    proxy: EventLoopProxy<AppEvent>,
    tray: Option<Box<dyn Tray>>,
    host: Option<HostService>,
    host_error: Option<String>,
    settings: Settings,
    sessions: Vec<Session>,
    /// Connect attempts in flight (or failed, showing why), each in its own window.
    connecting: Vec<Pending>,
    next_id: u64,
    /// Menu item id → action (ids are never reused, so stale clicks miss).
    actions: Vec<(u32, Action)>,
    action_base: u32,
    started: bool,
    pairing_busy: bool,
    /// Re-render the menu then (pairing-code countdown).
    next_refresh: Option<Instant>,
    /// A newer release, once a check found one.
    update: Option<crate::update::UpdateInfo>,
    update_busy: bool,
    update_installing: bool,
    /// Reconnect this app's sessions and the host's viewer after the update
    /// restarts Sard.
    reconnect_after_update: bool,
    /// Versions already offered in a dialog this run (background checks ask once).
    offered: Vec<String>,
    next_update_check: Instant,
    /// Host permissions not granted yet (macOS), re-checked while any are missing.
    missing_permissions: Vec<&'static str>,
    next_permission_check: Option<Instant>,
    /// Sharing is wanted but couldn't start (port busy...): try again then.
    next_share_retry: Option<Instant>,
}

/// (session id, label, [(display id, name)], current display)
/// (session id, label, [(display id, name)], current display, Wi-Fi stalls seen)
type SessionMenu = (u64, String, Vec<(u32, String)>, Option<u32>, bool);

/// Remove a paired host and any aliases pointing at it.
fn forget_host(key: &[u8; 32]) -> Result<()> {
    let dir = config::config_dir();
    if let Some(h) = KnownHosts::load(&dir)?.remove(key)? {
        Aliases::load(&dir)?.remove_for(&h)?;
        info!("forgot {} ({})", h.name, h.addr);
    }
    Ok(())
}

/// One paired host as shown in the menu.
struct HostEntry {
    key: [u8; 32],
    label: String,
    target: String,
}

fn paired_hosts() -> Vec<HostEntry> {
    let dir = config::config_dir();
    let (Ok(known), Ok(aliases)) = (KnownHosts::load(&dir), Aliases::load(&dir)) else { return Vec::new() };
    known
        .hosts
        .iter()
        .map(|h| {
            let alias = aliases.entries.iter().find(|(_, addr)| {
                addr == &h.addr
                    || addr.eq_ignore_ascii_case(&h.name)
                    || known.find(addr).is_some_and(|k| k.key == h.key)
            });
            match alias {
                Some((a, _)) if !a.eq_ignore_ascii_case(&h.name) => {
                    HostEntry { key: h.key, label: format!("{a} ({})", h.name), target: a.clone() }
                }
                _ => HostEntry { key: h.key, label: h.name.clone(), target: h.addr.clone() },
            }
        })
        .collect()
}

impl App {
    fn start(&mut self, el: &ActiveEventLoop) {
        let proxy = self.proxy.clone();
        match platform::create_tray(
            tray_icons(),
            Box::new(move |id| {
                let _ = proxy.send_event(AppEvent::Menu(id));
            }),
        ) {
            Ok(t) => self.tray = Some(t),
            Err(e) => {
                error!("cannot create the tray icon: {e}");
                platform::show_message("Sard", &format!("Sard could not add its icon to the system tray:\n{e}"));
                el.exit();
                return;
            }
        }
        if self.settings.share {
            self.start_host();
        }
        platform::set_dock_visible(false);
        for target in take_reconnect_list() {
            info!("reconnecting to {target} after the update");
            self.connect_retrying(el, target, Duration::from_secs(60));
        }
        self.refresh();
    }

    fn start_host(&mut self) {
        let proxy = self.proxy.clone();
        let on_change = Box::new(move || {
            let _ = proxy.send_event(AppEvent::HostChanged);
        });
        match HostService::start(&self.args, false, on_change) {
            Ok(h) => {
                h.set_terminal_allowed(self.settings.terminal);
                let st = h.status();
                info!("sharing as {} on port {}", st.name, st.port);
                for m in &st.missing_permissions {
                    warn!("permission needed — {m}");
                }
                self.host = Some(h);
                self.host_error = None;
                self.next_share_retry = None;
                self.check_permissions();
            }
            Err(e) => {
                let msg = if e.to_string().contains("in use") {
                    "another program is using Sard's port".to_string()
                } else if e.to_string().contains("already sharing") {
                    "Sard is already sharing from a terminal (`sard host`)".to_string()
                } else {
                    e.to_string()
                };
                if self.host_error.as_deref() != Some(msg.as_str()) {
                    error!("cannot share this computer: {e}");
                }
                self.host_error = Some(msg);
                // Keep trying: the other program may go away.
                self.next_share_retry = Some(Instant::now() + Duration::from_secs(5));
            }
        }
    }

    /// Re-check host permissions (granted in System Settings meanwhile?).
    fn check_permissions(&mut self) {
        let now = if self.host.is_some() { platform::missing_host_permissions() } else { Vec::new() };
        self.next_permission_check = (!now.is_empty()).then(|| Instant::now() + Duration::from_secs(2));
        if now != self.missing_permissions {
            self.missing_permissions = now;
            self.refresh();
        }
    }

    fn host_status(&self) -> Option<HostStatus> {
        self.host.as_ref().map(HostService::status)
    }

    fn action(&mut self, a: Action) -> u32 {
        let id = self.action_base;
        self.action_base = self.action_base.wrapping_add(1).max(1);
        self.actions.push((id, a));
        id
    }

    fn item(&mut self, label: impl Into<String>, a: Action) -> MenuEntry {
        MenuEntry::Item { id: self.action(a), label: label.into(), enabled: true, checked: None }
    }

    fn check(&mut self, label: impl Into<String>, on: bool, a: Action) -> MenuEntry {
        MenuEntry::Item { id: self.action(a), label: label.into(), enabled: true, checked: Some(on) }
    }

    fn text(label: impl Into<String>) -> MenuEntry {
        MenuEntry::Item { id: 0, label: label.into(), enabled: false, checked: None }
    }

    /// The tray menu, kept short: what this computer is doing (plus anything
    /// that needs attention), the other computers (one click to connect),
    /// pairing, then everything else under Settings.
    fn build_menu(&mut self) -> Vec<MenuEntry> {
        self.actions.clear();
        let mut m = Vec::new();
        let status = self.host_status();
        self.next_refresh = None;

        // ---- this computer ----
        match (&status, &self.host_error) {
            (Some(st), _) => {
                let line = match (&st.viewer, st.ips.first()) {
                    (Some(v), _) => format!("{v} is viewing this computer"),
                    (None, Some(ip)) => format!("Shared as {} · {ip}", st.name),
                    (None, None) => format!("Shared as {}", st.name),
                };
                m.push(Self::text(line));
                if let Some(v) = &st.viewer {
                    let k = self.item(format!("Disconnect {v}"), Action::KickViewer);
                    m.push(k);
                }
                if !st.terminal_clients.is_empty() {
                    m.push(Self::text(format!("Terminal open from {}", st.terminal_clients.join(", "))));
                }
                if let Some((code, until)) = &st.pairing {
                    let mins = until.saturating_duration_since(Instant::now()).as_secs().div_ceil(60);
                    let e = self.item(format!("Pairing code {code} · {mins} min left"), Action::Pair);
                    m.push(e);
                    self.next_refresh = Some(Instant::now() + Duration::from_secs(30));
                }
                if let Some(a) = st.anywhere.as_ref().filter(|a| !a.online) {
                    let why: String = a.error.as_deref().unwrap_or("connecting…").chars().take(60).collect();
                    m.push(Self::text(format!("⚠ Connect Anywhere: {why}")));
                }
            }
            (None, Some(e)) => m.push(Self::text(format!("Not shared: {e}"))),
            (None, None) => m.push(Self::text("Not shared")),
        }
        for p in self.missing_permissions.clone() {
            let e = self.item(format!("⚠ Allow {p}…"), Action::OpenPermission(p));
            m.push(e);
        }
        match (&self.update, self.update_installing) {
            (Some(u), true) => m.push(Self::text(format!("Installing Sard {}…", u.version))),
            (Some(u), false) if !self.update_busy => {
                let e = self.item(format!("Install Sard {} and Restart", u.version), Action::InstallUpdate);
                m.push(e);
            }
            _ => {}
        }
        m.push(MenuEntry::Separator);

        // ---- other computers ----
        // Open viewers: a submenu each, for their screens and window.
        let sessions: Vec<SessionMenu> = self
            .sessions
            .iter()
            .map(|s| {
                let (list, cur) = s.displays();
                let list = list
                    .iter()
                    .map(|d| {
                        let size = if d.width > 0 { format!(" — {}×{}", d.width, d.height) } else { String::new() };
                        (d.id, format!("{}{size}", d.name))
                    })
                    .collect();
                (s.id, s.label.clone(), list, cur, s.wifi_stalls)
            })
            .collect();
        for (sid, label, displays, current, stalls) in sessions {
            let mut sub = Vec::new();
            if stalls {
                sub.push(self.item("⚠ Wi-Fi Stalls: Turn Off AirDrop & Handoff…", Action::AirDropSettings));
            }
            sub.push(self.item("Show Window", Action::Focus(sid)));
            sub.push(self.item("Full Screen", Action::Fullscreen(sid)));
            if displays.len() > 1 {
                sub.push(MenuEntry::Separator);
                for (did, name) in displays {
                    sub.push(self.check(name, current == Some(did), Action::SelectDisplay(sid, did)));
                }
            }
            sub.push(MenuEntry::Separator);
            sub.push(self.item("Disconnect", Action::Disconnect(sid)));
            let warn = if stalls { "⚠ " } else { "" };
            m.push(MenuEntry::Submenu { label: format!("{warn}Viewing {label}"), enabled: true, items: sub });
        }
        for p in &self.connecting {
            let what = if p.failed() { "Couldn't connect to" } else { "Connecting to" };
            m.push(Self::text(format!("{what} {}…", p.label)));
        }
        // Paired computers that aren't open: one click connects.
        let hosts = paired_hosts();
        for h in &hosts {
            let busy = self.sessions.iter().any(|s| s.target == h.target)
                || self.connecting.iter().any(|p| p.target == h.target);
            if !busy {
                let e = self.item(format!("Connect to {}", h.label), Action::Connect(h.target.clone()));
                m.push(e);
            }
        }
        let pair = if self.pairing_busy {
            Self::text("Pairing…")
        } else {
            self.item("Pair a New Computer…", Action::Pair)
        };
        m.push(pair);
        m.push(MenuEntry::Separator);

        // ---- settings ----
        let mut s = Vec::new();
        s.push(self.check("Share This Computer", self.settings.share, Action::ToggleShare));
        s.push(self.check("Allow Terminal Access", self.settings.terminal, Action::ToggleTerminal));
        if status.is_some() && cfg!(target_os = "linux") {
            s.push(self.item("Choose Screens to Share…", Action::ChooseScreens));
        }
        #[cfg(target_os = "linux")]
        if self.settings.share && sard_linux::unattended::can_preauthorize() {
            let on = sard_linux::unattended::preauthorized();
            s.push(self.check("Allow Connections While Locked", on, Action::ToggleUnlockedAccess));
        }
        let login = self.check("Start at Login", platform::launch_at_login(), Action::ToggleLogin);
        s.push(login);
        s.push(MenuEntry::Separator);
        let devices = TrustStore::load(&config::config_dir()).map(|t| t.peers).unwrap_or_default();
        if !devices.is_empty() {
            let mut items = Vec::new();
            for d in devices {
                let name = if d.name.is_empty() { sard_core::crypto::fingerprint(&d.key) } else { d.name.clone() };
                items.push(self.item(format!("Remove {name}…"), Action::RemoveDevice(d.key, name)));
            }
            s.push(MenuEntry::Submenu { label: "Computers That Can Connect Here".into(), enabled: true, items });
        }
        if !hosts.is_empty() {
            let mut items = Vec::new();
            for h in hosts {
                items.push(self.item(format!("Forget {}…", h.label), Action::ForgetHost(h.key, h.label)));
            }
            s.push(MenuEntry::Submenu { label: "Computers You Connect To".into(), enabled: true, items });
        }
        if sard_core::anywhere::Service::load(&config::config_dir()).is_some() {
            let online = status.as_ref().and_then(|st| st.anywhere.as_ref()).is_some_and(|a| a.online);
            let state = Self::text(if online { "Reachable from anywhere" } else { "Not reachable yet" });
            let change = self.item("Change Invite Code…", Action::SetUpAnywhere);
            let off = self.item("Turn Off on This Computer…", Action::AnywhereOff);
            let items = vec![state, MenuEntry::Separator, change, off];
            s.push(MenuEntry::Submenu { label: "Connect Anywhere".into(), enabled: true, items });
        } else {
            s.push(self.item("Connect Anywhere (Invite Only)…", Action::SetUpAnywhere));
        }
        s.push(MenuEntry::Separator);
        let upd = if self.update_busy {
            Self::text("Checking for Updates…")
        } else {
            self.item("Check for Updates…", Action::CheckUpdates)
        };
        s.push(upd);
        s.push(Self::text(format!("Sard {}", env!("CARGO_PKG_VERSION"))));
        m.push(MenuEntry::Submenu { label: "Settings".into(), enabled: true, items: s });
        let quit = self.item("Quit Sard", Action::Quit);
        m.push(quit);
        m
    }

    fn refresh(&mut self) {
        let menu = self.build_menu();
        let status = self.host_status();
        let viewer = status.as_ref().and_then(|s| s.viewer.clone());
        let mut tip = Vec::new();
        if !self.sessions.is_empty() {
            let names: Vec<&str> = self.sessions.iter().map(|s| s.label.as_str()).collect();
            tip.push(format!("Viewing {}", names.join(", ")));
        }
        match (&status, viewer) {
            (Some(_), Some(v)) => tip.push(format!("{v} is viewing this computer")),
            (Some(st), None) => tip.push(format!("Shared as {}", st.name)),
            (None, _) => tip.push("Not sharing".into()),
        }
        let active = !self.sessions.is_empty() || status.as_ref().is_some_and(|s| s.viewer.is_some());
        if let Some(t) = &self.tray {
            t.set_menu(menu);
            t.set_tooltip(&tip.join(" · "));
            t.set_active(active);
        }
        platform::set_dock_visible(!self.sessions.is_empty() || !self.connecting.is_empty());
    }

    /// Open a window showing the attempt right away, and dial in the background.
    fn connect(&mut self, el: &ActiveEventLoop, target: String) {
        if let Some(s) = self.sessions.iter().find(|s| s.target == target) {
            s.focus();
            return;
        }
        if let Some(i) = self.connecting.iter().position(|p| p.target == target) {
            self.connecting[i].focus();
            if self.connecting[i].failed() {
                self.dial(i);
            }
            return;
        }
        let label = match client::resolve(&target) {
            Ok((host, _)) => host.name,
            Err(e) => {
                notify("Sard", &e.to_string());
                return;
            }
        };
        let id = self.next_id;
        self.next_id += 1;
        match Pending::open(el, id, label.clone(), target) {
            Ok(p) => self.connecting.push(p),
            Err(e) => {
                notify("Sard", &format!("Cannot open a window for {label}: {e}"));
                return;
            }
        }
        self.dial(self.connecting.len() - 1);
    }

    /// (Re)start the background connect for `self.connecting[i]`.
    fn dial(&mut self, i: usize) {
        let p = &mut self.connecting[i];
        p.retry();
        let (host, addr) = match client::resolve(&p.target) {
            Ok(x) => x,
            Err(e) => {
                p.fail(&e.to_string());
                return;
            }
        };
        let (id, label, progress) = (p.id, p.label.clone(), p.progress());
        let (proxy, args) = (self.proxy.clone(), self.args.clone());
        std::thread::spawn(move || {
            let result = client::dial_with_progress(&host, &addr, &args, sard_core::proto::lane::SCREEN, progress)
                .map_err(|e| e.to_string());
            let _ = proxy.send_event(AppEvent::Connected { id, label, result });
        });
        self.refresh();
    }

    /// "Pair a New Computer…": one dialog for both directions, so nobody has
    /// to work out which side does what. When this computer is shared it
    /// shows this computer's address and code (for the other side to type),
    /// and Enter Code… pairs with another computer from here.
    fn pair(&mut self) {
        if self.pairing_busy {
            return;
        }
        let here = self.host.as_ref().map(|h| {
            let st = h.status();
            // Keep a code that's still valid: someone may be typing it.
            let code = match st.pairing {
                Some((c, _)) => c,
                None => h.new_pairing_code(),
            };
            (st.ips, st.name, code, h.pairing_link())
        });
        self.pairing_busy = true;
        let (proxy, args) = (self.proxy.clone(), self.args.clone());
        std::thread::spawn(move || {
            let r = (|| -> Result<Option<String>> {
                if let Some((ips, name, code, link)) = here {
                    let addr = ips.first().cloned().unwrap_or(name);
                    // Several when VPNs or virtual adapters (WSL, Docker) add
                    // their own, in case the first isn't the reachable one.
                    let others = match ips.get(1..) {
                        Some(rest) if !rest.is_empty() => {
                            format!("\n(if that doesn't work, try {})", rest.join(" or "))
                        }
                        _ => String::new(),
                    };
                    let qr = link.and_then(|l| sard_core::qr::QrCode::encode(l.as_bytes()));
                    let phone = if qr.is_some() {
                        "From an iPhone: scan this code with the Sard app or the Camera.\n\n"
                    } else {
                        ""
                    };
                    let msg = format!(
                        "{phone}To control this computer from another one, choose “Pair a New Computer…” in Sard \
                         there, click Enter Code…, and type:\n\n\
                         Address:  {addr}{others}\nCode:  {code}\n\n\
                         The code works once, within 10 minutes.\n\n\
                         To control another computer from this one, click Enter Code… here instead."
                    );
                    let buttons = ["Enter Code…", "Done"];
                    let choice = match &qr {
                        Some(qr) => platform::choose_with_qr("Pair a New Computer", &msg, qr, &buttons),
                        None => platform::choose("Pair a New Computer", &msg, &buttons),
                    };
                    if choice != Some(0) {
                        return Ok(None);
                    }
                }
                let Some(addr) = platform::prompt_text(
                    "Pair a New Computer",
                    "On the computer you want to control, choose “Pair a New Computer…” in Sard. \
                     Type the address it shows (for example 192.168.1.20):",
                ) else {
                    return Ok(None);
                };
                let addr = addr.trim().to_string();
                if addr.is_empty() {
                    return Ok(None);
                }
                let Some(code) = platform::prompt_text(
                    "Pair a New Computer",
                    &format!("Code shown on {addr} (6 digits; the space is optional):"),
                ) else {
                    return Ok(None);
                };
                let cfg = crate::net_config(&args)?;
                let (name, _, stored) = crate::pair_and_save(&addr, code.trim(), &cfg)?;
                info!("paired with {name} at {stored}");
                Ok(Some(stored))
            })();
            let _ = proxy.send_event(AppEvent::Paired(r.map_err(|e| e.to_string())));
        });
        self.refresh();
    }

    fn on_menu(&mut self, el: &ActiveEventLoop, id: u32) {
        let Some(a) = self.actions.iter().find(|(i, _)| *i == id).map(|(_, a)| a.clone()) else { return };
        info!("menu: {a:?}");
        match a {
            Action::Connect(t) => self.connect(el, t),
            Action::Focus(sid) => {
                if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                    s.focus();
                }
            }
            Action::SelectDisplay(sid, did) => {
                if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                    s.select_display(did);
                }
            }
            Action::Fullscreen(sid) => {
                if let Some(s) = self.sessions.iter().find(|s| s.id == sid) {
                    s.toggle_fullscreen();
                    s.focus();
                }
            }
            Action::Disconnect(sid) => {
                self.sessions.retain(|s| s.id != sid);
                self.refresh();
            }
            Action::Pair => self.pair(),
            Action::ToggleShare => {
                self.settings.share = !self.settings.share;
                self.settings.save();
                if self.settings.share {
                    self.start_host();
                } else {
                    self.host = None;
                    self.host_error = None;
                    self.next_share_retry = None;
                }
                self.check_permissions();
                self.refresh();
            }
            Action::ToggleTerminal => {
                self.settings.terminal = !self.settings.terminal;
                self.settings.save();
                if let Some(h) = &self.host {
                    h.set_terminal_allowed(self.settings.terminal);
                }
                self.refresh();
            }
            Action::KickViewer => {
                if let Some(h) = &self.host {
                    h.disconnect_viewer();
                }
            }
            Action::ChooseScreens => {
                let _ = std::fs::remove_file(config::config_dir().join("portal_restore_token"));
                if let Some(h) = &self.host {
                    h.disconnect_viewer();
                }
                notify("Sard", "The next time someone connects, this computer will ask which screens to share.");
            }
            Action::AirDropSettings => {
                // macOS 13+: System Settings → General → AirDrop & Handoff.
                std::thread::spawn(|| {
                    std::process::Command::new("/usr/bin/open")
                        .arg("x-apple.systempreferences:com.apple.AirDrop-Handoff-Settings.extension")
                        .status()
                });
            }
            Action::SetUpAnywhere => {
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let Some(token) = platform::prompt_text(
                        "Connect Anywhere",
                        "Reach your computers from any network, not just this one.\n\n\
                         Connect Anywhere is invite-only for now; paid plans are coming soon.\n\
                         Paste your invite code (the same one on each of your computers):",
                    ) else {
                        return;
                    };
                    if token.trim().is_empty() {
                        return;
                    }
                    match sard_core::anywhere::Service::save_token(&config::config_dir(), &token) {
                        Ok(()) => {
                            let _ = proxy.send_event(AppEvent::AnywhereChanged);
                        }
                        Err(e) => platform::show_message("Connect Anywhere", &e.to_string()),
                    }
                });
            }
            Action::AnywhereOff => {
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    if platform::confirm(
                        "Turn off Connect Anywhere?",
                        "This computer will only be reachable on its local network. \
                         You'll need your invite code to turn it back on.",
                        "Turn Off",
                    ) && sard_core::anywhere::Service::save_token(&config::config_dir(), "").is_ok()
                    {
                        let _ = proxy.send_event(AppEvent::AnywhereChanged);
                    }
                });
            }
            Action::ToggleUnlockedAccess => {
                #[cfg(target_os = "linux")]
                {
                    use sard_linux::unattended;
                    let on = !unattended::preauthorized();
                    match unattended::set_preauthorized(on) {
                        Ok(()) if on => notify(
                            "Sard",
                            "Paired computers can now connect while this one is locked or nobody is at it, without a share dialog.",
                        ),
                        Ok(()) => notify("Sard", "Connecting will ask on this computer again (needs someone at it)."),
                        Err(e) => notify("Sard", &format!("Could not change this setting: {e}")),
                    }
                }
                self.refresh();
            }
            Action::ToggleLogin => {
                let on = !platform::launch_at_login();
                if let Err(e) = platform::set_launch_at_login(on) {
                    notify("Sard", &format!("Could not change Start at Login: {e}"));
                }
                self.refresh();
            }
            Action::OpenPermission(p) => platform::open_permission_settings(p),
            Action::ForgetHost(key, label) => {
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let msg = format!(
                        "This computer won't be able to connect to {label} any more until you pair them again."
                    );
                    if platform::confirm(&format!("Forget {label}?"), &msg, "Forget") {
                        let _ = proxy.send_event(AppEvent::ForgetHost(key));
                    }
                });
            }
            Action::RemoveDevice(key, name) => {
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let msg = format!(
                        "{name} won't be able to view or control this computer any more until you pair them again."
                    );
                    if platform::confirm(&format!("Remove {name}?"), &msg, "Remove") {
                        let _ = proxy.send_event(AppEvent::RemoveDevice(key));
                    }
                });
            }
            Action::CheckUpdates => self.check_updates(true),
            Action::InstallUpdate => self.install_update(),
            Action::Quit => {
                self.sessions.clear();
                self.host = None;
                self.tray = None;
                el.exit();
            }
        }
    }

    fn check_updates(&mut self, manual: bool) {
        if self.update_busy {
            return;
        }
        self.update_busy = manual; // quiet background checks don't change the menu
        self.next_update_check = Instant::now() + UPDATE_INTERVAL;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = crate::update::check().map_err(|e| e.to_string());
            let _ = proxy.send_event(AppEvent::UpdateChecked { manual, result });
        });
        if manual {
            self.refresh();
        }
    }

    fn install_update(&mut self) {
        let Some(info) = self.update.clone() else { return };
        if let Err(e) = crate::update::install_target() {
            notify(
                "Sard update",
                &format!("Sard {} is available, but this copy can't update itself: {e}", info.version),
            );
            return;
        }
        // Installing restarts Sard, which ends connections in both
        // directions: offer to pick them up again afterwards.
        let mut links = Vec::new();
        if let Some(v) = self.host.as_ref().and_then(|h| h.status().viewer) {
            links.push(format!("{v} is connected to this computer"));
        }
        for s in &self.sessions {
            links.push(format!("this computer is connected to {}", s.label));
        }
        if links.is_empty() {
            self.reconnect_after_update = false;
            self.start_install();
            return;
        }
        self.update_busy = true;
        let msg = format!(
            "Installing Sard {} restarts it, which ends the connection ({}).\n\nReconnect automatically when it's back?",
            info.version,
            links.join("; ")
        );
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let choice =
                platform::choose("Sard Update", &msg, &["Reconnect After Update", "Cancel", "Don't Reconnect"]);
            let _ = proxy.send_event(AppEvent::UpdateReconnect(choice));
        });
        self.refresh();
    }

    fn start_install(&mut self) {
        let Some(info) = self.update.clone() else { return };
        self.update_busy = true;
        self.update_installing = true;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            info!("installing Sard {}", info.version);
            let r = crate::update::install(&info).map_err(|e| e.to_string());
            let _ = proxy.send_event(AppEvent::UpdateInstalled(r));
        });
        self.refresh();
    }

    /// One dialog: Install and Restart / Later / Skip This Version.
    fn offer_update(&mut self, u: crate::update::UpdateInfo) {
        self.offered.push(u.version.clone());
        let installable = crate::update::install_target().map_err(|e| e.to_string());
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let current = env!("CARGO_PKG_VERSION");
            if let Err(e) = installable {
                platform::show_message(
                    "Sard Update",
                    &format!(
                        "Sard {} is available (you have {current}), but this copy can't update itself: {e}",
                        u.version
                    ),
                );
                return;
            }
            let notes = u.notes.as_deref().map(|n| format!("\n\nWhat's new: {n}")).unwrap_or_default();
            let msg = format!("Sard {} is available — you have {current}.{notes}", u.version);
            let choice = platform::choose("Sard Update", &msg, &["Install and Restart", "Later", "Skip This Version"]);
            let _ = proxy.send_event(AppEvent::UpdateChoice { version: u.version, choice });
        });
    }

    fn session_closed(&mut self, el: &ActiveEventLoop, sid: u64, reason: &str) {
        if let Some(i) = self.sessions.iter().position(|s| s.id == sid) {
            let s = self.sessions.remove(i);
            info!("session with {} closed: {reason}", s.label);
            let dropped = reason.starts_with("Disconnected:");
            if dropped && s.host_restarting {
                // The host is installing an update and asked us back.
                let target = s.target.clone();
                drop(s); // its window goes before the reconnecting one opens
                self.connect_retrying(el, target, Duration::from_secs(300));
            } else if dropped {
                notify("Sard", &format!("{}: {}", s.label, reason));
            }
        }
        self.refresh();
    }

    /// Connect, retrying quietly for up to `patience` (the host is restarting).
    fn connect_retrying(&mut self, el: &ActiveEventLoop, target: String, patience: Duration) {
        self.connect(el, target.clone());
        if let Some(p) = self.connecting.iter_mut().find(|p| p.target == target) {
            p.keep_trying(Instant::now() + patience);
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if !self.started {
            self.started = true;
            self.start(el);
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, ev: AppEvent) {
        match ev {
            AppEvent::Menu(id) => self.on_menu(el, id),
            AppEvent::HostChanged | AppEvent::Refresh => self.refresh(),
            AppEvent::AnywhereChanged => {
                // The host service reads the configuration when it starts.
                if self.host.take().is_some() {
                    self.start_host();
                }
                self.refresh();
            }
            AppEvent::ForgetHost(key) => {
                if let Err(e) = forget_host(&key) {
                    notify("Sard", &format!("Could not forget that computer: {e}"));
                }
                self.sessions.retain(|s| s.host_key() != key);
                self.refresh();
            }
            AppEvent::RemoveDevice(key) => {
                let r = match &self.host {
                    Some(h) => h.remove_device(&key),
                    None => TrustStore::load(&config::config_dir())
                        .and_then(|mut t| t.remove(&key))
                        .map(|_| ())
                        .map_err(Into::into),
                };
                if let Err(e) = r {
                    notify("Sard", &format!("Could not remove that device: {e}"));
                }
                self.refresh();
            }
            AppEvent::UpdateChecked { manual, result } => {
                self.update_busy = false;
                match result {
                    Ok(Some(u)) => {
                        info!("update available: Sard {}", u.version);
                        let skipped = self.settings.skip_version.as_deref() == Some(u.version.as_str());
                        // Asked for, or new and not skipped: offer it right away.
                        if manual || (!skipped && !self.offered.contains(&u.version)) {
                            self.offer_update(u.clone());
                        }
                        self.update = (manual || !skipped).then_some(u);
                    }
                    Ok(None) if manual => notify("Sard", &format!("Sard {} is up to date.", env!("CARGO_PKG_VERSION"))),
                    Ok(None) => {}
                    Err(e) if manual => {
                        warn!("update check failed: {e}");
                        notify("Sard update", &format!("Could not check for updates: {e}"))
                    }
                    Err(e) => warn!("update check failed: {e}"),
                }
                self.refresh();
            }
            AppEvent::UpdateChoice { version, choice } => {
                let current = self.update.as_ref().is_some_and(|u| u.version == version);
                match choice {
                    Some(0) if current => self.install_update(),
                    Some(2) => {
                        info!("skipping Sard {version}");
                        self.settings.skip_version = Some(version);
                        self.settings.save();
                        if current {
                            self.update = None;
                        }
                    }
                    _ => {}
                }
                self.refresh();
            }
            AppEvent::UpdateReconnect(choice) => {
                self.update_busy = false;
                match choice {
                    Some(0) | Some(2) => {
                        self.reconnect_after_update = choice == Some(0);
                        self.start_install();
                    }
                    _ => self.refresh(),
                }
            }
            AppEvent::UpdateInstalled(r) => {
                self.update_busy = false;
                self.update_installing = false;
                match r {
                    Ok(()) => {
                        info!("update installed; restarting");
                        if self.reconnect_after_update {
                            save_reconnect_list(self.sessions.iter().map(|s| s.target.as_str()));
                            if let Some(h) = &self.host {
                                h.announce_restart();
                            }
                        }
                        self.sessions.clear();
                        self.host = None;
                        self.tray = None;
                        crate::update::restart();
                    }
                    Err(e) => {
                        notify("Sard update", &format!("The update could not be installed: {e}"));
                        self.refresh();
                    }
                }
            }
            AppEvent::Paired(r) => {
                self.pairing_busy = false;
                match r {
                    Ok(Some(target)) => self.connect(el, target),
                    Ok(None) => self.refresh(),
                    Err(e) => {
                        notify("Pairing failed", &e);
                        self.refresh();
                    }
                }
            }
            AppEvent::Connected { id, label, result } => {
                // Not found: cancelled (its window was closed); the connection just drops.
                let Some(i) = self.connecting.iter().position(|p| p.id == id && !p.failed()) else { return };
                match result {
                    Ok(conn) => {
                        let p = self.connecting.remove(i);
                        let target = p.target.clone();
                        let opened = match p.into_viewer() {
                            Some(vw) => Session::start(
                                el,
                                vw,
                                conn,
                                label.clone(),
                                SessionOpts::defaults(),
                                self.proxy.clone(),
                                id,
                            ),
                            None => {
                                Session::open(el, conn, label.clone(), SessionOpts::defaults(), self.proxy.clone(), id)
                            }
                        };
                        match opened {
                            Ok(mut s) => {
                                s.target = target;
                                s.focus();
                                self.sessions.push(s);
                            }
                            Err(e) => notify("Sard", &format!("Cannot open a window for {label}: {e}")),
                        }
                    }
                    Err(e) if self.connecting[i].should_retry() => {
                        sard_core::debug!("could not reconnect to {label} yet: {e}");
                    }
                    Err(e) => {
                        info!("could not connect to {label}: {e}");
                        self.connecting[i].fail(&e);
                    }
                }
                self.refresh();
            }
            AppEvent::Session(sid, ev) => {
                let menu_change = matches!(
                    ev,
                    SessionEvent::Control(Control::Displays { .. } | Control::StreamConfig(_))
                        | SessionEvent::WifiStalls
                );
                let Some(s) = self.sessions.iter_mut().find(|s| s.id == sid) else { return };
                match s.on_event(el, ev) {
                    Outcome::Closed(r) => self.session_closed(el, sid, &r),
                    Outcome::Continue if menu_change => self.refresh(),
                    Outcome::Continue => {}
                }
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, wid: WindowId, event: WindowEvent) {
        if let Some(i) = self.connecting.iter().position(|p| p.window_id() == wid) {
            match self.connecting[i].window_event(&event) {
                Reply::Nothing => {}
                Reply::Retry => self.dial(i),
                Reply::Cancel => {
                    let p = self.connecting.remove(i);
                    info!("connecting to {}: cancelled", p.label);
                    self.refresh();
                }
            }
            return;
        }
        let Some(s) = self.sessions.iter_mut().find(|s| s.window_id() == wid) else { return };
        if let Outcome::Closed(r) = s.window_event(event) {
            let sid = s.id;
            self.session_closed(el, sid, &r);
        }
    }

    fn device_event(&mut self, _el: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        for s in &mut self.sessions {
            s.device_event(event.clone());
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        use winit::event_loop::ControlFlow;
        if !self.started {
            return;
        }
        match self.next_refresh {
            Some(t) if Instant::now() >= t => self.refresh(),
            _ => {}
        }
        if Instant::now() >= self.next_update_check {
            self.check_updates(false);
        }
        if self.next_permission_check.is_some_and(|t| Instant::now() >= t) {
            self.check_permissions();
        }
        if self.next_share_retry.is_some_and(|t| Instant::now() >= t) {
            self.next_share_retry = None;
            if self.settings.share && self.host.is_none() {
                self.start_host();
                self.refresh();
            }
        }
        let now = Instant::now();
        let due: Vec<usize> =
            (0..self.connecting.len()).filter(|&i| self.connecting[i].retry_at.is_some_and(|t| now >= t)).collect();
        for i in due {
            self.dial(i);
        }
        let mut wake = self.next_refresh.map_or(self.next_update_check, |t| t.min(self.next_update_check));
        let retries = self.connecting.iter().filter_map(|p| p.retry_at);
        for t in [self.next_permission_check, self.next_share_retry].into_iter().flatten().chain(retries) {
            wake = wake.min(t);
        }
        el.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

const RECONNECT_FILE: &str = "reconnect-after-update.txt";

/// Remember which hosts to reconnect to once the updated Sard starts.
fn save_reconnect_list<'a>(targets: impl Iterator<Item = &'a str>) {
    let list: Vec<&str> = targets.collect();
    if list.is_empty() {
        return;
    }
    if let Err(e) = std::fs::write(config::config_dir().join(RECONNECT_FILE), list.join("\n")) {
        warn!("could not save the hosts to reconnect to: {e}");
    }
}

/// The hosts saved by [`save_reconnect_list`], once (a list older than ten
/// minutes is from an update that didn't restart, and is dropped).
fn take_reconnect_list() -> Vec<String> {
    let path = config::config_dir().join(RECONNECT_FILE);
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < Duration::from_secs(600)));
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    if !fresh {
        return Vec::new();
    }
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}
