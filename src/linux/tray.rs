//! Tray icon: a StatusNotifierItem with a `com.canonical.dbusmenu` menu, served over D-Bus.
//! KDE, Cinnamon, XFCE, most bars and Ubuntu's GNOME show it; plain GNOME has no tray, and
//! there launching the app again opens settings.

use std::cell::Cell;

use gtk4::gio;
use gtk4::glib::{self, variant::ToVariant, Variant};

use super::{autostart, quit, settings, with_app, App};
use crate::anim::{self, ANIMATIONS};
use crate::theme::{self, THEMES};
use crate::ui::{self, Row};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const MENU_PATH: &str = "/MenuBar";

const ITEM_XML: &str = r#"<node><interface name="org.kde.StatusNotifierItem">
  <property name="Category" type="s" access="read"/>
  <property name="Id" type="s" access="read"/>
  <property name="Title" type="s" access="read"/>
  <property name="Status" type="s" access="read"/>
  <property name="IconName" type="s" access="read"/>
  <property name="IconPixmap" type="a(iiay)" access="read"/>
  <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
  <property name="ItemIsMenu" type="b" access="read"/>
  <property name="Menu" type="o" access="read"/>
  <method name="Activate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="SecondaryActivate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="ContextMenu"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="Scroll"><arg type="i" direction="in"/><arg type="s" direction="in"/></method>
  <signal name="NewIcon"/>
  <signal name="NewToolTip"/>
</interface></node>"#;

const MENU_XML: &str = r#"<node><interface name="com.canonical.dbusmenu">
  <property name="Version" type="u" access="read"/>
  <property name="TextDirection" type="s" access="read"/>
  <property name="Status" type="s" access="read"/>
  <property name="IconThemePath" type="as" access="read"/>
  <method name="GetLayout"><arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="as" direction="in"/><arg type="u" direction="out"/><arg type="(ia{sv}av)" direction="out"/></method>
  <method name="GetGroupProperties"><arg type="ai" direction="in"/><arg type="as" direction="in"/><arg type="a(ia{sv})" direction="out"/></method>
  <method name="GetProperty"><arg type="i" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
  <method name="Event"><arg type="i" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/><arg type="u" direction="in"/></method>
  <method name="EventGroup"><arg type="a(isvu)" direction="in"/><arg type="ai" direction="out"/></method>
  <method name="AboutToShow"><arg type="i" direction="in"/><arg type="b" direction="out"/></method>
  <method name="AboutToShowGroup"><arg type="ai" direction="in"/><arg type="ai" direction="out"/><arg type="ai" direction="out"/></method>
  <signal name="LayoutUpdated"><arg type="u"/><arg type="i"/></signal>
</interface></node>"#;

// Menu item ids; animations and themes add their index.
const SETTINGS: i32 = 1;
const ANIMATION: i32 = 2;
const THEME: i32 = 3;
const CLOCK: i32 = 4;
const LOGIN: i32 = 5;
const PAUSE: i32 = 6;
const QUIT: i32 = 7;
/// Separators and headings count up from here.
const PLAIN: i32 = 100;
const ANIMATIONS_AT: i32 = 1000;
const THEMES_AT: i32 = 2000;

thread_local! {
    /// Counts menu changes, so the desktop fetches it again.
    static REVISION: Cell<u32> = const { Cell::new(1) };
}

pub struct Tray {
    bus: gio::DBusConnection,
    tip: String,
    paused: bool,
}

/// One menu item and its submenu.
struct Item {
    id: i32,
    label: String,
    /// The check mark or radio dot, for items that have one.
    toggle: Option<(&'static str, bool)>,
    enabled: bool,
    children: Vec<Item>,
}

impl Item {
    fn new(id: i32, label: &str) -> Self {
        Self {
            id,
            // An underscore would mark a keyboard shortcut.
            label: label.replace('_', "__"),
            toggle: None,
            enabled: true,
            children: Vec::new(),
        }
    }

