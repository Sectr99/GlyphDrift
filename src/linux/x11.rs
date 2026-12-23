//! Wallpaper windows on X11: one desktop-type window per monitor, below everything, passing
//! clicks through. This also covers GNOME on Wayland (through XWayland), which has no
//! protocol for wallpapers; there `gnome.rs`'s extension keeps the windows below the
//! desktop icons.

use std::ffi::{c_int, c_ulong, c_void, CString};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use x11_dl::{xfixes, xlib, xrandr};

use super::Window;

const SHAPE_INPUT: c_int = 2;
const PROP_MODE_REPLACE: c_int = 0;

pub struct X11 {
    x: xlib::Xlib,
    fixes: Option<xfixes::Xlib>,
    randr: Option<xrandr::Xrandr>,
    display: *mut xlib::Display,
    root: xlib::Window,
    /// Pixels per point, from the desktop's font DPI.
    scale: f64,
    windows: Vec<(xlib::Window, xlib::Colormap)>,
}

type Handler = unsafe extern "C" fn(*mut xlib::Display, *mut xlib::XErrorEvent) -> c_int;
static OURS: AtomicPtr<xlib::Display> = AtomicPtr::new(null_mut());
/// The handler ours replaced, as an address; 0 for none.
static PREVIOUS: AtomicUsize = AtomicUsize::new(0);

/// Ignore errors on our connection (Xlib's default exits): they come from asking about a
/// window that just closed. Other connections (GTK's) keep their own handling.
unsafe extern "C" fn on_error(display: *mut xlib::Display, e: *mut xlib::XErrorEvent) -> c_int {
    let previous = PREVIOUS.load(Ordering::Relaxed);
    if display != OURS.load(Ordering::Relaxed) && previous != 0 {
        // SAFETY: only `catch_errors` stores it, from a handler Xlib returned.
        let f = unsafe { std::mem::transmute::<usize, Handler>(previous) };
        // SAFETY: Xlib's own arguments, passed on.
        return unsafe { f(display, e) };
    }
    0
}

impl X11 {
    pub fn open() -> Result<Self, String> {
        let x = xlib::Xlib::open().map_err(|e| format!("X11: {e}"))?;
        // SAFETY: plain Xlib calls on a connection checked for null.
        unsafe {
            let display = (x.XOpenDisplay)(null_mut());
            if display.is_null() {
                return Err("X11: cannot connect to a display".into());
            }
            OURS.store(display, Ordering::Relaxed);
            let root = (x.XDefaultRootWindow)(display);
            let resources = (x.XResourceManagerString)(display);
            let scale = if resources.is_null() {
                1.0
            } else {
                scale_from(&std::ffi::CStr::from_ptr(resources).to_string_lossy())
            };
            let s = Self {
                fixes: xfixes::Xlib::open().ok(),
                randr: xrandr::Xrandr::open().ok(),
                x,
                display,
                root,
                scale,
                windows: Vec::new(),
            };
            s.catch_errors();
            Ok(s)
        }
    }

    /// Install our error handler. GTK installs its own when it starts, so again after that.
    pub fn catch_errors(&self) {
        // SAFETY: `on_error` has the right signature and lives forever.
        let old = unsafe { (self.x.XSetErrorHandler)(Some(on_error)) };
        let old = old.map_or(0, |f| f as usize);
        if old != on_error as *const () as usize {
            PREVIOUS.store(old, Ordering::Relaxed);
        }
    }

    pub fn display(&self) -> *mut c_void {
        self.display.cast()
    }

    /// The monitors, as (x, y, width, height) px.
    pub fn monitors(&self) -> Vec<(i32, i32, i32, i32)> {
        let mut out: Vec<(i32, i32, i32, i32)> = Vec::new();
        // SAFETY: a live connection; the array holds `n` monitors until freed.
        unsafe {
            if let Some(r) = &self.randr {
                let mut n = 0;
                let list = (r.XRRGetMonitors)(self.display, self.root, 1, &mut n);
                if !list.is_null() {
                    for m in std::slice::from_raw_parts(list, n.max(0) as usize) {
                        let m = (m.x, m.y, m.width, m.height);
                        // Mirrored monitors share one window.
                        if m.2 > 0 && m.3 > 0 && !out.contains(&m) {
                            out.push(m);
                        }
                    }
                    (r.XRRFreeMonitors)(list);
                }
            }
            if out.is_empty() {
                let s = (self.x.XDefaultScreen)(self.display);
                out.push((
                    0,
                    0,
                    (self.x.XDisplayWidth)(self.display, s),
                    (self.x.XDisplayHeight)(self.display, s),
                ));
            }
        }
        out
    }

