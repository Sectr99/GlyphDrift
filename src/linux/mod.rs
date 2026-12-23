//! Linux host: wallpaper windows (X11 or `wlr-layer-shell`), frame loop, tray icon, settings
//! window and lifecycle. Everything runs on GLib's main loop on the main thread; state lives
//! in `APP`, reached from callbacks through `with_app`. GTK itself only starts when the
//! settings window opens.

mod autostart;
mod gnome;
mod kde;
mod layer;
mod power;
mod render;
mod settings;
mod tray;
mod x11;

use std::cell::RefCell;
use std::ffi::c_void;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gtk4::gio;
use gtk4::glib::{self, variant::ToVariant};
use khronos_egl as egl;

use crate::anim::{self, Animation};
use crate::config::{self, Config};
use crate::engine::{self, save};
use crate::grid::Grid;
use crate::shape::Shape;
use crate::theme::{self, THEMES};
use crate::ui;
use render::{Gl, Renderer};

const PAUSED_INTERVAL: Duration = Duration::from_secs(1);
/// The bus name, and the interface a second launch and the GNOME extension and
/// KWin script call.
const BUS_NAME: &str = "com.sectr99.Glyphdrift";
const BUS_PATH: &str = "/com/sectr99/Glyphdrift";
const BUS_INTERFACE: &str = r#"<node><interface name="com.sectr99.Glyphdrift">
  <method name="OpenSettings"><arg type="s" direction="in"/></method>
  <method name="TogglePause"/>
  <method name="Quit"/>
  <method name="SetFullscreen"><arg type="b" direction="in"/></method>
</interface></node>"#;

const USAGE: &str = "\
Usage: glyphdrift [option]

With no option, starts the wallpaper, or opens its settings if it's already running.

  --background  start without opening settings, even if already running
  --pause       pause or resume the running wallpaper
  --quit        quit the running wallpaper
  --restore     put back the Plasma wallpaper that Glyphdrift replaced
  --version     print the version
  --help        print this help

GLYPHDRIFT_BACKEND=x11 or =wayland picks how the wallpaper is shown.";

/// A native wallpaper window, one per screen.
struct Window {
    /// What EGL draws into: an X11 window or a `wl_egl_window`.
    native: *mut c_void,
    /// In points.
    size: (f64, f64),
    /// Pixels per point.
    scale: f64,
}

/// How the wallpaper gets on the desktop.
enum Host {
    X11(Box<x11::X11>),
    Layer(layer::Layer),
}

/// What windows were made for; a difference means making them again.
#[derive(PartialEq)]
enum Screens {
    X11(Vec<(i32, i32, i32, i32)>),
    Layer(Vec<layer::Shape>),
}

impl Host {
    /// Layer shell where the compositor has it, else X11 (XWayland on GNOME).
    fn open() -> Result<Self, String> {
        let want = std::env::var("GLYPHDRIFT_BACKEND").unwrap_or_default();
        let wayland = match want.as_str() {
            "x11" => Err("not tried".to_string()),
            _ => layer::Layer::open(),
        };
        match wayland {
            Ok(l) => Ok(Host::Layer(l)),
            Err(e) if want == "wayland" => Err(e),
            Err(w) => x11::X11::open()
                .map(|x| Host::X11(Box::new(x)))
                .map_err(|x| format!("No way to show a wallpaper here.\n{w}\n{x}")),
        }
    }

    fn gl(&self) -> Result<Gl, String> {
        let (platform, display) = match self {
            Host::X11(x) => (render::PLATFORM_X11, x.display()),
            Host::Layer(l) => (render::PLATFORM_WAYLAND, l.display()),
        };
        // SAFETY: a live connection of that platform, open until exit.
        unsafe { Gl::new(platform, display) }
    }

    fn screens(&self) -> Screens {
        match self {
            Host::X11(x) => Screens::X11(x.monitors()),
            Host::Layer(l) => Screens::Layer(l.shape()),
        }
    }

    fn create(&mut self, visual_id: u64) -> Result<Vec<Window>, String> {
        match self {
            Host::X11(x) => x.create(visual_id),
            Host::Layer(l) => l.create(),
        }
    }

    fn destroy(&mut self) {
        match self {
            Host::X11(x) => x.destroy(),
            Host::Layer(l) => l.destroy(),
        }
    }

