//! Renderer: OpenGL ES 2 through EGL, with 4x MSAA where the driver has it. The same scheme
//! as the macOS renderer: everything is triangles in one vertex format. Grid cells sample a
//! glyph atlas (Pango rasterizes each character once), lines and flattened curves are a quad
//! per segment, circles and polygons are fans, and text shapes are cached textures.
//! Positions are in points; `scale` is pixels per point.

use std::collections::HashMap;
use std::ffi::c_void;

use glow::HasContext;
use gtk4::{cairo, pango, prelude::FontMapExt};
use khronos_egl as egl;

use crate::config::Rgb;
use crate::grid::Grid;
use crate::shape::Shape;
use crate::theme;

const LEVELS: usize = 16;
const ATLAS: usize = 2048;
/// Text textures kept; the clock needs two at a time.
const TEXT_CACHE: usize = 8;
/// Bytes per vertex: position, texture coordinate, color.
const STRIDE: i32 = 8 * 4;

pub const PLATFORM_X11: egl::Enum = 0x31D5;
pub const PLATFORM_WAYLAND: egl::Enum = 0x31D8;

const VERTEX: &str = "#version 100
attribute vec2 pos;
attribute vec2 uv;
attribute vec4 color;
uniform vec2 size;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    vec2 p = pos / size * 2.0 - 1.0;
    gl_Position = vec4(p.x, -p.y, 0.0, 1.0);
    v_uv = uv;
    v_color = color;
}";

// uv.x < 0: a solid shape; else coverage from the bound texture.
const FRAGMENT: &str = "#version 100
precision mediump float;
#ifdef GL_FRAGMENT_PRECISION_HIGH
varying highp vec2 v_uv;
#else
varying vec2 v_uv;
#endif
varying vec4 v_color;
uniform sampler2D tex;
void main() {
    float t = texture2D(tex, v_uv).a;
    float a = v_color.a * (v_uv.x < 0.0 ? 1.0 : t);
    gl_FragColor = vec4(v_color.rgb * a, a);
}";

type P = (f32, f32);
type Egl = egl::DynamicInstance<egl::EGL1_5>;

/// The EGL display and the one GL context every window shares.
pub struct Gl {
    egl: Egl,
    display: egl::Display,
    config: egl::Config,
    context: egl::Context,
}

impl Gl {
    /// # Safety
    /// `native` is a live connection of the kind `platform` names, and outlives this.
    pub unsafe fn new(platform: egl::Enum, native: *mut c_void) -> Result<Self, String> {
        let err = |what: &str, e: &dyn std::fmt::Display| format!("OpenGL: {what}: {e}");
        // SAFETY: loads the system's libEGL.
        let egl = unsafe { Egl::load_required() }.map_err(|e| err("no EGL 1.5", &e))?;
        // SAFETY: the caller vouches for `native`.
        let display = unsafe { egl.get_platform_display(platform, native, &[egl::ATTRIB_NONE]) }
            .map_err(|e| err("no display", &e))?;
        egl.initialize(display)
            .map_err(|e| err("cannot initialize", &e))?;
        egl.bind_api(egl::OPENGL_ES_API)
            .map_err(|e| err("no OpenGL ES", &e))?;
        let choose = |samples: egl::Int| {
            let attribs = [
                egl::SURFACE_TYPE,
                egl::WINDOW_BIT,
                egl::RENDERABLE_TYPE,
                egl::OPENGL_ES2_BIT,
                egl::RED_SIZE,
                8,
                egl::GREEN_SIZE,
                8,
                egl::BLUE_SIZE,
                8,
                egl::SAMPLES,
                samples,
                egl::NONE,
            ];
            let mut found = Vec::with_capacity(64);
            egl.choose_config(display, &attribs, &mut found).ok()?;
            // Opaque if there is one: compositors skip blending the wallpaper.
            let opaque = found.iter().copied().find(|&c| {
                egl.get_config_attrib(display, c, egl::ALPHA_SIZE) == Ok(0)
                    && egl.get_config_attrib(display, c, egl::RED_SIZE) == Ok(8)
            });
            opaque.or(found.first().copied())
        };
        let config = choose(4)
            .or_else(|| choose(0))
            .ok_or("OpenGL: no usable config")?;
        let context = egl
            .create_context(
                display,
                config,
                None,
                &[egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE],
            )
            .map_err(|e| err("no context", &e))?;
        Ok(Self {
            egl,
            display,
            config,
            context,
        })
    }