    fn toggle(id: i32, label: &str, kind: &'static str, on: bool) -> Self {
        Self {
            toggle: Some((kind, on)),
            ..Self::new(id, label)
        }
    }

    fn properties(&self) -> Variant {
        let d = glib::VariantDict::new(None);
        if self.label.is_empty() {
            d.insert("type", "separator");
        } else {
            d.insert("label", self.label.as_str());
            d.insert("enabled", self.enabled);
        }
        if let Some((kind, on)) = self.toggle {
            d.insert("toggle-type", kind);
            d.insert("toggle-state", i32::from(on));
        }
        if !self.children.is_empty() {
            d.insert("children-display", "submenu");
        }
        d.end()
    }

    /// `(ia{sv}av)`, `depth` levels down (-1 for all).
    fn layout(&self, depth: i32) -> Variant {
        let children = if depth == 0 { &[] } else { &self.children[..] };
        Variant::tuple_from_iter([
            self.id.to_variant(),
            self.properties(),
            Variant::array_from_iter::<Variant>(
                children
                    .iter()
                    .map(|c| Variant::from_variant(&c.layout(depth - 1))),
            ),
        ])
    }

    fn find(&self, id: i32) -> Option<&Item> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(id))
    }

    fn all<'a>(&'a self, out: &mut Vec<&'a Item>) {
        out.push(self);
        for c in &self.children {
            c.all(out);
        }
    }
}

/// `rows` as radio items under headings.
fn grouped(
    plain: &mut i32,
    rows: &[Row],
    at: i32,
    label: impl Fn(usize) -> &'static str,
    current: usize,
) -> Vec<Item> {
    let mut out = Vec::new();
    let mut next = || {
        *plain += 1;
        *plain
    };
    for (n, row) in rows.iter().enumerate() {
        match *row {
            Row::Heading(h) => {
                if n > 0 {
                    out.push(Item::new(next(), ""));
                }
                out.push(Item {
                    enabled: false,
                    ..Item::new(next(), h)
                });
            }
            Row::Item(i) => out.push(Item::toggle(at + i as i32, label(i), "radio", i == current)),
        }
    }
    out
}

/// The whole menu, with the current state.
fn menu(app: &App) -> Item {
    let anim = anim::index_of(&app.cfg.general.animation);
    let theme = theme::index_of(&app.cfg.theme.name);
    let mut plain = PLAIN;
    let animations = grouped(
        &mut plain,
        &ui::anim_rows(),
        ANIMATIONS_AT,
        |i| ANIMATIONS[i].1,
        anim,
    );
    let themes = grouped(
        &mut plain,
        &ui::theme_rows(),
        THEMES_AT,
        |i| THEMES[i].label,
        theme,
    );
    Item {
        children: vec![
            Item::new(SETTINGS, "Settings…"),
            Item::new(plain + 1, ""),
            Item {
                children: animations,
                ..Item::new(ANIMATION, "Animation")
            },
            Item {
                children: themes,
                ..Item::new(THEME, "Theme")
            },
            Item::toggle(CLOCK, "Show clock", "checkmark", app.cfg.general.clock),
            Item::new(plain + 2, ""),
            Item::toggle(LOGIN, "Start at login", "checkmark", autostart::enabled()),
            Item::new(PAUSE, if app.user_paused { "Resume" } else { "Pause" }),
            Item::new(QUIT, "Quit"),
        ],
        ..Item::new(0, "Glyphdrift")
    }
}

/// A menu item was clicked.
fn choose(id: i32) {
    match id {
        SETTINGS => settings::open(None),
        QUIT => quit(),
        _ => {
            with_app(|app| match id {
                CLOCK => {
                    let on = f32::from(u8::from(!app.cfg.general.clock));
                    app.tweak(ui::CLOCK, on, true);
                }
                LOGIN => {
                    if let Err(e) = autostart::set(!autostart::enabled()) {
                        log!("autostart: {e}");
                    }
                    app.saved();
                }
                PAUSE => app.toggle_pause(),
                id if id >= THEMES_AT => app.set_theme((id - THEMES_AT) as usize),
                id if id >= ANIMATIONS_AT => app.set_animation((id - ANIMATIONS_AT) as usize),
                _ => {}
            });
        }
    }
}