    fn atom(&self, name: &str) -> xlib::Atom {
        let name = CString::new(name).unwrap_or_default();
        // SAFETY: a live connection and a C string.
        unsafe { (self.x.XInternAtom)(self.display, name.as_ptr(), 0) }
    }

    fn set(&self, w: xlib::Window, property: &str, kind: xlib::Atom, values: &[c_ulong]) {
        // SAFETY: format 32 properties are arrays of C longs, whatever their width.
        unsafe {
            (self.x.XChangeProperty)(
                self.display,
                w,
                self.atom(property),
                kind,
                32,
                PROP_MODE_REPLACE,
                values.as_ptr().cast(),
                values.len() as c_int,
            );
        }
    }

    /// One window per monitor, with the visual OpenGL asked for.
    pub fn create(&mut self, visual_id: u64) -> Result<Vec<Window>, String> {
        let mut out = Vec::new();
        for m in self.monitors() {
            let w = self.create_one(m, visual_id)?;
            out.push(Window {
                native: w as *mut c_void,
                size: (m.2 as f64 / self.scale, m.3 as f64 / self.scale),
                scale: self.scale,
            });
        }
        // SAFETY: a live connection.
        unsafe { (self.x.XSync)(self.display, 0) };
        Ok(out)
    }

    fn create_one(
        &mut self,
        (x, y, w, h): (i32, i32, i32, i32),
        visual_id: u64,
    ) -> Result<xlib::Window, String> {
        let f = &self.x;
        // SAFETY: a live connection throughout; structs are plain data, and everything Xlib
        // allocates is freed.
        unsafe {
            let mut want: xlib::XVisualInfo = std::mem::zeroed();
            want.visualid = visual_id as xlib::VisualID;
            let mut n = 0;
            let info = (f.XGetVisualInfo)(self.display, xlib::VisualIDMask, &mut want, &mut n);
            if info.is_null() || n < 1 {
                return Err("X11: no matching visual".into());
            }
            let (visual, depth) = ((*info).visual, (*info).depth);
            (f.XFree)(info.cast());
            let colormap = (f.XCreateColormap)(self.display, self.root, visual, xlib::AllocNone);
            let mut attrs: xlib::XSetWindowAttributes = std::mem::zeroed();
            attrs.colormap = colormap;
            let window = (f.XCreateWindow)(
                self.display,
                self.root,
                x,
                y,
                w as u32,
                h as u32,
                0,
                depth,
                xlib::InputOutput as u32,
                visual,
                xlib::CWColormap | xlib::CWBorderPixel | xlib::CWBackPixel,
                &mut attrs,
            );
            self.windows.push((window, colormap));

            let name = c"glyphdrift".as_ptr().cast_mut();
            let mut class = xlib::XClassHint {
                res_name: name,
                res_class: name,
            };
            (f.XSetClassHint)(self.display, window, &mut class);
            (f.XStoreName)(self.display, window, c"Glyphdrift wallpaper".as_ptr());
            let mut size: xlib::XSizeHints = std::mem::zeroed();
            size.flags = xlib::USPosition | xlib::USSize | xlib::PPosition | xlib::PSize;
            (size.x, size.y, size.width, size.height) = (x, y, w, h);
            (f.XSetWMNormalHints)(self.display, window, &mut size);
            // Never take the keyboard.
            let mut hints: xlib::XWMHints = std::mem::zeroed();
            hints.flags = xlib::InputHint;
            hints.input = 0;
            (f.XSetWMHints)(self.display, window, &mut hints);

            self.set(
                window,
                "_NET_WM_WINDOW_TYPE",
                xlib::XA_ATOM,
                &[self.atom("_NET_WM_WINDOW_TYPE_DESKTOP")],
            );
            // Not BELOW: GNOME would lift it into a layer above the desktop icons'.
            let states = ["STICKY", "SKIP_TASKBAR", "SKIP_PAGER"]
                .map(|s| self.atom(&format!("_NET_WM_STATE_{s}")));
            self.set(window, "_NET_WM_STATE", xlib::XA_ATOM, &states);
            // On every workspace.
            self.set(window, "_NET_WM_DESKTOP", xlib::XA_CARDINAL, &[0xFFFF_FFFF]);

            // An empty input region: clicks reach the desktop.
            if let Some(fixes) = &self.fixes {
                let (mut a, mut b) = (0, 0);
                if (fixes.XFixesQueryExtension)(self.display, &mut a, &mut b) != 0 {
                    // The server only serves regions after a version handshake.
                    let (mut major, mut minor) = (2, 0);
                    (fixes.XFixesQueryVersion)(self.display, &mut major, &mut minor);
                    let region = (fixes.XFixesCreateRegion)(self.display, null_mut(), 0);
                    (fixes.XFixesSetWindowShapeRegion)(
                        self.display,
                        window,
                        SHAPE_INPUT,
                        0,
                        0,
                        region,
                    );
                    (fixes.XFixesDestroyRegion)(self.display, region);
                }
            }
            (f.XMapWindow)(self.display, window);
            (f.XLowerWindow)(self.display, window);
            Ok(window)
        }
    }