    /// The X visual windows need, to match the config.
    pub fn visual_id(&self) -> u64 {
        self.egl
            .get_config_attrib(self.display, self.config, egl::NATIVE_VISUAL_ID)
            .unwrap_or(0) as u64
    }

    /// # Safety
    /// `window` is a live native window of this display's platform, and outlives the surface.
    pub unsafe fn surface(&self, window: *mut c_void) -> Result<egl::Surface, String> {
        // SAFETY: the caller vouches for `window`.
        let s = unsafe {
            self.egl
                .create_window_surface(self.display, self.config, window, None)
        }
        .map_err(|e| format!("OpenGL: no surface: {e}"))?;
        self.current(s)?;
        // Frames are paced by our timer; waiting for vsync would block the main loop.
        let _ = self.egl.swap_interval(self.display, 0);
        Ok(s)
    }

    pub fn destroy_surface(&self, surface: egl::Surface) {
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, surface);
    }

    fn current(&self, s: egl::Surface) -> Result<(), String> {
        self.egl
            .make_current(self.display, Some(s), Some(s), Some(self.context))
            .map_err(|e| format!("OpenGL: {e}"))
    }
}

/// GL objects, made once a surface is current.
struct Objects {
    gl: glow::Context,
    program: glow::Program,
    size: Option<glow::UniformLocation>,
    buffer: glow::Buffer,
    atlas: glow::Texture,
}

/// A run of vertices drawn with one texture: the atlas, or a text texture.
struct Draw {
    start: usize,
    count: usize,
    text: Option<usize>,
}

struct TextTexture {
    key: (String, u32, u16),
    texture: glow::Texture,
    /// Size in points.
    size: (f32, f32),
}

pub struct Renderer {
    pub gl: Gl,
    objects: Option<Objects>,
    /// Pixels per point the glyphs are rasterized at.
    scale: f64,
    pango: pango::Context,
    font: pango::FontDescription,
    cell_w: f64,
    cell_h: f64,
    /// Space around each glyph's cell in its atlas slot, for glyphs that overhang.
    pad: f64,
    /// Atlas slot per character; None if it didn't fit.
    slots: HashMap<char, Option<P>>,
    next_slot: usize,
    bg: Rgb,
    /// Foreground color per brightness level.
    palette: [[f32; 4]; LEVELS],
    texts: Vec<TextTexture>,
    /// Vertices, `STRIDE` bytes each.
    vertices: Vec<f32>,
    draws: Vec<Draw>,
}

/// Palette index for a 0..=255 brightness.
fn level_index(brightness: u8) -> usize {
    (brightness as usize * LEVELS / 256).min(LEVELS - 1)
}

fn rgba(c: Rgb) -> [f32; 4] {
    [
        c.0 as f32 / 255.0,
        c.1 as f32 / 255.0,
        c.2 as f32 / 255.0,
        1.0,
    ]
}

/// `layout` drawn at (x, y) into a `w` x `h` coverage bitmap, rows packed.
fn rasterize(layout: &pango::Layout, x: f64, y: f64, w: usize, h: usize) -> Option<Vec<u8>> {
    let mut surface = cairo::ImageSurface::create(cairo::Format::A8, w as i32, h as i32).ok()?;
    {
        let cr = cairo::Context::new(&surface).ok()?;
        cr.move_to(x, y);
        pangocairo::functions::show_layout(&cr, layout);
    }
    let stride = surface.stride() as usize;
    let data = surface.data().ok()?;
    Some(
        data.chunks(stride)
            .take(h)
            .flat_map(|r| &r[..w])
            .copied()
            .collect(),
    )
}

/// Create an alpha texture; `data` holds `w * h` bytes, or None for a blank one.
fn texture(gl: &glow::Context, w: usize, h: usize, data: Option<&[u8]>) -> Option<glow::Texture> {
    // SAFETY: a context is current; `data` covers the texture.
    unsafe {
        let t = gl.create_texture().ok()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(t));
        for (k, v) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
        }
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::ALPHA as i32,
            w as i32,
            h as i32,
            0,
            glow::ALPHA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(data),
        );
        Some(t)
    }
}

