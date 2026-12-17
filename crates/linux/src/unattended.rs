//! Hosting when nobody is at the screen: whether it is locked, KDE's
//! pre-authorization for remote desktop (no share dialog at all), and keeping
//! the display awake while someone is connected.

use crate::dbus::{Connection, Value};
use sard_core::debug;

const PS_DEST: &str = "org.freedesktop.impl.portal.PermissionStore";
const PS_PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
const PS_IFACE: &str = "org.freedesktop.impl.portal.PermissionStore";
/// xdg-desktop-portal-kde skips its dialog for app ids holding "yes" here.
const TABLE: &str = "kde-authorized";
const ID: &str = "remote-desktop";
/// The app ids the portal gives Sard: "sard" when started from its desktop
/// file, "" (KDE's entry for unidentified host apps) when started otherwise,
/// e.g. by the login autostart service.
const APP_IDS: [&str; 2] = ["sard", ""];

const SS_DEST: &str = "org.freedesktop.ScreenSaver";
const SS_PATH: &str = "/org/freedesktop/ScreenSaver";
const SS_IFACE: &str = "org.freedesktop.ScreenSaver";

/// Whether this desktop can pre-authorize Sard (KDE Plasma on Wayland).
pub fn can_preauthorize() -> bool {
    crate::shell::kde() && !crate::x11::is_x11_session()
}

/// Whether KDE lets Sard start remote desktop sessions without asking.
pub fn preauthorized() -> bool {
    let Ok(conn) = Connection::session() else { return false };
    let Ok(reply) = conn.call(PS_DEST, PS_PATH, PS_IFACE, "Lookup", &[s(TABLE), s(ID)]) else {
        return false; // no such entry yet
    };
    let Some(perms) = reply.body.first() else { return false };
    let granted = |app: &str| {
        perms.items().iter().any(|e| match e {
            Value::DictEntry(k, v) => k.as_str() == Some(app) && v.items().iter().any(|p| p.as_str() == Some("yes")),
            _ => false,
        })
    };
    APP_IDS.iter().all(|a| granted(a))
}

/// Turn KDE's pre-authorization for Sard on or off.
pub fn set_preauthorized(on: bool) -> Result<(), String> {
    let conn = Connection::session()?;
    for app in APP_IDS {
        if on {
            let yes = Value::Array("s".into(), vec![s("yes")]);
            let args = [s(TABLE), Value::Bool(true), s(ID), s(app), yes];
            conn.call(PS_DEST, PS_PATH, PS_IFACE, "SetPermission", &args)?;
        } else {
            // Fails when the entry is already gone; that's the goal anyway.
            let _ = conn.call(PS_DEST, PS_PATH, PS_IFACE, "DeletePermission", &[s(TABLE), s(ID), s(app)]);
        }
    }
    Ok(())
}

/// Whether the screen is locked (false when the desktop can't say).
pub fn screen_locked() -> bool {
    let Ok(conn) = Connection::session() else { return false };
    conn.call(SS_DEST, SS_PATH, SS_IFACE, "GetActive", &[])
        .ok()
        .and_then(|r| r.body.first().cloned())
        .is_some_and(|v| v == Value::Bool(true))
}

/// Keeps the screen from blanking or locking while held (the desktop drops
/// the inhibition when this connection closes, so a crash can't leave it on).
pub struct KeepAwake {
    conn: Connection,
    cookie: u32,
}

impl KeepAwake {
    pub fn start() -> Option<KeepAwake> {
        let conn = Connection::session().ok()?;
        let args = [s("Sard"), s("Someone is connected with Sard")];
        match conn.call(SS_DEST, SS_PATH, SS_IFACE, "Inhibit", &args) {
            Ok(r) => {
                let cookie = r.body.first().and_then(Value::as_u32)?;
                debug!("screen saver inhibited (cookie {cookie})");
                Some(KeepAwake { conn, cookie })
            }
            Err(e) => {
                debug!("could not inhibit the screen saver: {e}");
                None
            }
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        let _ = self.conn.call(SS_DEST, SS_PATH, SS_IFACE, "UnInhibit", &[Value::U32(self.cookie)]);
    }
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a desktop session with a portal permission store; leaves the
    /// setting as it found it.
    #[test]
    #[ignore]
    fn preauthorization_round_trip() {
        let before = preauthorized();
        set_preauthorized(true).unwrap();
        assert!(preauthorized());
        set_preauthorized(false).unwrap();
        assert!(!preauthorized());
        set_preauthorized(before).unwrap();
        assert_eq!(preauthorized(), before);
        println!("locked: {}", screen_locked());
        let awake = KeepAwake::start().expect("inhibit");
        println!("inhibit cookie {}", awake.cookie);
    }
}
