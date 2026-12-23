//! Settings window: GTK 4 controls in the Bench design system (`bench`), laid out like the
//! Windows and macOS ones: the picks (animation, theme) on the left, the tuning on the
//! right. Changes apply live and are saved once a slider settles. GTK starts with the first
//! opening, so a wallpaper that's only running doesn't pay for it.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{self as gtk, gio, glib};

use super::{autostart, gnome, kde, quit, with_app, App, Host};
use crate::anim::{self, ANIMATIONS};
use crate::bench::{self, Look};
use crate::config::{Config, Rgb};
use crate::engine::{self, tweak_value};
use crate::theme::{self, THEMES};
use crate::ui::{self, Row, FRAME_RATES, SLIDERS};

/// How long a slider rests before its value is saved.
const SETTLE: Duration = Duration::from_millis(400);

/// Switches, as (tweak id or `LOGIN`, label, hint).
const LOGIN: usize = usize::MAX;
const TOGGLES: [(usize, &str, &str); 4] = [
    (ui::CLOCK, "Show clock", ""),
    (ui::PAUSE_FULLSCREEN, "Pause during fullscreen apps", ""),
    (
        ui::PAUSE_BATTERY,
        "Pause in power saver mode",
        "Pauses while the system's power saver profile is on.",
    ),
    (
        LOGIN,
        "Start at login",
        "Starts the wallpaper when you sign in.",
    ),
];

struct Slider {
    id: usize,
    scale: gtk::Scale,
    value: gtk::Label,
    row: gtk::Box,
}

struct Settings {
    window: gtk::Window,
    css: gtk::CssProvider,
    animations: gtk::ListBox,
    themes: gtk::ListBox,
    sliders: Vec<Slider>,
    fps: gtk::DropDown,
    switches: Vec<(usize, gtk::Switch, gtk::Box)>,
    styles: Vec<gtk::CheckButton>,
    appearances: Vec<gtk::CheckButton>,
    pause: gtk::Button,
}

thread_local! {
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
    /// Sliders moved but not saved yet, and the timer that will.
    static UNSAVED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static SAVE_TIMER: Cell<Option<glib::SourceId>> = const { Cell::new(None) };
}