    pub fn destroy(&mut self) {
        for (w, colormap) in self.windows.drain(..) {
            // SAFETY: created by us on this live connection, destroyed once.
            unsafe {
                (self.x.XDestroyWindow)(self.display, w);
                (self.x.XFreeColormap)(self.display, colormap);
            }
        }
    }

    /// Drop queued events: nothing we do depends on them.
    pub fn drain(&self) {
        // SAFETY: a live connection; XNextEvent only runs with an event waiting.
        unsafe {
            while (self.x.XPending)(self.display) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (self.x.XNextEvent)(self.display, &mut e);
            }
        }
    }

    /// Whether the focused window is fullscreen. On Wayland this only sees X11 apps.
    pub fn fullscreen(&self) -> bool {
        let active = self.get(self.root, "_NET_ACTIVE_WINDOW", xlib::XA_WINDOW);
        let Some(&active) = active.first().filter(|&&w| w != 0) else {
            return false;
        };
        self.get(active, "_NET_WM_STATE", xlib::XA_ATOM)
            .contains(&self.atom("_NET_WM_STATE_FULLSCREEN"))
    }

    /// A property's values (format 32), or none.
    fn get(&self, w: xlib::Window, property: &str, kind: xlib::Atom) -> Vec<c_ulong> {
        let (mut actual, mut format, mut n, mut left) = (0, 0, 0, 0);
        let mut data = null_mut();
        // SAFETY: a live connection and out-pointers; `data` holds `n` longs if the format
        // is 32, and is freed.
        unsafe {
            (self.x.XGetWindowProperty)(
                self.display,
                w,
                self.atom(property),
                0,
                64,
                0,
                kind,
                &mut actual,
                &mut format,
                &mut n,
                &mut left,
                &mut data,
            );
            if data.is_null() {
                return Vec::new();
            }
            let values = if format == 32 {
                std::slice::from_raw_parts(data.cast::<c_ulong>(), n as usize).to_vec()
            } else {
                Vec::new()
            };
            (self.x.XFree)(data.cast());
            values
        }
    }
}

/// Pixels per point from the X resources' `Xft.dpi` (96 is 1.0).
fn scale_from(resources: &str) -> f64 {
    resources
        .lines()
        .find_map(|l| l.strip_prefix("Xft.dpi:")?.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite())
        .map_or(1.0, |d| (d / 96.0).clamp(1.0, 4.0))
}

#[cfg(test)]
mod tests {
    use super::scale_from;

    #[test]
    fn scale_follows_the_font_dpi() {
        assert_eq!(scale_from("Xft.antialias:\t1\nXft.dpi:\t192\n"), 2.0);
        assert_eq!(scale_from("Xft.dpi: 48"), 1.0);
        assert_eq!(scale_from("Xft.dpi: junk"), 1.0);
        assert_eq!(scale_from(""), 1.0);
    }
}
