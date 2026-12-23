//! Reasons to pause, read from D-Bus properties that GIO keeps current: a locked session
//! (logind), displays off (GNOME) and the power saver profile. A missing service just
//! never pauses.

use gtk4::gio::{self, prelude::*};
use gtk4::glib::{self, variant::ToVariant};

pub struct Power {
    session: Option<gio::DBusProxy>,
    displays: Option<gio::DBusProxy>,
    profiles: Option<gio::DBusProxy>,
}

fn proxy(bus: gio::BusType, name: &str, path: &str, interface: &str) -> Option<gio::DBusProxy> {
    gio::DBusProxy::for_bus_sync(
        bus,
        gio::DBusProxyFlags::DO_NOT_AUTO_START | gio::DBusProxyFlags::DO_NOT_CONNECT_SIGNALS,
        None,
        name,
        path,
        interface,
        gio::Cancellable::NONE,
    )
    .ok()
}

/// This login session's object; property changes are only announced there, not on "auto".
fn session() -> Option<gio::DBusProxy> {
    const NAME: &str = "org.freedesktop.login1";
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()?;
    let reply = bus
        .call_sync(
            Some(NAME),
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "GetSession",
            Some(&("auto",).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        )
        .ok()?;
    let path = reply.child_value(0);
    proxy(
        gio::BusType::System,
        NAME,
        path.str()?,
        "org.freedesktop.login1.Session",
    )
}

impl Power {
    pub fn new() -> Self {
        Self {
            session: session(),
            displays: proxy(
                gio::BusType::Session,
                "org.gnome.Mutter.DisplayConfig",
                "/org/gnome/Mutter/DisplayConfig",
                "org.gnome.Mutter.DisplayConfig",
            ),
            profiles: proxy(
                gio::BusType::System,
                "net.hadess.PowerProfiles",
                "/net/hadess/PowerProfiles",
                "net.hadess.PowerProfiles",
            ),
        }
    }

    /// Why the wallpaper can't be seen, if it can't: always worth pausing for.
    pub fn hidden(&self) -> Option<&'static str> {
        if get::<bool>(&self.session, "LockedHint") == Some(true) {
            Some("the screen is locked")
        } else if get::<i32>(&self.displays, "PowerSaveMode").is_some_and(|m| m > 0) {
            Some("the display is off")
        } else {
            None
        }
    }

    pub fn saver_on(&self) -> bool {
        get::<String>(&self.profiles, "ActiveProfile").is_some_and(|p| p == "power-saver")
    }
}

fn get<T: glib::variant::FromVariant>(p: &Option<gio::DBusProxy>, property: &str) -> Option<T> {
    p.as_ref()?.cached_property(property)?.get()
}