/// The desktop's light or dark preference, from the settings portal.
fn system_dark() -> bool {
    let read = || {
        let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
        let reply = bus
            .call_sync(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.Settings",
                "Read",
                Some(&("org.freedesktop.appearance", "color-scheme").to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                1000,
                gio::Cancellable::NONE,
            )
            .ok()?;
        // `Read` wraps the value in a second variant.
        let mut v = reply.child_value(0);
        while v.is_type(glib::VariantTy::VARIANT) {
            v = v.as_variant()?;
        }
        v.get::<u32>()
    };
    read() == Some(1)
}

fn look_of(cfg: &Config) -> Look {
    let appearance = &cfg.settings.appearance;
    Look::new(
        &cfg.settings.style,
        appearance,
        appearance == "system" && system_dark(),
    )
}

fn hex(c: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

/// The stylesheet for a look, scoped to our window.
fn css(look: &Look) -> String {
    let (c, m) = (&look.colors, &look.size);
    let numbers = if m.mono_numbers {
        "font-family: monospace;"
    } else {
        "font-feature-settings: \"tnum\";"
    };
    let (thumb, track) = if m.round {
        ("50%", "999px")
    } else {
        ("2px", "2px")
    };
    format!(
        "
window.glyphdrift {{ background: {window}; color: {ink}; font-size: {body}px; }}
.glyphdrift headerbar {{ background: {chrome}; color: {ink}; box-shadow: none;
  border-bottom: 1px solid {border}; }}
.glyphdrift .footer {{ background: {chrome}; border-top: 1px solid {border}; padding: 12px 16px; }}
.glyphdrift .notice {{ background: {selected}; border: 1px solid {accent};
  border-radius: {radius}px; padding: 12px; }}
.glyphdrift .label {{ color: {muted}; font-size: {label}px; font-weight: 600;
  letter-spacing: {space}px; }}
.glyphdrift .value {{ color: {muted}; {numbers} }}
.glyphdrift .row {{ min-height: {row}px; }}
.glyphdrift scrolledwindow {{ background: {field}; border: 1px solid {control};
  border-radius: {radius}px; }}
.glyphdrift list {{ background: transparent; color: {ink}; }}
.glyphdrift list row {{ min-height: {row}px; padding: 0 8px; border-left: 3px solid transparent;
  color: {ink}; }}
.glyphdrift list row.heading {{ min-height: 24px; padding-top: 8px; }}
.glyphdrift list row:hover {{ background: {panel}; }}
.glyphdrift list row.heading:hover {{ background: transparent; }}
.glyphdrift list row:selected {{ background: {selected}; border-left-color: {accent};
  color: {ink}; }}
.glyphdrift button {{ background: {panel}; color: {ink}; border: 1px solid {control};
  border-radius: {radius}px; min-height: {ctl}px; padding: 0 12px; box-shadow: none;
  text-shadow: none; }}
.glyphdrift button:hover {{ background: {selected}; }}
.glyphdrift button.primary {{ background: {accent}; color: {on_accent}; border-color: {accent}; }}
.glyphdrift headerbar button {{ background: transparent; border: none; padding: 0; }}
.glyphdrift scale trough {{ background: {control}; min-height: 4px; border: none;
  border-radius: {track}; }}
.glyphdrift scale highlight {{ background: {accent}; min-height: 4px; border: none; margin: 0;
  border-radius: {track}; }}
.glyphdrift scale slider {{ background: {field}; border: 2px solid {accent}; min-width: 12px;
  min-height: 12px; margin: -6px; padding: 0; border-radius: {thumb}; box-shadow: none; }}
.glyphdrift switch {{ background: {field}; border: 1px solid {control};
  border-radius: {track}; }}
.glyphdrift switch:checked {{ background: {accent}; border-color: {accent}; }}
.glyphdrift switch slider {{ background: {control}; border: none; box-shadow: none;
  min-width: 16px; min-height: 16px; margin: 2px; padding: 0; border-radius: {thumb}; }}
.glyphdrift switch:checked slider {{ background: {on_accent}; }}
.glyphdrift radio {{ background: {field}; border: 1px solid {control};
  border-radius: {thumb}; color: {on_accent}; }}
.glyphdrift radio:checked {{ background: {accent}; border-color: {accent}; }}
.glyphdrift *:disabled {{ color: inherit; opacity: 1; }}
.glyphdrift .setting:disabled {{ opacity: 0.45; }}
.glyphdrift *:focus-visible {{ outline: 2px solid {accent}; outline-offset: 1px; }}
",
        window = hex(c.window),
        chrome = hex(c.chrome),
        panel = hex(c.panel),
        field = hex(c.field),
        selected = hex(c.selected),
        ink = hex(c.ink),
        muted = hex(c.ink_muted),
        border = hex(c.border),
        control = hex(c.border_control),
        accent = hex(c.accent),
        on_accent = hex(c.on_accent),
        body = m.body,
        label = m.label,
        space = m.label * m.label_track,
        row = m.row,
        ctl = m.ctl,
        radius = m.radius,
    )
}

/// Open the window, or bring it to the front. `token` is the launcher's activation token,
/// if any: Wayland compositors only give focus to windows that have one.
pub fn open(token: Option<&str>) {
    let present = |w: &gtk::Window| {
        if let Some(t) = token.filter(|t| !t.is_empty()) {
            w.set_startup_id(t);
        }
        w.present();
    };
    let shown = SETTINGS.with_borrow(|s| s.as_ref().inspect(|s| present(&s.window)).is_some());
    if shown {
        return;
    }
    if !gtk::is_initialized() {
        glib::set_prgname(Some("glyphdrift")); // the app id, for the dock's icon
        if let Err(e) = gtk::init() {
            log!("settings: {e}");
            return;
        }
        with_app(|app| {
            if let Host::X11(x) = &app.host {
                x.catch_errors(); // GTK replaced the handler
            }
        });
    }
    let settings = build();
    let window = settings.window.clone();
    SETTINGS.set(Some(settings));
    with_app(|app| {
        restyle(app);
        refresh(app);
    });
    present(&window);
    // Once the lists have their sizes.
    glib::timeout_add_local_once(Duration::from_millis(50), || {
        SETTINGS.with_borrow(|s| {
            if let Some(s) = s {
                reveal(&s.animations);
                reveal(&s.themes);
            }
        });
    });
}

/// The style or appearance changed.
pub fn restyle(app: &App) {
    let look = look_of(&app.cfg);
    SETTINGS.with_borrow(|s| {
        if let Some(s) = s {
            s.css.load_from_data(&css(&look));
        }
    });
}

/// Show the current settings, if open. Runs inside `with_app`, so the controls' own signals
/// find the app busy and do nothing.
pub fn refresh(app: &App) {
    SETTINGS.with_borrow(|s| {
        if let Some(s) = s {
            show(s, app);
        }
    });
}

/// Scroll a list so its selected row is in the middle.
fn reveal(list: &gtk::ListBox) {
    let scroll = list
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>();
    let bounds = list.selected_row().and_then(|r| r.compute_bounds(list));
    if let (Some(scroll), Some(b)) = (scroll, bounds) {
        let a = scroll.vadjustment();
        let middle = (b.y() + b.height() / 2.0) as f64;
        a.set_value(middle - a.page_size() / 2.0); // clamped to the list
    }
}

fn select(list: &gtk::ListBox, rows: &[Row], item: usize) {
    let row = list.row_at_index(ui::row_of(rows, item) as i32);
    if list.selected_row() != row {
        list.select_row(row.as_ref());
    }
}

fn show(s: &Settings, app: &App) {
    let cfg = &app.cfg;
    let anim = anim::index_of(&cfg.general.animation);
    select(&s.animations, &ui::anim_rows(), anim);
    select(
        &s.themes,
        &ui::theme_rows(),
        theme::index_of(&cfg.theme.name),
    );
    let (object_scale, clock) = ui::applies(anim);
    for x in &s.sliders {
        let v = tweak_value(cfg, x.id);
        if ui::slider_pos(v) != x.scale.value().round() as i32 {
            x.scale.set_value(ui::slider_pos(v) as f64);
        }
        // Grey out the controls that do nothing for this animation.
        let on = x.id != ui::OBJECT_SCALE || object_scale;
        x.row.set_sensitive(on);
        x.value.set_text(&if on {
            ui::value_label(x.id, v)
        } else {
            "Loops only".into()
        });
    }
    s.fps
        .set_selected(ui::frame_rate_index(tweak_value(cfg, ui::FPS)) as u32);
    for (id, switch, row) in &s.switches {
        switch.set_active(match *id {
            LOGIN => autostart::enabled(),
            id => tweak_value(cfg, id) != 0.0,
        });
        row.set_sensitive(*id != ui::CLOCK || clock);
    }
    for (id, choices) in [(ui::STYLE, &s.styles), (ui::APPEARANCE, &s.appearances)] {
        if let Some(b) = choices.get(tweak_value(cfg, id) as usize) {
            b.set_active(true);
        }
    }
    s.pause
        .set_label(if app.user_paused { "Resume" } else { "Pause" });
}

/// Save the sliders that moved.
pub fn save_pending() {
    if let Some(t) = SAVE_TIMER.take() {
        t.remove();
    }
    save_unsaved();
}

fn save_unsaved() {
    let ids = UNSAVED.take();
    if !ids.is_empty() {
        with_app(|app| {
            engine::save_tweaks(&app.cfg, &ids);
            app.saved();
        });
    }
}

/// A slider moved: apply live, save once it settles.
fn slider_changed(id: usize, value: f32, label: &gtk::Label) {
    // None while `show` sets it.
    if with_app(|app| app.tweak(id, value, false)).is_none() {
        return;
    }
    label.set_text(&ui::value_label(id, value));
    UNSAVED.with_borrow_mut(|u| {
        if !u.contains(&id) {
            u.push(id);
        }
    });
    if let Some(t) = SAVE_TIMER.take() {
        t.remove();
    }
    SAVE_TIMER.set(Some(glib::timeout_add_local_once(SETTLE, || {
        SAVE_TIMER.set(None);
        save_unsaved();
    })));
}

fn column(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn text(s: &str) -> gtk::Label {
    gtk::Label::builder().label(s).xalign(0.0).build()
}

fn heading(s: &str) -> gtk::Label {
    let l = text(&bench::label(s));
    l.add_css_class("label");
    l
}

/// A row with a name on the left.
fn named(name: &str, hint: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.add_css_class("row");
    if !hint.is_empty() {
        row.set_tooltip_text(Some(hint));
    }
    let l = text(name);
    l.set_hexpand(true);
    row.append(&l);
    row
}

/// Tell screen readers that `row`'s label (its first child) names `control`.
fn names(row: &gtk::Box, control: &impl IsA<gtk::Widget>) {
    if let Some(l) = row.first_child().and_downcast::<gtk::Label>() {
        l.set_mnemonic_widget(Some(control));
    }
}

/// A theme's background and gradient, as a small swatch.
fn swatch(i: usize) -> gtk::DrawingArea {
    let t = &THEMES[i];
    let area = gtk::DrawingArea::builder()
        .content_width(56)
        .content_height(14)
        .valign(gtk::Align::Center)
        .build();
    area.set_draw_func(move |_, cr, w, h| {
        let colors = [t.bg, t.cool[0], t.cool[1], t.cool[2]];
        let step = w as f64 / colors.len() as f64;
        for (k, c) in colors.iter().enumerate() {
            let f = |v: u8| v as f64 / 255.0;
            cr.set_source_rgb(f(c.0), f(c.1), f(c.2));
            cr.rectangle(k as f64 * step, 0.0, step, h as f64);
            // Only fails on a broken surface, which shows nothing anyway.
            let _ = cr.fill();
        }
    });
    area
}

/// A list of `rows` under their headings, calling `pick` with the chosen index.
fn list(
    rows: Vec<Row>,
    label: impl Fn(usize) -> &'static str,
    extra: impl Fn(usize) -> Option<gtk::DrawingArea>,
    pick: impl Fn(&mut App, usize) + 'static,
) -> (gtk::ListBox, gtk::ScrolledWindow) {
    let list = gtk::ListBox::new();
    for row in &rows {
        let r = gtk::ListBoxRow::new();
        match *row {
            Row::Heading(h) => {
                r.set_child(Some(&heading(h)));
                r.set_selectable(false);
                r.set_activatable(false);
                r.set_focusable(false);
                r.add_css_class("heading");
            }
            Row::Item(i) => {
                let line = named(label(i), "");
                if let Some(x) = extra(i) {
                    line.append(&x);
                }
                r.set_child(Some(&line));
            }
        }
        list.append(&r);
    }
    list.connect_row_selected(move |_, row| {
        let picked = row.and_then(|r| rows.get(r.index() as usize));
        if let Some(&Row::Item(i)) = picked {
            with_app(|app| pick(app, i));
        }
    });
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .min_content_height(150)
        .child(&list)
        .build();
    (list, scroll)
}

fn slider((id, name, min, max, _): (usize, &str, i32, i32, f32)) -> Slider {
    let row = column(0);
    row.add_css_class("setting");
    row.set_tooltip_text(Some(ui::hint(id)));
    let top = named(name, "");
    let value = text("");
    value.add_css_class("value");
    top.append(&value);
    row.append(&top);
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min as f64, max as f64, 1.0);
    scale.set_draw_value(false);
    names(&top, &scale);
    let label = value.clone();
    scale.connect_value_changed(move |s| {
        slider_changed(id, ui::slider_value(s.value().round() as i32), &label);
    });
    row.append(&scale);
    Slider {
        id,
        scale,
        value,
        row,
    }
}

/// Radio buttons in a row, setting `id` to the chosen index.
fn choices(id: usize, name: &str, labels: &[&str]) -> (gtk::Box, Vec<gtk::CheckButton>) {
    let row = named(name, ui::hint(id));
    let mut buttons: Vec<gtk::CheckButton> = Vec::new();
    for (i, label) in labels.iter().enumerate() {
        let b = gtk::CheckButton::with_label(label);
        b.set_group(buttons.first());
        b.connect_toggled(move |b| {
            if b.is_active() {
                with_app(|app| app.tweak(id, i as f32, true));
            }
        });
        row.append(&b);
        buttons.push(b);
    }
    (row, buttons)
}

/// What the desktop needs from the user to show the wallpaper properly.
struct Helper {
    status: gnome::Status,
    missing: &'static str,
    unsupported: &'static str,
    login: &'static str,
    button: &'static str,
    install: fn() -> Result<(), String>,
}

const GNOME: Helper = Helper {
    status: gnome::Status::Fine,
    missing: "GNOME needs a small extension to keep the wallpaper below your desktop icons and \
              pause it during fullscreen apps.",
    unsupported: "This version of GNOME is too old for the extension that keeps the wallpaper \
                  below your desktop icons, so it may cover them. GNOME 45 or newer is needed.",
    login: "Log out and back in to finish: GNOME only picks up new extensions at login.",
    button: "Install extension",
    install: gnome::install,
};

const PLASMA: Helper = Helper {
    status: gnome::Status::Fine,
    missing: "Plasma's own wallpaper is covering Glyphdrift. Replace it with a transparent one \
              to see Glyphdrift behind your desktop icons.",
    unsupported: "This version of Plasma is too old to show Glyphdrift behind your desktop \
                  icons. Plasma 6 or newer is needed.",
    login: "Log out and back in to finish: Plasma only turns transparent when it starts.",
    button: "Replace wallpaper",
    install: kde::install,
};

/// A bar saying what's missing, with a button that installs it.
fn notice(restore: &gtk::Button) -> Option<gtk::Box> {
    let helper = [(GNOME, gnome::status()), (PLASMA, kde::status())]
        .into_iter()
        .find(|(_, status)| *status != gnome::Status::Fine)
        .map(|(helper, status)| Helper { status, ..helper })?;
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    bar.add_css_class("notice");
    let message = text(match helper.status {
        gnome::Status::NeedsLogin => helper.login,
        gnome::Status::Unsupported => helper.unsupported,
        _ => helper.missing,
    });
    message.set_wrap(true);
    message.set_hexpand(true);
    bar.append(&message);
    if helper.status == gnome::Status::Missing {
        let b = gtk::Button::with_label(helper.button);
        b.set_valign(gtk::Align::Center);
        b.add_css_class("primary");
        let restore = restore.clone();
        b.connect_clicked(move |b| match (helper.install)() {
            Ok(()) => {
                restore.set_visible(kde::in_use());
                message.set_text(helper.login);
                b.set_visible(false);
            }
            Err(e) => {
                log!("{}: {e}", helper.button);
                message.set_text(&format!("That didn't work: {e}"));
            }
        });
        bar.append(&b);
    }
    Some(bar)
}

fn build() -> Settings {
    let left = column(8);
    let (animations, scroll) = list(
        ui::anim_rows(),
        |i| ANIMATIONS[i].1,
        |_| None,
        |app, i| {
            if anim::index_of(&app.cfg.general.animation) != i {
                app.set_animation(i);
            }
        },
    );
    left.append(&heading("Animation"));
    left.append(&scroll);
    let (themes, scroll) = list(
        ui::theme_rows(),
        |i| THEMES[i].label,
        |i| Some(swatch(i)),
        |app, i| {
            if theme::index_of(&app.cfg.theme.name) != i {
                app.set_theme(i);
            }
        },
    );
    left.append(&heading("Theme"));
    left.append(&scroll);

    let right = column(8);
    right.append(&heading("Motion and size"));
    let sliders: Vec<Slider> = SLIDERS.into_iter().map(slider).collect();
    for s in &sliders {
        right.append(&s.row);
    }
    let fps = gtk::DropDown::from_strings(&FRAME_RATES.map(|r| r.1));
    fps.set_valign(gtk::Align::Center);
    fps.connect_selected_notify(|d| {
        if let Some(&(rate, _)) = FRAME_RATES.get(d.selected() as usize) {
            with_app(|app| app.tweak(ui::FPS, rate, true));
        }
    });
    let row = named("Frame rate", ui::hint(ui::FPS));
    names(&row, &fps);
    row.append(&fps);
    right.append(&row);

    right.append(&heading("Behavior"));
    let mut switches = Vec::new();
    for (id, name, hint) in TOGGLES {
        let row = named(name, if hint.is_empty() { ui::hint(id) } else { hint });
        row.add_css_class("setting");
        let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
        names(&row, &switch);
        switch.connect_active_notify(move |s| {
            let on = s.is_active();
            with_app(|app| {
                if id != LOGIN {
                    app.tweak(id, f32::from(u8::from(on)), true);
                    return;
                }
                if let Err(e) = autostart::set(on) {
                    log!("autostart: {e}");
                }
                app.saved();
            });
        });
        row.append(&switch);
        right.append(&row);
        switches.push((id, switch, row));
    }

    right.append(&heading("This window"));
    let (row, styles) = choices(ui::STYLE, "Style", &ui::STYLES);
    right.append(&row);
    let (row, appearances) = choices(ui::APPEARANCE, "Appearance", &ui::APPEARANCES);
    right.append(&row);

    let columns = gtk::Box::new(gtk::Orientation::Horizontal, 24);
    columns.set_homogeneous(true);
    columns.append(&left);
    columns.append(&right);
    columns.set_vexpand(true);
    let content = column(16);
    for set in [
        gtk::Box::set_margin_top,
        gtk::Box::set_margin_bottom,
        gtk::Box::set_margin_start,
        gtk::Box::set_margin_end,
    ] {
        set(&content, 16);
    }
    let restore = gtk::Button::with_label("Restore Plasma wallpaper");
    restore.set_visible(kde::in_use());
    restore.connect_clicked(|b| match kde::restore() {
        Ok(()) => b.set_visible(false),
        Err(e) => log!("Restore Plasma wallpaper: {e}"),
    });
    if let Some(n) = notice(&restore) {
        content.append(&n);
    }
    content.append(&columns);

    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("footer");
    let reset = gtk::Button::with_label("Reset to defaults");
    reset.connect_clicked(|_| {
        UNSAVED.take();
        with_app(App::reset);
    });
    footer.append(&reset);
    footer.append(&restore);
    let gap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    gap.set_hexpand(true);
    footer.append(&gap);
    // Here too, for desktops without a tray.
    let pause = gtk::Button::with_label("Pause");
    pause.connect_clicked(|_| {
        with_app(App::toggle_pause);
    });
    footer.append(&pause);
    let quit_button = gtk::Button::with_label("Quit Glyphdrift");
    quit_button.connect_clicked(|_| quit());
    footer.append(&quit_button);

    let page = column(0);
    page.append(&content);
    page.append(&footer);
    let window = gtk::Window::builder()
        .title("Glyphdrift")
        .icon_name("glyphdrift")
        .default_width(820)
        .child(&page)
        .build();
    window.set_titlebar(Some(&gtk::HeaderBar::new()));
    window.add_css_class("glyphdrift");

    let css = gtk::CssProvider::new();
    let display = gtk::prelude::WidgetExt::display(&window);
    // Above the theme and the user's own GTK stylesheet: every color comes from the look.
    let priority = gtk::STYLE_PROVIDER_PRIORITY_USER + 1;
    gtk::style_context_add_provider_for_display(&display, &css, priority);

    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(|k, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            if let Some(w) = k.widget().and_downcast::<gtk::Window>() {
                w.close();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);
    let provider = css.clone();
    window.connect_close_request(move |w| {
        save_pending();
        let display = gtk::prelude::WidgetExt::display(w);
        gtk::style_context_remove_provider_for_display(&display, &provider);
        SETTINGS.take();
        glib::Propagation::Proceed
    });

    Settings {
        window,
        css,
        animations,
        themes,
        sliders,
        fps,
        switches,
        styles,
        appearances,
        pause,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stylesheet_fills_every_placeholder() {
        for style in bench::STYLE_NAMES {
            let sheet = css(&Look::new(style, "dark", true));
            assert!(!sheet.contains("{{") && !sheet.contains("}}"));
            assert_eq!(sheet.matches('{').count(), sheet.matches('}').count());
        }
    }
}
