//! The GNOME Shell extension (`linux/gnome-extension`). GNOME has no wallpaper protocol, and
//! Ubuntu's desktop icons put themselves below every other window, so without the extension
//! the wallpaper hides them. It also reports fullscreen apps, which X11 can't see there.
//! Only installed when the user asks, from the settings window.

use std::path::PathBuf;

use gtk4::gio::{self, prelude::*};
use gtk4::glib::{self, variant::ToVariant};

pub const UUID: &str = "glyphdrift@sectr99.com";
const FILES: [(&str, &str); 2] = [
    (
        "metadata.json",
        include_str!("../../linux/gnome-extension/metadata.json"),
    ),
    (
        "extension.js",
        include_str!("../../linux/gnome-extension/extension.js"),
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not GNOME, or the extension is running.
    Fine,
    /// Installed and turned on, but GNOME only finds new extensions at login.
    NeedsLogin,
    Missing,
    /// GNOME is too old for it.
    Unsupported,
}

/// The first GNOME with the module format the extension uses.
const OLDEST: u32 = 45;

pub fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| {
        d.split(':')
            .any(|d| d.eq_ignore_ascii_case("gnome") || d.eq_ignore_ascii_case("ubuntu"))
    })
}

fn user_dir() -> PathBuf {
    glib::user_data_dir()
        .join("gnome-shell/extensions")
        .join(UUID)
}

/// Whether the package or an earlier run put it on disk.
fn installed() -> bool {
    user_dir().join("extension.js").exists()
        || glib::system_data_dirs()
            .iter()
            .any(|d| d.join("gnome-shell/extensions").join(UUID).exists())
}

fn shell_settings() -> Option<gio::Settings> {
    // Creating settings for a schema that isn't installed aborts.
    gio::SettingsSchemaSource::default()?.lookup("org.gnome.shell", true)?;
    Some(gio::Settings::new("org.gnome.shell"))
}

/// Whether GNOME is running the extension.
fn running() -> bool {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return false;
    };
    let Ok(reply) = bus.call_sync(
        Some("org.gnome.Shell.Extensions"),
        "/org/gnome/Shell/Extensions",
        "org.gnome.Shell.Extensions",
        "GetExtensionInfo",
        Some(&(UUID,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    ) else {
        return false;
    };
    // An unknown extension gives an empty dictionary; state 1 is active.
    glib::VariantDict::new(Some(&reply.child_value(0)))
        .lookup::<f64>("state")
        .ok()
        .flatten()
        == Some(1.0)
}

/// GNOME Shell's major version.
fn version() -> Option<u32> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    let reply = bus
        .call_sync(
            Some("org.gnome.Shell"),
            "/org/gnome/Shell",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.gnome.Shell", "ShellVersion").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        )
        .ok()?;
    major(reply.child_value(0).as_variant()?.str()?)
}

fn major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

pub fn status() -> Status {
    if !is_gnome() || running() {
        return Status::Fine;
    }
    if version().is_some_and(|v| v < OLDEST) {
        return Status::Unsupported;
    }
    let on = shell_settings().is_some_and(|s| {
        s.strv("enabled-extensions")
            .iter()
            .any(|e| e.as_str() == UUID)
    });
    if on && installed() {
        Status::NeedsLogin
    } else {
        Status::Missing
    }
}

/// Install for this user (unless the package did) and turn it on.
pub fn install() -> Result<(), String> {
    if !installed() {
        write_files()?;
    }
    let settings = shell_settings().ok_or("GNOME Shell's settings are missing")?;
    let mut on: Vec<String> = settings
        .strv("enabled-extensions")
        .iter()
        .map(|s| s.to_string())
        .collect();
    if !on.iter().any(|e| e == UUID) {
        on.push(UUID.into());
        settings
            .set_strv("enabled-extensions", on)
            .map_err(|e| format!("{e}"))?;
        gio::Settings::sync();
    }
    Ok(())
}

fn write_files() -> Result<(), String> {
    let dir = user_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (name, text) in FILES {
        std::fs::write(dir.join(name), text).map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

/// Bring a copy we installed for this user up to date; it loads at the next login.
pub fn update() {
    let path = user_dir().join("extension.js");
    if std::fs::read_to_string(&path).is_ok_and(|have| have != FILES[1].1) {
        if let Err(e) = write_files() {
            log!("GNOME extension: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_matches_what_the_app_expects() {
        assert_eq!((major("50.1"), major("42.9")), (Some(50), Some(42)));
        assert_eq!(major("rc"), None);
        let metadata = FILES[0].1;
        assert!(metadata.contains(&format!("\"{UUID}\"")));
        assert!(metadata.contains(&format!("\"shell-version\": [\"{OLDEST}\"")));
        assert!(FILES[1].1.contains(super::super::BUS_NAME));
    }
}