    fn dispatch(&mut self) -> Result<(), String> {
        match self {
            Host::X11(x) => {
                x.drain();
                Ok(())
            }
            Host::Layer(l) => l.dispatch(),
        }
    }

    fn begin_frame(&mut self, i: usize) -> bool {
        match self {
            Host::X11(_) => true,
            Host::Layer(l) => l.begin_frame(i),
        }
    }
}

/// One screen: its window and its own copy of the animation, so centered objects center on
/// every screen.
struct Surface {
    egl: egl::Surface,
    size: (f64, f64),
    scale: f64,
    anim: Box<dyn Animation>,
    grid: Grid,
    shapes: Vec<Shape>,
}

pub(crate) struct App {
    cfg: Config,
    renderer: Renderer,
    host: Host,
    screens: Screens,
    surfaces: Vec<Surface>,
    timer: Option<glib::SourceId>,
    main_loop: glib::MainLoop,
    power: power::Power,
    tray: Option<tray::Tray>,
    seed: u64,
    last_frame: Instant,
    last_check: Instant,
    /// Config file mtime at last load or save.
    config_mtime: Option<SystemTime>,
    user_paused: bool,
    /// Why the wallpaper paused itself, if it did.
    auto_paused: Option<&'static str>,
    /// From the GNOME extension or KWin script.
    fullscreen: bool,
    /// Time and date last shown.
    clock: Option<[String; 2]>,
    /// The last drawing error, logged once.
    error: Option<String>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app state; None if it's missing or already borrowed (a re-entrant call,
/// like a control's signal while `settings::refresh` sets it).
pub(crate) fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok()?.as_mut().map(f))
}

impl App {
    fn paused(&self) -> bool {
        self.user_paused || self.auto_paused.is_some()
    }

    fn interval(&self) -> Duration {
        if self.paused() {
            return PAUSED_INTERVAL;
        }
        let own = self.surfaces.first().map_or(24, |s| s.anim.fps());
        Duration::from_secs(1) / engine::frame_rate(&self.cfg, own)
    }

    /// (Re)start the frame timer at the current interval.
    fn restart_timer(&mut self) {
        if let Some(t) = self.timer.take() {
            t.remove();
        }
        self.timer = Some(glib::timeout_add_local(self.interval(), || {
            with_app(App::tick);
            glib::ControlFlow::Continue
        }));
    }

    /// One window per screen, replacing any current ones.
    fn rebuild_surfaces(&mut self) -> Result<(), String> {
        for s in self.surfaces.drain(..) {
            self.renderer.gl.destroy_surface(s.egl);
        }
        self.host.destroy();
        let windows = self.host.create(self.renderer.gl.visual_id())?;
        self.screens = self.host.screens();
        let max_scale = windows.iter().map(|w| w.scale).fold(1.0, f64::max);
        for w in windows {
            // SAFETY: the host keeps the window until `destroy`, after its surface.
            let egl = unsafe { self.renderer.gl.surface(w.native) }?;
            self.surfaces.push(Surface {
                egl,
                size: w.size,
                scale: w.scale,
                anim: anim::by_name(&self.cfg.general.animation, &self.cfg.theme.ramp),
                grid: Grid::new(1, 1),
                shapes: Vec::new(),
            });
        }
        self.set_font(max_scale);
        self.apply_colors();
        self.layout();
        Ok(())
    }

    fn set_font(&mut self, scale: f64) {
        let size = engine::font_size(&self.cfg);
        self.renderer.set_font(&self.cfg.font.family, size, scale);
    }

    /// Size grids to the windows and re-init the animations.
    fn layout(&mut self) {
        let (cw, ch) = self.renderer.cell_size();
        let g = &self.cfg.general;
        for (i, s) in self.surfaces.iter_mut().enumerate() {
            let (width, height) = (s.size.0 as f32, s.size.1 as f32);
            let cols = (s.size.0 / cw).max(1.0) as usize;
            let rows = (s.size.1 / ch).max(1.0) as usize;
            s.grid.resize(cols, rows);
            s.anim.init(
                anim::Size {
                    cols,
                    rows,
                    width,
                    height,
                    focus: anim::Rect {
                        zoom: g.scale,
                        object_zoom: g.object_scale,
                        ..anim::Rect::new(0.0, 0.0, width, height)
                    },
                },
                self.seed.wrapping_add(i as u64),
            );
        }
        self.render_frame();
    }