impl Objects {
    fn new(egl: &Egl) -> Result<Self, String> {
        // SAFETY: a context is current, so its functions can be looked up and called.
        unsafe {
            let gl = glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |f| f as *const c_void)
            });
            let program = gl.create_program()?;
            for (kind, source) in [
                (glow::VERTEX_SHADER, VERTEX),
                (glow::FRAGMENT_SHADER, FRAGMENT),
            ] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(shader, source);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    return Err(format!("shader: {}", gl.get_shader_info_log(shader)));
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader); // freed with the program
            }
            for (i, name) in ["pos", "uv", "color"].into_iter().enumerate() {
                gl.bind_attrib_location(program, i as u32, name);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(format!("shader: {}", gl.get_program_info_log(program)));
            }
            let size = gl.get_uniform_location(program, "size");
            let buffer = gl.create_buffer()?;
            let blank = vec![0; ATLAS * ATLAS];
            let atlas = texture(&gl, ATLAS, ATLAS, Some(&blank)).ok_or("cannot create texture")?;
            log!(
                "OpenGL: {} ({})",
                gl.get_parameter_string(glow::RENDERER),
                gl.get_parameter_string(glow::VERSION)
            );
            Ok(Self {
                gl,
                program,
                size,
                buffer,
                atlas,
            })
        }
    }
}

impl Renderer {
    /// `size` is the font's em height in points; `scale` the screens' highest pixels per point.
    pub fn new(gl: Gl, family: &str, size: f64, scale: f64) -> Self {
        let map = pangocairo::FontMap::default();
        let mut r = Self {
            gl,
            objects: None,
            scale,
            pango: map.create_context(),
            font: pango::FontDescription::new(),
            cell_w: 1.0,
            cell_h: 1.0,
            pad: 0.0,
            slots: HashMap::new(),
            next_slot: 0,
            bg: Rgb(0, 0, 0),
            palette: [[0.0; 4]; LEVELS],
            texts: Vec::new(),
            vertices: Vec::new(),
            draws: Vec::new(),
        };
        r.set_font(family, size, scale);
        r
    }

    /// New grid font, size or screen scale: re-measure and start a fresh atlas.
    pub fn set_font(&mut self, family: &str, size: f64, scale: f64) {
        self.scale = scale.max(1.0);
        let mut font = pango::FontDescription::new();
        // The alias last, so a missing font falls back to a monospaced one.
        font.set_family(&format!("{family},monospace"));
        font.set_absolute_size(size * self.scale * pango::SCALE as f64);
        self.font = font;
        let (w, h) = self.layout("M", &self.font).size();
        let px = |v: i32| v as f64 / pango::SCALE as f64 / self.scale;
        self.cell_w = px(w).max(1.0);
        self.cell_h = px(h).ceil().max(1.0);
        self.pad = (self.cell_h * 0.25).ceil();
        self.slots.clear();
        self.next_slot = 0;
        self.clear_texts();
    }

    fn clear_texts(&mut self) {
        if let Some(o) = &self.objects {
            for t in self.texts.drain(..) {
                // SAFETY: a texture of this context, which stays current after a frame.
                unsafe { o.gl.delete_texture(t.texture) };
            }
        }
    }

    fn layout(&self, text: &str, font: &pango::FontDescription) -> pango::Layout {
        let layout = pango::Layout::new(&self.pango);
        layout.set_font_description(Some(font));
        layout.set_text(text);
        layout
    }

    /// Background and three stops (dim to bright) under a veil of opacity `glass`.
    pub fn set_colors(&mut self, bg: Rgb, stops: &[Rgb; 3], glass: f32) {
        self.bg = theme::frost(bg, bg, glass);
        for (slot, c) in self
            .palette
            .iter_mut()
            .zip(theme::gradient(bg, stops, LEVELS))
        {
            *slot = rgba(theme::frost(c, bg, glass));
        }
    }

    /// Cell size in points.
    pub fn cell_size(&self) -> (f64, f64) {
        (self.cell_w, self.cell_h)
    }

    /// Slot size in pixels.
    fn slot_px(&self) -> (usize, usize) {
        (
            ((self.cell_w + 2.0 * self.pad) * self.scale).ceil() as usize,
            ((self.cell_h + 2.0 * self.pad) * self.scale).ceil() as usize,
        )
    }

    /// Atlas position (normalized) of `ch`, rasterizing it on first use.
    fn slot(&mut self, ch: char) -> Option<P> {
        if let Some(&s) = self.slots.get(&ch) {
            return s;
        }
        let (sw, sh) = self.slot_px();
        let per_row = (ATLAS / sw.max(1)).max(1);
        let n = self.next_slot;
        let (x, y) = ((n % per_row) * sw, (n / per_row) * sh);
        let slot = if x + sw <= ATLAS && y + sh <= ATLAS {
            self.upload_glyph(ch, x, y, sw, sh)
        } else {
            log!("render: glyph atlas full");
            None
        };
        if slot.is_some() {
            self.next_slot += 1;
        }
        self.slots.insert(ch, slot);
        slot
    }

