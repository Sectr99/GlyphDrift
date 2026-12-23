//! Wallpaper windows on Wayland compositors with `wlr-layer-shell` (Sway, Hyprland, KDE,
//! COSMIC, niri...): one background-layer surface per output, passing clicks through.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_egl::WlEglSurface;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer as LayerKind, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self as layer_surface, Anchor, ZwlrLayerSurfaceV1},
};

use super::Window;

/// A frame the compositor hasn't asked to follow for this long means it's covered.
const COVERED_AFTER: Duration = Duration::from_millis(1500);

struct Output {
    name: u32,
    output: WlOutput,
    scale: i32,
    surface: Option<Surface>,
}

struct Surface {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    /// Dropped before `surface`.
    egl: Option<WlEglSurface>,
    /// Logical size from the compositor; 0 until configured.
    size: (u32, u32),
    /// When the last frame was sent, until the compositor wants another.
    waiting: Option<Instant>,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
}

impl State {
    fn surface(&mut self, name: u32) -> Option<&mut Surface> {
        self.outputs
            .iter_mut()
            .find(|o| o.name == name)?
            .surface
            .as_mut()
    }
}

pub struct Layer {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    shell: ZwlrLayerShellV1,
    /// Outputs with a window, in `create`'s order.
    shown: Vec<u32>,
}

/// What `rebuild` is needed for: output, size and scale.
pub type Shape = (u32, (u32, u32), i32);

impl Layer {
    /// Connect, or fail if this isn't Wayland or the compositor lacks the protocol.
    pub fn open() -> Result<Self, String> {
        let e = |e: &dyn std::fmt::Display| format!("Wayland: {e}");
        let connection = Connection::connect_to_env().map_err(|x| e(&x))?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection).map_err(|x| e(&x))?;
        let qh = queue.handle();
        let compositor = globals.bind(&qh, 4..=4, ()).map_err(|x| e(&x))?;
        let shell = globals.bind(&qh, 1..=4, ()).map_err(|x| e(&x))?;
        let mut state = State::default();
        for g in globals.contents().clone_list() {
            if g.interface == WlOutput::interface().name {
                add_output(&mut state, globals.registry(), g.name, g.version, &qh);
            }
        }
        queue.roundtrip(&mut state).map_err(|x| e(&x))?; // output scales
        Ok(Self {
            connection,
            queue,
            state,
            compositor,
            shell,
            shown: Vec::new(),
        })
    }

    pub fn display(&self) -> *mut c_void {
        self.connection.backend().display_ptr().cast()
    }

    pub fn create(&mut self) -> Result<Vec<Window>, String> {
        let qh = self.queue.handle();
        for o in &mut self.state.outputs {
            let surface = self.compositor.create_surface(&qh, ());
            let layer = self.shell.get_layer_surface(
                &surface,
                Some(&o.output),
                LayerKind::Background,
                "wallpaper".into(),
                &qh,
                o.name,
            );
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_exclusive_zone(-1); // under panels too
            let region = self.compositor.create_region(&qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            surface.set_buffer_scale(o.scale);
            surface.commit();
            o.surface = Some(Surface {
                surface,
                layer,
                egl: None,
                size: (0, 0),
                waiting: None,
            });
        }
        // The first configure brings each surface's size.
        self.queue
            .roundtrip(&mut self.state)
            .map_err(|e| format!("Wayland: {e}"))?;
        let mut out = Vec::new();
        self.shown.clear();
        for o in &mut self.state.outputs {
            let scale = o.scale;
            let Some(s) = o.surface.as_mut().filter(|s| s.size.0 > 0 && s.size.1 > 0) else {
                continue;
            };
            let (w, h) = (s.size.0 as i32 * scale, s.size.1 as i32 * scale);
            let egl =
                WlEglSurface::new(s.surface.id(), w, h).map_err(|e| format!("Wayland: {e}"))?;
            out.push(Window {
                native: egl.ptr().cast_mut().cast(),
                size: (s.size.0 as f64, s.size.1 as f64),
                scale: scale as f64,
            });
            s.egl = Some(egl);
            self.shown.push(o.name);
        }
        Ok(out)
    }

    pub fn destroy(&mut self) {
        self.shown.clear();
        for s in self
            .state
            .outputs
            .iter_mut()
            .filter_map(|o| o.surface.take())
        {
            drop(s.egl);
            s.layer.destroy();
            s.surface.destroy();
        }
        self.state.outputs.retain(|o| o.scale > 0); // unplugged ones
    }

    pub fn shape(&self) -> Vec<Shape> {
        self.state
            .outputs
            .iter()
            .map(|o| {
                (
                    o.name,
                    o.surface.as_ref().map_or((0, 0), |s| s.size),
                    o.scale,
                )
            })
            .collect()
    }

    /// Handle waiting events without blocking.
    pub fn dispatch(&mut self) -> Result<(), String> {
        let e = |e: &dyn std::fmt::Display| format!("Wayland: {e}");
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|x| e(&x))?;
        self.queue.flush().map_err(|x| e(&x))?;
        if let Some(guard) = self.queue.prepare_read() {
            // Would-block just means nothing is waiting.
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(x))
                    if x.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(x) => return Err(e(&x)),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|x| e(&x))?;
        Ok(())
    }

    /// Whether the compositor wants a frame for window `i`; if so, ask to hear about the
    /// next. It stops asking while the window is covered.
    pub fn begin_frame(&mut self, i: usize) -> bool {
        let qh = self.queue.handle();
        let Some(&name) = self.shown.get(i) else {
            return false;
        };
        let Some(s) = self.state.surface(name).filter(|s| s.waiting.is_none()) else {
            return false;
        };
        s.waiting = Some(Instant::now());
        s.surface.frame(&qh, name); // sent with the frame's commit
        true
    }

    /// Whether every window is covered.
    pub fn covered(&self) -> bool {
        let mut shown = self
            .state
            .outputs
            .iter()
            .filter_map(|o| o.surface.as_ref())
            .peekable();
        shown.peek().is_some()
            && shown.all(|s| s.waiting.is_some_and(|t| t.elapsed() > COVERED_AFTER))
    }
}

fn add_output(
    state: &mut State,
    registry: &WlRegistry,
    name: u32,
    version: u32,
    qh: &QueueHandle<State>,
) {
    state.outputs.push(Output {
        name,
        output: registry.bind(name, version.min(3), qh, name),
        scale: 1,
        surface: None,
    });
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == WlOutput::interface().name => {
                add_output(state, registry, name, version, qh);
            }
            // It goes with the next rebuild, which the changed shape brings.
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = state.outputs.iter_mut().find(|o| o.name == name) {
                    o.scale = 0;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            if let Some(o) = state.outputs.iter_mut().find(|o| o.name == name) {
                o.scale = factor.max(1);
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: layer_surface::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(s) = state.surface(name).filter(|s| s.layer == *layer) else {
            return;
        };
        match event {
            layer_surface::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                s.size = (width, height);
            }
            layer_surface::Event::Closed => s.size = (0, 0),
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let (wl_callback::Event::Done { .. }, Some(s)) = (event, state.surface(name)) {
            s.waiting = None;
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ignore WlSurface);