    /// Draw the current frame on every screen that wants one.
    fn render_frame(&mut self) {
        self.clock = self.cfg.general.clock.then(local_clock);
        for (i, s) in self.surfaces.iter_mut().enumerate() {
            if !self.host.begin_frame(i) {
                continue;
            }
            s.anim.render(&mut s.grid);
            s.anim.set_clock(self.clock.as_ref());
            s.shapes.clear();
            s.anim.draw(&mut s.shapes);
            if let Err(e) = self
                .renderer
                .paint(s.egl, s.size, s.scale, &s.grid, &s.shapes)
            {
                if self.error.as_ref() != Some(&e) {
                    log!("render: {e}");
                    self.error = Some(e);
                }
            }
        }
    }

    /// Push the theme's colors (warm or cool, per animation) to the renderer.
    fn apply_colors(&mut self) {
        let t = &THEMES[theme::index_of(&self.cfg.theme.name)];
        let warm = self.surfaces.first().is_some_and(|s| s.anim.warm());
        let stops = if warm { &t.warm } else { &t.cool };
        self.renderer.set_colors(t.bg, stops, self.cfg.theme.glass);
    }

    fn set_animation(&mut self, index: usize) {
        let Some(&(name, ..)) = anim::ANIMATIONS.get(index) else {
            return;
        };
        self.cfg.general.animation = name.into();
        self.apply(engine::Changed {
            animation: true,
            frame_rate: true, // the animation's own rate may differ
            ..Default::default()
        });
        save("general", "animation", name);
        self.saved();
    }

    fn set_theme(&mut self, index: usize) {
        let Some(t) = THEMES.get(index) else {
            return;
        };
        self.cfg.theme.name = t.name.into();
        self.apply(engine::Changed {
            colors: true,
            ..Default::default()
        });
        save("theme", "name", t.name);
        self.saved();
    }

    /// Apply a setting live; with `commit`, save it too.
    fn tweak(&mut self, id: usize, value: f32, commit: bool) {
        let changed = engine::tweak(&mut self.cfg, id, value, commit);
        self.apply(changed);
        if commit {
            self.saved();
        }
    }

    /// After saving: our own write isn't an edit to reload, which could undo a slider still
    /// being dragged. Shows the change everywhere.
    fn saved(&mut self) {
        self.config_mtime = config::modified();
        self.update_status();
        if let Some(t) = &self.tray {
            t.menu_changed();
        }
        settings::refresh(self);
    }

    /// Defaults for the sliders and frame rate, saved in one write.
    fn reset(&mut self) {
        let (object_scale, _) = ui::applies(anim::index_of(&self.cfg.general.animation));
        self.tweak(ui::FPS, 0.0, false);
        let mut reset = vec![ui::FPS];
        for (id, _, _, _, default) in ui::SLIDERS {
            // Leave greyed-out sliders alone.
            if id != ui::OBJECT_SCALE || object_scale {
                self.tweak(id, default, false);
                reset.push(id);
            }
        }
        engine::save_tweaks(&self.cfg, &reset);
        self.saved();
    }

    /// Act on what a setting or config edit changed.
    fn apply(&mut self, c: engine::Changed) {
        if c.font {
            let scale = self.surfaces.iter().map(|s| s.scale).fold(1.0, f64::max);
            self.set_font(scale);
        }
        if c.animation {
            for s in &mut self.surfaces {
                s.anim = anim::by_name(&self.cfg.general.animation, &self.cfg.theme.ramp);
            }
        }
        if c.colors || c.animation {
            self.apply_colors(); // warm or cool gradient follows the animation
        }
        if c.font || c.animation || c.layout {
            self.layout(); // new cell size, animation or object size
        } else if c.frame || c.colors {
            self.render_frame();
        }
        if c.frame_rate {
            self.restart_timer();
        }
        if c.settings_look {
            settings::restyle(self);
        }
    }

    /// Reload the config if the file changed, applying only what differs.
    fn reload_if_changed(&mut self) {
        let mtime = config::modified();
        if mtime == self.config_mtime {
            return;
        }
        self.config_mtime = mtime;
        let (cfg, warnings) = config::load();
        for w in &warnings {
            log!("config: {w}");
        }
        let old = std::mem::replace(&mut self.cfg, cfg);
        self.apply(engine::reloaded(&old, &self.cfg));
        self.saved();
    }