    fn upload_glyph(&self, ch: char, x: usize, y: usize, w: usize, h: usize) -> Option<P> {
        let o = self.objects.as_ref()?;
        let pad = self.pad * self.scale;
        let layout = self.layout(ch.encode_utf8(&mut [0; 4]), &self.font);
        // A substitute font may sit on another baseline than the grid's.
        let base = self.layout("M", &self.font).baseline();
        let dy = (base - layout.baseline()) as f64 / pango::SCALE as f64;
        let data = rasterize(&layout, pad, pad + dy, w, h)?;
        // SAFETY: a context is current; the region lies in the atlas and `data` covers it.
        unsafe {
            o.gl.bind_texture(glow::TEXTURE_2D, Some(o.atlas));
            o.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            o.gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                x as i32,
                y as i32,
                w as i32,
                h as i32,
                glow::ALPHA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&data)),
            );
        }
        Some((x as f32 / ATLAS as f32, y as f32 / ATLAS as f32))
    }

    /// Index into `texts` for this text, rasterizing it if new.
    fn text(&mut self, text: &str, size: f32, weight: u16) -> Option<usize> {
        let key = (text.to_string(), size.to_bits(), weight);
        if let Some(i) = self.texts.iter().position(|t| t.key == key) {
            return Some(i);
        }
        let mut font = pango::FontDescription::new();
        font.set_family("sans-serif");
        font.set_weight(if weight < 400 {
            pango::Weight::Light
        } else {
            pango::Weight::Normal
        });
        font.set_absolute_size(size.max(1.0) as f64 * self.scale * pango::SCALE as f64);
        let layout = self.layout(text, &font);
        let (w, h) = layout.pixel_size();
        let (w, h) = (w.max(1) as usize, h.max(1) as usize);
        let data = rasterize(&layout, 0.0, 0.0, w, h)?;
        let gl = &self.objects.as_ref()?.gl;
        let texture = texture(gl, w, h, Some(&data))?;
        // The frame being built may use the newest few; the clock draws two.
        if self.texts.len() >= TEXT_CACHE {
            let old = self.texts.remove(0);
            // SAFETY: a texture of the current context.
            unsafe { gl.delete_texture(old.texture) };
        }
        self.texts.push(TextTexture {
            key,
            texture,
            size: (
                (w as f64 / self.scale) as f32,
                (h as f64 / self.scale) as f32,
            ),
        });
        Some(self.texts.len() - 1)
    }

    fn vertex(&mut self, p: P, uv: P, c: [f32; 4]) {
        self.vertices
            .extend([p.0, p.1, uv.0, uv.1, c[0], c[1], c[2], c[3]]);
    }

    fn count(&self) -> usize {
        self.vertices.len() * 4 / STRIDE as usize
    }

    fn quad(&mut self, corners: [P; 4], uv: [P; 4], color: [f32; 4]) {
        for i in [0, 1, 2, 2, 1, 3] {
            self.vertex(corners[i], uv[i], color);
        }
    }

    fn triangle(&mut self, p: [P; 3], color: [f32; 4]) {
        for q in p {
            self.vertex(q, (-1.0, -1.0), color);
        }
    }

    /// A segment `width` points wide; `extend` adds half the width at each end, closing
    /// the gap at a joint. Lines thinner than a pixel fade instead of thinning.
    fn segment(
        &mut self,
        a: P,
        b: P,
        width: f32,
        color: [f32; 4],
        extend: (bool, bool),
        scale: f32,
    ) {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = dx.hypot(dy);
        if len < 1e-4 {
            return;
        }
        let mut color = color;
        color[3] *= (width * scale).min(1.0);
        let half = width.max(1.0 / scale) / 2.0;
        let (ux, uy) = (dx / len, dy / len);
        let (nx, ny) = (-uy * half, ux * half);
        let ea = if extend.0 { half } else { 0.0 };
        let eb = if extend.1 { half } else { 0.0 };
        let a = (a.0 - ux * ea, a.1 - uy * ea);
        let b = (b.0 + ux * eb, b.1 + uy * eb);
        self.quad(
            [
                (a.0 + nx, a.1 + ny),
                (a.0 - nx, a.1 - ny),
                (b.0 + nx, b.1 + ny),
                (b.0 - nx, b.1 - ny),
            ],
            [(-1.0, -1.0); 4],
            color,
        );
    }

    fn polyline(&mut self, points: &[P], closed: bool, width: f32, color: [f32; 4], scale: f32) {
        let n = points.len();
        for i in 1..n {
            let joined = (i > 1 || closed, i < n - 1 || closed);
            self.segment(points[i - 1], points[i], width, color, joined, scale);
        }
    }

    /// Fill `vertices` and `draws` for one frame.
    fn build(&mut self, grid: &Grid, shapes: &[Shape], scale: f64) {
        self.vertices.clear();
        self.draws.clear();
        let (sw, sh) = self.slot_px();
        let (uw, uh) = (sw as f32 / ATLAS as f32, sh as f32 / ATLAS as f32);
        let (qw, qh) = (
            (sw as f64 / self.scale) as f32,
            (sh as f64 / self.scale) as f32,
        );
        let snap = |v: f64| ((v * scale).round() / scale) as f32;
        for y in 0..grid.rows() {
            for (x, cell) in grid.row(y).iter().enumerate() {
                if cell.brightness == 0 || cell.ch == ' ' {
                    continue;
                }
                let Some((u, v)) = self.slot(cell.ch) else {
                    continue;
                };
                // Pixel-aligned, so glyphs sample their atlas texels exactly.
                let x0 = snap(x as f64 * self.cell_w - self.pad);
                let y0 = snap(y as f64 * self.cell_h - self.pad);
                let color = self.palette[level_index(cell.brightness)];
                self.quad(
                    [(x0, y0), (x0, y0 + qh), (x0 + qw, y0), (x0 + qw, y0 + qh)],
                    [(u, v), (u, v + uh), (u + uw, v), (u + uw, v + uh)],
                    color,
                );
            }
        }
        let s = scale as f32;
        let mut start = 0;
        for (i, shape) in shapes.iter().enumerate() {
            match *shape {
                Shape::Line { a, b, width, level } if level > 0 => {
                    // Joints with the neighboring lines get no gap.
                    let prev = i.checked_sub(1).and_then(|j| shapes.get(j));
                    let joined_a = matches!(prev, Some(Shape::Line { b: pb, .. }) if *pb == a);
                    let joined_b =
                        matches!(shapes.get(i + 1), Some(Shape::Line { a: na, .. }) if *na == b);
                    let color = self.palette[level_index(level)];
                    self.segment(a, b, width, color, (joined_a, joined_b), s);
                }
                Shape::Curve {
                    ref points,
                    width,
                    level,
                } if level > 0 && points.len() >= 2 => {
                    let (flat, closed) = flatten(points, s);
                    let color = self.palette[level_index(level)];
                    self.polyline(&flat, closed, width, color, s);
                }
                Shape::Circle { c, r, fill, level } if level > 0 => {
                    let color = self.palette[level_index(level)];
                    let ring = circle_points(c, r, s);
                    if fill {
                        for w in ring.windows(2) {
                            self.triangle([c, w[0], w[1]], color);
                        }
                    } else {
                        self.polyline(&ring, true, 1.0, color, s);
                    }
                }
                Shape::Polygon { ref points, level } if level > 0 && points.len() >= 3 => {
                    // A fan, so convex polygons only (all the animations draw).
                    let color = self.palette[level_index(level)];
                    for w in points[1..].windows(2) {
                        self.triangle([points[0], w[0], w[1]], color);
                    }
                }
                Shape::Text {
                    c,
                    size,
                    weight,
                    ref text,
                    level,
                } if level > 0 => {
                    let Some(t) = self.text(text, size, weight) else {
                        continue;
                    };
                    // Close the run so far; the text gets its own draw.
                    let begin = self.count();
                    self.draws.push(Draw {
                        start,
                        count: begin - start,
                        text: None,
                    });
                    let (w, h) = self.texts[t].size;
                    let (x0, y0) = (snap((c.0 - w / 2.0) as f64), snap((c.1 - h / 2.0) as f64));
                    let color = self.palette[level_index(level)];
                    self.quad(
                        [(x0, y0), (x0, y0 + h), (x0 + w, y0), (x0 + w, y0 + h)],
                        [(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)],
                        color,
                    );
                    self.draws.push(Draw {
                        start: begin,
                        count: 6,
                        text: Some(t),
                    });
                    start = self.count();
                }
                _ => {} // level 0 is invisible
            }
        }
        self.draws.push(Draw {
            start,
            count: self.count() - start,
            text: None,
        });
    }

    /// Draw `grid` then `shapes` to `surface`, `size` points at `scale` px per point.
    pub fn paint(
        &mut self,
        surface: egl::Surface,
        size: (f64, f64),
        scale: f64,
        grid: &Grid,
        shapes: &[Shape],
    ) -> Result<(), String> {
        self.gl.current(surface)?;
        if self.objects.is_none() {
            self.objects = Some(Objects::new(&self.gl.egl)?);
        }
        self.build(grid, shapes, scale);
        let Some(o) = &self.objects else {
            return Ok(());
        };
        let gl = &o.gl;
        let bg = rgba(self.bg);
        // SAFETY: the context is current; `f32`s are plain bytes; attribute offsets match
        // `vertex` and every draw's range lies in the buffer.
        unsafe {
            gl.viewport(
                0,
                0,
                (size.0 * scale).round() as i32,
                (size.1 * scale).round() as i32,
            );
            gl.clear_color(bg[0], bg[1], bg[2], 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            if !self.vertices.is_empty() {
                gl.use_program(Some(o.program));
                gl.uniform_2_f32(o.size.as_ref(), size.0 as f32, size.1 as f32);
                // Premultiplied alpha, for lines thinner than a pixel.
                gl.enable(glow::BLEND);
                gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(o.buffer));
                let bytes = std::slice::from_raw_parts(
                    self.vertices.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(self.vertices.as_slice()),
                );
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
                for (i, count, offset) in [(0, 2, 0), (1, 2, 8), (2, 4, 16)] {
                    gl.enable_vertex_attrib_array(i);
                    gl.vertex_attrib_pointer_f32(i, count, glow::FLOAT, false, STRIDE, offset);
                }
                for d in self.draws.iter().filter(|d| d.count > 0) {
                    let texture = d.text.map_or(o.atlas, |t| self.texts[t].texture);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    gl.draw_arrays(glow::TRIANGLES, d.start as i32, d.count as i32);
                }
            }
        }
        self.gl
            .egl
            .swap_buffers(self.gl.display, surface)
            .map_err(|e| format!("OpenGL: {e}"))
    }
}