/// `a(iiay)`: the icon at common sizes, as big-endian ARGB. Greyer while paused.
fn pixmaps(paused: bool) -> Variant {
    // The green reads on light and dark panels, like the Windows icon.
    let rgb = if paused {
        (0x80, 0x80, 0x80)
    } else {
        (0x00, 0xff, 0x66)
    };
    [16usize, 22, 24, 32, 48]
        .iter()
        .map(|&n| {
            let argb: Vec<u8> = crate::icon::bgra(n, rgb)
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[3], p[2], p[1], p[0]])
                .collect();
            (n as i32, n as i32, argb)
        })
        .collect::<Vec<_>>()
        .to_variant()
}

fn item_property(name: &str) -> Variant {
    // Read from the app, as `Tray` lives there; the defaults show before it's up.
    let (tip, paused) = with_app(|app| {
        app.tray
            .as_ref()
            .map(|t| (t.tip.clone(), t.paused))
            .unwrap_or_default()
    })
    .unwrap_or_default();
    match name {
        "Category" => "ApplicationStatus".to_variant(),
        "Id" => "glyphdrift".to_variant(),
        "Title" => "Glyphdrift".to_variant(),
        "Status" => "Active".to_variant(),
        "IconPixmap" => pixmaps(paused),
        "ToolTip" => {
            let none: Vec<(i32, i32, Vec<u8>)> = Vec::new();
            ("", none, tip, "").to_variant()
        }
        "ItemIsMenu" => false.to_variant(),
        "Menu" => glib::variant::ObjectPath::try_from(MENU_PATH.to_string())
            .expect("a valid path")
            .to_variant(),
        _ => "".to_variant(),
    }
}

fn menu_call(method: &str, args: &Variant) -> Option<Variant> {
    let int = |i: usize| args.child_value(i).get::<i32>().unwrap_or(0);
    let root = || with_app(|app| menu(app));
    let revision = REVISION.get();
    Some(match method {
        "GetLayout" => {
            let root = root()?;
            let item = root.find(int(0))?;
            Variant::tuple_from_iter([revision.to_variant(), item.layout(int(1))])
        }
        "GetGroupProperties" => {
            let ids: Vec<i32> = args.child_value(0).get()?;
            let root = root()?;
            let mut all = Vec::new();
            root.all(&mut all);
            let kind = glib::VariantTy::new("(ia{sv})").ok()?;
            let found = all
                .iter()
                .filter(|i| ids.is_empty() || ids.contains(&i.id))
                .map(|i| Variant::tuple_from_iter([i.id.to_variant(), i.properties()]));
            Variant::tuple_from_iter([Variant::array_from_iter_with_type(kind, found)])
        }
        "GetProperty" => {
            let root = root()?;
            let properties = glib::VariantDict::new(Some(&root.find(int(0))?.properties()));
            let name: String = args.child_value(1).get()?;
            let value = properties.lookup_value(&name, None)?;
            Variant::tuple_from_iter([Variant::from_variant(&value)])
        }
        "Event" => {
            if args.child_value(1).str() == Some("clicked") {
                choose(int(0));
            }
            ().to_variant()
        }
        "EventGroup" => {
            for e in args.child_value(0).iter() {
                if e.child_value(1).str() == Some("clicked") {
                    choose(e.child_value(0).get().unwrap_or(0));
                }
            }
            (Vec::<i32>::new(),).to_variant()
        }
        "AboutToShow" => (false,).to_variant(),
        "AboutToShowGroup" => (Vec::<i32>::new(), Vec::<i32>::new()).to_variant(),
        _ => return None,
    })
}