    /// Re-evaluate pausing.
    fn refresh_pause(&mut self) {
        let before = self.paused();
        let g = &self.cfg.general;
        let covered = match &self.host {
            Host::X11(x) => self.fullscreen || x.fullscreen(),
            Host::Layer(l) => self.fullscreen || l.covered(),
        };
        self.auto_paused = if let Some(why) = self.power.hidden() {
            Some(why)
        } else if g.pause_on_fullscreen && covered {
            Some("a fullscreen app is open")
        } else if g.pause_on_battery_saver && self.power.saver_on() {
            Some("power saver is on")
        } else {
            None
        };
        self.pause_changed(before);
    }

    fn toggle_pause(&mut self) {
        let before = self.paused();
        self.user_paused = !self.user_paused;
        self.pause_changed(before);
        settings::refresh(self);
    }

    fn pause_changed(&mut self, before: bool) {
        self.update_status();
        if self.paused() != before {
            self.last_frame = Instant::now();
            self.restart_timer();
        }
    }

    /// Tray hover text, and its look while paused.
    fn update_status(&mut self) {
        let tip = engine::status(&self.cfg, self.user_paused, self.auto_paused);
        let paused = self.paused();
        if let Some(t) = &mut self.tray {
            t.set(tip, paused);
        }
    }