/// Points around a circle, about one per 2 px of circumference; the first repeats.
fn circle_points(c: P, r: f32, scale: f32) -> Vec<P> {
    let n = (r * scale * std::f32::consts::PI).clamp(8.0, 96.0) as usize;
    (0..=n)
        .map(|i| {
            let a = i as f32 / n as f32 * std::f32::consts::TAU;
            (c.0 + r * a.cos(), c.1 + r * a.sin())
        })
        .collect()
}

/// The smooth curve through `points` as a polyline, about one segment per 6 px, and whether
/// it's closed.
fn flatten(points: &[P], scale: f32) -> (Vec<P>, bool) {
    let (segments, closed) = crate::shape::catmull_rom(points);
    let mut flat = vec![points[0]];
    let mut p0 = points[0];
    for seg in segments {
        let d = |a: P, b: P| (b.0 - a.0).hypot(b.1 - a.1);
        let length = d(p0, seg[0]) + d(seg[0], seg[1]) + d(seg[1], seg[2]);
        let steps = ((length * scale / 6.0).ceil() as usize).clamp(1, 32);
        for k in 1..=steps {
            let t = k as f32 / steps as f32;
            let m = 1.0 - t;
            let w = [m * m * m, 3.0 * m * m * t, 3.0 * m * t * t, t * t * t];
            flat.push((
                w[0] * p0.0 + w[1] * seg[0].0 + w[2] * seg[1].0 + w[3] * seg[2].0,
                w[0] * p0.1 + w[1] * seg[0].1 + w[2] * seg[1].1 + w[3] * seg[2].1,
            ));
        }
        p0 = seg[2];
    }
    (flat, closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curves_flatten_through_their_points() {
        let pts = [(0.0, 0.0), (40.0, 20.0), (80.0, 0.0)];
        let (flat, closed) = flatten(&pts, 1.0);
        assert!(!closed && flat.len() > pts.len());
        for p in pts {
            assert!(flat.iter().any(|q| (q.0 - p.0).hypot(q.1 - p.1) < 1e-3));
        }
        let ring = circle_points((5.0, 5.0), 10.0, 1.0);
        assert!(ring
            .iter()
            .all(|p| ((p.0 - 5.0).hypot(p.1 - 5.0) - 10.0).abs() < 1e-3));
    }

    #[test]
    fn brightness_maps_onto_every_level() {
        assert_eq!((level_index(0), level_index(255)), (0, LEVELS - 1));
    }
}