impl Tray {
    pub fn new(bus: &gio::DBusConnection) -> Result<Self, String> {
        let e = |e: glib::Error| format!("{e}");
        let interface = |xml, name| {
            gio::DBusNodeInfo::for_xml(xml)
                .ok()
                .and_then(|n| n.lookup_interface(name))
                .ok_or("bad interface")
        };
        bus.register_object(ITEM_PATH, &interface(ITEM_XML, ITEM)?)
            .method_call(|_, _, _, _, method, _, invocation| {
                if method == "Activate" {
                    settings::open(None);
                }
                invocation.return_value(None);
            })
            .property(|_, _, _, _, name| item_property(name))
            .build()
            .map_err(e)?;
        bus.register_object(MENU_PATH, &interface(MENU_XML, MENU)?)
            .method_call(
                |_, _, _, _, method, args, invocation| match menu_call(method, &args) {
                    Some(v) => invocation.return_value(Some(&v)),
                    None => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.InvalidArgs",
                        "no such menu item",
                    ),
                },
            )
            .property(|_, _, _, _, name| match name {
                "Version" => 3u32.to_variant(),
                "TextDirection" => "ltr".to_variant(),
                "IconThemePath" => Vec::<String>::new().to_variant(),
                _ => "normal".to_variant(),
            })
            .build()
            .map_err(e)?;
        // Whenever a tray appears: at login it may start after us, and it can restart.
        gio::bus_watch_name_on_connection(
            bus,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            |bus, _, _| {
                let Some(name) = bus.unique_name() else {
                    return;
                };
                bus.call(
                    Some(WATCHER),
                    "/StatusNotifierWatcher",
                    WATCHER,
                    "RegisterStatusNotifierItem",
                    Some(&(name.as_str(),).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    -1,
                    gio::Cancellable::NONE,
                    |r| {
                        if let Err(e) = r {
                            log!("tray: {e}");
                        }
                    },
                );
            },
            |_, _| {},
        );
        Ok(Self {
            bus: bus.clone(),
            tip: String::new(),
            paused: false,
        })
    }

    fn emit(&self, path: &str, interface: &str, signal: &str, args: Option<&Variant>) {
        // Only fails once the bus is gone, and the tray with it.
        let _ = self.bus.emit_signal(None, path, interface, signal, args);
    }

    /// Update hover text and paused look. Runs every second, so only changes are announced.
    pub fn set(&mut self, tip: String, paused: bool) {
        if self.paused != paused {
            self.paused = paused;
            self.emit(ITEM_PATH, ITEM, "NewIcon", None);
        }
        if self.tip != tip {
            self.tip = tip; // names the animation, theme and pause, which the menu shows
            self.emit(ITEM_PATH, ITEM, "NewToolTip", None);
            self.menu_changed();
        }
    }

    /// Have the desktop fetch the menu again.
    pub fn menu_changed(&self) {
        REVISION.set(REVISION.get().wrapping_add(1));
        let args = (REVISION.get(), 0i32).to_variant();
        self.emit(MENU_PATH, MENU, "LayoutUpdated", Some(&args));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_layout_has_the_protocols_types() {
        let mut plain = PLAIN;
        let rows = grouped(
            &mut plain,
            &ui::theme_rows(),
            THEMES_AT,
            |i| THEMES[i].label,
            1,
        );
        assert_eq!(
            rows.iter()
                .filter(|i| i.toggle == Some(("radio", true)))
                .count(),
            1
        );
        let root = Item {
            children: rows,
            ..Item::new(0, "x")
        };
        assert_eq!(root.layout(-1).type_().as_str(), "(ia{sv}av)");
        assert_eq!(root.layout(0).child_value(2).n_children(), 0);
        assert!(root.find(THEMES_AT + 1).is_some());
        let mut all = Vec::new();
        root.all(&mut all);
        let mut ids: Vec<_> = all.iter().map(|i| i.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), all.len(), "menu ids repeat");
        assert_eq!(pixmaps(false).type_().as_str(), "a(iiay)");
    }
}