    /// One frame tick: screens, config edits and auto-pause once a second, then animate.
    fn tick(&mut self) {
        if let Err(e) = self.host.dispatch() {
            log!("{e}"); // the compositor is gone, and the session with it
            self.main_loop.quit();
            return;
        }
        if self.last_check.elapsed() >= Duration::from_secs(1) {
            self.last_check = Instant::now();
            self.reload_if_changed();
            if self.host.screens() != self.screens {
                if let Err(e) = self.rebuild_surfaces() {
                    log!("{e}");
                }
            }
            self.refresh_pause();
        }
        if self.paused() {
            // Keep the clock current while paused.
            if self.cfg.general.clock && self.clock != Some(local_clock()) {
                self.render_frame();
            }
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(0.25);
        self.last_frame = now;
        for s in &mut self.surfaces {
            s.anim.update(dt * self.cfg.general.speed);
        }
        self.render_frame();
    }
}

fn format_now(format: &str) -> String {
    glib::DateTime::now_local()
        .and_then(|t| t.format(format))
        .map(Into::into)
        .unwrap_or_default()
}

/// Local time (no seconds) and long date, in the user's language.
fn local_clock() -> [String; 2] {
    // Locales with a 24-hour clock have no AM and PM.
    let time = if format_now("%p").is_empty() {
        format_now("%H:%M")
    } else {
        format_now("%-I:%M %p")
    };
    let lang = ["LC_ALL", "LC_TIME", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let date = if lang.starts_with("en_US") || lang.starts_with("en_CA") {
        "%A, %B %-d, %Y"
    } else {
        "%A %-d %B %Y"
    };
    [time, format_now(date)]
}

/// Local time for log lines.
pub(crate) fn timestamp() -> String {
    format_now("%Y-%m-%d %H:%M:%S")
}

/// The activation token a launcher gave us.
fn token() -> Option<String> {
    ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .iter()
        .find_map(|v| std::env::var(v).ok())
}

/// Call the running copy.
fn call(bus: &gio::DBusConnection, method: &str) -> Result<(), String> {
    let args = (method == "OpenSettings").then(|| (token().unwrap_or_default(),).to_variant());
    bus.call_sync(
        Some(BUS_NAME),
        BUS_PATH,
        BUS_NAME,
        method,
        args.as_ref(),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        5000,
        gio::Cancellable::NONE,
    )
    .map(drop)
    .map_err(|e| format!("{e}"))
}

/// Take the bus name; false if another copy has it.
fn first_instance(bus: &gio::DBusConnection) -> bool {
    const DO_NOT_QUEUE: u32 = 4;
    const EXISTS: u32 = 3;
    let reply = bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "RequestName",
        Some(&(BUS_NAME, DO_NOT_QUEUE).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
    );
    !reply.is_ok_and(|r| r.child_value(0).get::<u32>() == Some(EXISTS))
}

/// Serve `BUS_INTERFACE`.
fn serve(bus: &gio::DBusConnection) -> Result<(), String> {
    let node = gio::DBusNodeInfo::for_xml(BUS_INTERFACE).map_err(|e| format!("{e}"))?;
    let interface = node.lookup_interface(BUS_NAME).ok_or("no interface")?;
    bus.register_object(BUS_PATH, &interface)
        .method_call(|_, _, _, _, method, args, invocation| {
            match method {
                "OpenSettings" => settings::open(args.child_value(0).str()),
                "TogglePause" => drop(with_app(App::toggle_pause)),
                "Quit" => quit(),
                "SetFullscreen" => {
                    let on = args.child_value(0).get::<bool>().unwrap_or(false);
                    with_app(|app| {
                        app.fullscreen = on;
                        app.refresh_pause();
                    });
                }
                _ => {}
            }
            invocation.return_value(None);
        })
        .build()
        .map(drop)
        .map_err(|e| format!("{e}"))
}

fn quit() {
    with_app(|app| app.main_loop.quit());
}

pub fn run() -> Result<(), String> {
    let arg = std::env::args().nth(1);
    let method = match arg.as_deref() {
        None => Some("OpenSettings"),
        Some("--background") => None,
        Some("--pause") => Some("TogglePause"),
        Some("--quit") => Some("Quit"),
        Some("--restore") => {
            if let Err(e) = kde::restore() {
                eprintln!("Couldn't restore the wallpaper: {e}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Some("--version" | "-V") => {
            println!("glyphdrift {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(other) => {
            eprintln!("glyphdrift: unknown option '{other}'\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        .inspect_err(|e| eprintln!("D-Bus: {e}"))
        .ok();
    if matches!(method, Some("TogglePause" | "Quit")) {
        let result = bus
            .ok_or("no D-Bus session".into())
            .and_then(|b| call(&b, method.unwrap_or_default()));
        if result.is_err() {
            eprintln!("Glyphdrift isn't running.");
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(bus) = bus.as_ref().filter(|b| !first_instance(b)) {
        return method.map_or(Ok(()), |m| call(bus, m));
    }

    crate::log::init();
    let first_run = config::create_if_missing();
    let (cfg, warnings) = config::load();
    for w in &warnings {
        log!("config: {w}");
    }
    gnome::update();
    kde::update();
    let host = Host::open()?;
    log!(
        "desktop: {}",
        match host {
            Host::X11(_) => "X11",
            Host::Layer(_) => "Wayland layer shell",
        }
    );
    let size = engine::font_size(&cfg);
    let renderer = Renderer::new(host.gl()?, &cfg.font.family, size, 1.0);
    let now = Instant::now();
    let main_loop = glib::MainLoop::new(None, false);
    let mut app = App {
        cfg,
        renderer,
        screens: host.screens(),
        host,
        surfaces: Vec::new(),
        timer: None,
        main_loop: main_loop.clone(),
        power: power::Power::new(),
        tray: bus
            .as_ref()
            .and_then(|b| tray::Tray::new(b).inspect_err(|e| log!("tray: {e}")).ok()),
        seed: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64),
        last_frame: now,
        last_check: now,
        config_mtime: config::modified(),
        user_paused: false,
        auto_paused: None,
        fullscreen: false,
        clock: None,
        error: None,
    };
    app.rebuild_surfaces()?;
    app.update_status();
    app.restart_timer();
    APP.with(|a| *a.borrow_mut() = Some(app));
    if let Some(bus) = &bus {
        if let Err(e) = serve(bus) {
            log!("D-Bus: {e}");
        }
    }
    kde::start();
    if first_run && method.is_some() {
        // Show new users where the controls are.
        settings::open(token().as_deref());
    }
    main_loop.run();
    kde::stop();
    // Windows, GL and the bus name go with the process.
    settings::save_pending();
    Ok(())
}

/// Fatal error: in the log and terminal, and as a notification for desktop launches.
pub fn fatal(text: &str) {
    crate::log::write(&format!("fatal: {text}"));
    if let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
        let hints = glib::VariantDict::new(None).end();
        let none: Vec<String> = Vec::new();
        let args = glib::Variant::tuple_from_iter([
            "Glyphdrift".to_variant(),
            0u32.to_variant(),
            "glyphdrift".to_variant(),
            "Glyphdrift can't start".to_variant(),
            text.to_variant(),
            none.to_variant(),
            hints,
            (-1i32).to_variant(),
        ]);
        let _ = bus.call_sync(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "Notify",
            Some(&args),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            gio::Cancellable::NONE,
        );
    }
    std::process::exit(1);
}
