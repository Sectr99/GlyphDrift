# Glyphdrift: Design Notes

How the app works and why. For what it does and how to use it, see the [README](README.md).

## Goals

- A live wallpaper that can run all day: low CPU, pauses itself, no surprises
- One small portable exe (or app on macOS): no installer, no admin rights, offline unless the user asks to check for or install an update
- Boring, auditable code: few dependencies (`windows`, `serde`, `toml_edit`; on macOS the `objc2` framework bindings; on Linux GTK, OpenGL, X11 and Wayland bindings), minimal `unsafe`, each block with a `// SAFETY:` note

## Layout

```
src/
├── main.rs, lib.rs   entry point; module list
├── app.rs            wallpaper window, frame loop, settings plumbing, lifecycle
├── lockscreen.rs     Show on lock screen: setting and restoring the lock screen picture
├── saver.rs          screen saver: arguments, install, keeping the .scr current
├── desktop/          attaching behind the desktop icons
├── render/           Direct2D + DirectWrite renderer
├── anim/             Animation trait and the 23 animations
├── settings.rs       the settings window: Win32 controls drawn in the Bench design system
├── bench.rs          Bench tokens (colors, sizes) and the style x appearance look, both hosts
├── tray/             notification-area icon and menu
├── config/           TOML config: load, validate, save, migrate
├── theme.rs          color themes and the readability veil
├── power/            pausing: fullscreen apps, battery saver, a locked session, display off
├── update.rs         Check for updates… and installing one: download, verify, swap, restart
├── autostart.rs      Start with Windows (per-user Run key)
├── log.rs            glyphdrift.log next to the config (both hosts)
├── grid.rs, shape.rs what animations draw into
├── icon.rs           the icon shape, shared with build.rs
├── ui.rs             settings shared by both hosts: tweak ids, sliders, hints, grouped lists
├── engine.rs         settings logic shared by both hosts: apply a setting, what a config edit
│                     affects, frame rate, hover text; reports changes for the host to act on
├── macos/            the macOS host (see below)
└── linux/            the Linux host (see below)
build.rs              embeds the manifest, icon and version info (no rc.exe)
macos/                Info.plists and bundle.sh for Glyphdrift.app and Glyphdrift.saver
linux/                desktop entry, package.sh, install.sh, the GNOME Shell extension, and the Plasma wallpaper and KWin script
saver/                the macOS screen saver: a ScreenSaverView over the macOS renderer
web/                  the animations as WebAssembly, for the website
examples/             macos_iconset: the app icon for bundle.sh
site/                 glyphdrift.com, deployed by Cloudflare Pages
```

The core (`anim`, `grid`, `config`, `theme`, `icon`, `shape`, `ui`, `engine`) is portable and unit-tested on any platform; Windows host code is `cfg(windows)`, macOS host code `cfg(target_os = "macos")`, Linux host code `cfg(target_os = "linux")`. The hosts share no platform code, so a change to one can't break the other's build, and both can be checked from one machine (see the README).

## Desktop embedding

`desktop` asks Progman (undocumented message `0x052C`) to create a WorkerW behind the icons, then picks a parent:

- **Windows 11 24H2+:** Progman hosts the icons and has `WS_EX_NOREDIRECTIONBITMAP`, so only layered children render. The wallpaper is a layered child of Progman, kept directly below the icon view. This needs the manifest's Windows 10 `supportedOS` entry.
- **Windows 10 and earlier 11:** the WorkerW that follows the one hosting the icons.

The window spans the virtual screen. `WM_DISPLAYCHANGE` only reaches top-level windows, and Explorer resizes our parent around then, so the once-a-second check compares `desktop::layout()` (virtual screen and primary size) with the last fit and refits on any change: resolution, a monitor added, removed or split. Explorer restarts are detected (parent gone) and re-attached; the tray icon is re-added on `TaskbarCreated`.

## Frame loop

- A high-resolution waitable timer (Windows 10 1803+) drives frames through `MsgWaitForMultipleObjectsEx`; plain `WM_TIMER` would round 33 ms up to the 15.6 ms system tick.
- Modal loops (scrollbar drags, window moves, the tray menu) bypass our message pump, so a fallback `WM_TIMER` at the frame rate draws frames only while the pump is stalled.
- Once a second: config hot reload (file mtime) and pause checks. While paused, the timer drops to 1 Hz and only the clock is kept current.

## Animations

```rust
pub trait Animation {
    fn name(&self) -> &'static str;
    fn warm(&self) -> bool { false }          // use the theme's warm gradient
    fn fps(&self) -> u32 { 24 }               // the Auto frame rate
    fn init(&mut self, size: Size, seed: u64);
    fn update(&mut self, dt: f32);
    fn render(&self, grid: &mut Grid) {..}    // character cells
    fn draw(&self, out: &mut Vec<Shape>) {}   // vector shapes on top
    fn set_clock(&mut self, _: Option<&[String; 2]>) {}
}
```

- **Scale:** `Size::focus` is the primary monitor within the window. `focus.unit()` (its smaller side times Overall scale) sizes everything; `object_unit()` adds Object scale for centered objects. Full-bleed animations fill the window, centered ones center on the focus, so multiple monitors neither split an object nor shrink features.
- **Determinism:** frames depend only on the seed and elapsed time, which keeps tests exact.
- **Groups:** ASCII (grid only), Graphics, Loops (line art, frames are pure functions of `t`), Fluid and Contour (marching squares over noise fields; some add ASCII shading under the lines).

## Rendering

- A Direct2D DC render target draws into the `WM_PAINT` DC, which works for the layered child.
- Each brightness level's glyphs go out in one `DrawGlyphRun`, so the grid costs at most 16 draw calls.
- Shapes (lines, circles, polygons, text) follow; runs of identical consecutive lines become one path.
- A theme is a 16-step gradient from the background through three stops. The readability veil is baked into that palette, so it costs nothing.

**Performance findings** (from the October 2026 pass):

- The CPU cost of line-heavy animations is Direct2D tessellating segments, about 0.5 µs each, whether drawn singly or batched. What helps is fewer segments and fewer frames: contour grids and dot spacings have pixel floors (`MIN_CELL`), so small scales don't multiply the work, and Contour and Fluid default to 20 fps.
- Hardware mode made no difference; the target already uses the GPU.
- `cargo test --release frame_cost -- --ignored --nocapture` times every animation at 3440×1440; `GLYPHDRIFT_SCALE=0.5` tests small scales.

At the default scale, the ASCII and loop animations use under 1% CPU on an 8-thread machine, contour and fluid ones 1–3%, and Dune ripples about 4.5%.

## Lock screen and screen saver

- **Show on lock screen** (`lockscreen.rs`, `App::sync_lock_screen`): Windows doesn't let apps draw on the lock screen, but the WinRT `LockScreen.SetImageFileAsync` works without package identity, so the picture becomes a still frame: the current animation state redrawn without the clock (the lock screen has its own) by `Renderer::render_png`, which draws through the same `draw` as `WM_PAINT` into a WIC bitmap, cropped to the primary monitor, and encodes a PNG. A change marks the frame due and the once-a-second check redraws it, so slider drags settle first, plus every 5 minutes. Windows ignores a new picture with the current file name, so frames alternate between `lock-screen-0.png` and `lock-screen-1.png`. The WinRT calls block, so they run in order on one MTA worker thread. Before the first frame, the user's picture (`LockScreen.OriginalImageFile`) goes into `lock-screen-original.txt`; turning the option off sets it back and deletes the note. Quitting leaves the frame: Windows keeps its own copy, and the frame would otherwise flip back and forth at every sign-in.
- **Updates** (`update.rs`): **Check for updates…** reads GitHub's latest-release API and compares its tag with `CARGO_PKG_VERSION`. A click on the "available" notification installs it on a background thread: download that release's `SHA256SUMS.txt` and `glyphdrift.exe` (WinRT `HttpClient`), check the exe's SHA-256 (CNG's `BCryptHash`) and its `MZ` header, write it as `glyphdrift.exe.new`, rename the running exe to `.exe.old` (a running image can be renamed but not overwritten) and the new one into its place, putting the old one back if that fails. The wallpaper then quits and, after its message loop ends, closes its single-instance mutex and starts the new exe, which therefore starts as the only copy whatever its version; it deletes `.exe.old` at startup. The checksum catches a corrupt or truncated download; it comes from the same release, so it doesn't prove who published it (the exe isn't code-signed). Installing needs write access to the exe's folder; if that fails, the notification offers the download page instead.
- **Screen saver** (`saver.rs`): the same exe, copied to `%LOCALAPPDATA%\Glyphdrift\Glyphdrift.scr` (local, not roaming: it's a 1 MB binary) and handed to the shell's `install` verb, which selects it and opens Screen Saver Settings. The copy is a plain read and write, so a download mark on the exe doesn't follow and warn at every start. `main` maps Windows' arguments to a `Mode`: `/s` runs the normal frame loop in a topmost popup over the virtual screen, with no cursor, closing on a key, click, wheel, deactivation or a mouse move of more than 4 px (Windows sends a move as the window appears); `/p <hwnd>` runs it in a child of the Settings preview, focused on the whole window with the font shrunk by the preview's share of the screen width, and exits when the preview is destroyed; `/c`, or no arguments as a `.scr`, opens the running wallpaper's settings (or explains where they are). The screen saver skips the single-instance check, tray, config migration, lock screen, auto-pause (it is the fullscreen app) and config reload. At startup the wallpaper rewrites an installed `.scr` that differs from itself, so updates reach it.

## Settings, tray and messages

The settings window follows the Bench design system (github.com/Sectr99/bench-design-system): two 372px columns at 96 DPI (animation and theme; motion, size, behaviour, appearance), Bench's spacing steps, a footer band on `chrome`, and the user's choice of style (Native, Instrument) and appearance (Match system, Light, Dark), saved under `[settings]`. Every control is a standard one (combobox, listbox, trackbar, checkbox as a switch row, radio, button), so tab order, arrow keys, Space and screen readers behave as usual; only painting is ours: owner-draw for the lists and dropdown rows, `NM_CUSTOMDRAW` for trackbars and buttons, a subclass for the closed dropdown field, Direct2D on a DC render target for anti-aliased shapes, GDI for text. Focus rings follow Windows' keyboard cues (shown after keyboard use, like `:focus-visible`); trackbars are kept from drawing their own dotted focus box. Windows 11 colors the title bar `chrome` through DWM. A change of look rebuilds the controls and resizes the window (Instrument is denser), keeping focus on the same control. Bench has no slider component, so the slider is built from its parts: a `border-control` track, an `accent` fill and a field-colored thumb ringed in accent.

The settings window and tray talk to the wallpaper window with `WM_APP` messages, so all state lives in `App`:

| Message | Purpose |
|---|---|
| `+2` | toggle pause |
| `+3`, `+4` | set animation, theme (WPARAM = index) |
| `+5` | get animation and theme indices |
| `+9`, `+10` | set / get a tweak (speed, fps, readability, scales, clock); value × 1000 |
| `+11` | to the tray window: open settings (from a second launch) |
| `+12` | to the settings window: refresh after a tray or config change (and rebuild if the look changed) |
| `+13` | save the tweaks whose ids are set bits of WPARAM, in one write (Reset) |
| `+14` | to the tray window: an update check's outcome (LPARAM = a boxed `update::Outcome`) |
| `+15` | to the tray window: an update install's result (LPARAM = a boxed `Result<PathBuf, String>`) |

The tray's menu commands go through `WM_COMMAND` (the menu returns its choice with `TPM_RETURNCMD` and the tray hands it to the same handler), so they can also be posted.

A named mutex keeps one instance; a second launch opens the first one's settings.

## Configuration

- `%APPDATA%\Glyphdrift\config.toml`, edited with `toml_edit` so hand-written comments survive.
- Invalid values are clamped or defaulted with a logged warning, never a failed start.
- The file is created on first launch, which also marks the first-run notification as shown.

## Security

- No telemetry or accounts. The only network requests are for updates (Windows), made when the user asks: **Check for updates…** is one HTTPS GET of GitHub's latest-release API, and clicking the notification to update downloads that release's `SHA256SUMS.txt` and `glyphdrift.exe`.
- Runs as the user; the only registry write is the optional Run entry.
- The exe isn't code-signed yet, so SmartScreen warns on first run; releases list SHA-256 checksums.

## macOS host

`src/macos/` mirrors the Windows modules: `mod.rs` (app state, frame timer, lifecycle), `desktop.rs`, `render.rs`, `menu.rs`, `settings.rs`, `power.rs`, `autostart.rs`. Everything runs on the main thread; AppKit callbacks reach the state through `with_app`, which skips re-entrant calls instead of panicking.

- **Desktop:** a borderless window per screen at `kCGDesktopWindowLevel`, above the desktop picture and below Finder's icons, ignoring the mouse, on all Spaces and stationary in Mission Control. Each screen has its own animation instance, focused on that screen. Screens are rebuilt on `applicationDidChangeScreenParameters:`.
- **Units:** points, not pixels; the font size is in points, so 16 px on Windows and 16 pt here look the same size.
- **Frame loop:** an `NSTimer` in the common run loop modes, so it keeps firing while a menu is open or a slider is dragged (Windows needs its fallback `WM_TIMER` for this). Once a second: config hot reload and pause checks.
- **Pausing:** per window via `occlusionState`, which covers fullscreen Spaces, windows over the whole desktop and the lock screen; Low Power Mode stands in for battery saver.
- **Rendering:** Metal with 4x MSAA. Core Graphics came first, but CPU stroking cost 40-140 ms a frame for the contour animations at Retina sizes. Now everything is triangles in one vertex format: grid cells sample a glyph atlas (Core Text rasterizes each character once), lines and flattened curves are a quad per segment with overlapping joints, circles and polygons are fans (polygons must be convex), and text shapes are cached textures. Lines thinner than a pixel fade instead of thinning, like Direct2D coverage. The CPU side is under 1.5 ms a frame for every animation; the MSAA buffer is memoryless on Apple GPUs.
- **Menu bar and settings:** an `NSStatusItem` whose menu is rebuilt in `menuNeedsUpdate:`; the settings window has the Windows layout in standard AppKit controls, colored from `bench.rs` where AppKit allows (sliders take the Bench accent through `trackFillColor`; `NSSwitch` and radios keep the system accent), with the theme list an `NSTableView` whose `BenchRowView` draws Bench's selected row. It saves slider values on mouse-up and is rebuilt when the style or appearance changes.
- **Single instance:** `try_lock` on a lock file next to the config; a second launch posts a distributed notification that opens the first one's settings. Reopening the app from Finder does the same through `applicationShouldHandleReopen:`.
- **Open at Login:** a per-user LaunchAgent pointing at this executable, compared exactly like the Windows Run entry.
- **Match menu bar to theme** (`picture.rs`): macOS backs the menu bar with a pale frosted strip wherever a window lies under it, desktop-level windows included, but leaves it clear over the desktop picture. The fix needs both halves: the wallpaper windows stop at `visibleFrame`'s top, and the picture becomes a solid PNG in the theme background (a new file name per color, or macOS keeps the cached one). The user's picture and scaling options are written to `desktop-pictures.txt` before anything changes, restored on turning off, in `applicationWillTerminate:`, or on the next launch after a crash. The check runs once a second, which also debounces slider drags and catches other Spaces, new screens and pictures the user picks meanwhile (they become the new originals).
- **Show on lock screen** (`picture.rs`, `App::sync_picture`): the lock screen shows the desktop picture, never app windows, so the picture becomes a still frame: each surface's current animation state redrawn without the clock, offscreen through `render::render_offscreen` at the screen's full pixel size, with a theme-colored strip behind the menu bar when the windows stop below it. A change marks the frame due and the once-a-second check redraws it (so slider drags settle first), plus every 5 minutes. Frames are `lock-screen-<screen>-<time>.png` (a new name makes macOS reload); the user's picture is recorded and restored exactly as for Match menu bar to theme, which shares the code and recognizes both file kinds as its own. Third-party apps can't animate the lock screen through public APIs; the screen saver below is the supported animated option.
- **Screen saver** (`saver/`, `macos/saver.rs`): a workspace member built as a `cdylib`, which `bundle.sh` wraps as `Glyphdrift.saver` inside the app's Resources (signed first, as nested code). `GlyphdriftSaverView`, a `ScreenSaverView` subclass, is registered from a `__mod_init_func` entry as the bundle loads, since the host looks up `NSPrincipalClass` by name and `define_class!` registers lazily. Each view (one per screen, plus System Settings' preview, whose font shrinks by the preview's share of the screen width) builds its own `Renderer` and animation in `startAnimation`, reading the app's config each time. The host, legacyScreenSaver, is sandboxed with `HOME` pointing into its container but may read any file, so the config path comes from `getpwuid`. Since Sonoma the host may skip `stopAnimation`, keeps old views alive and paces `animateOneFrame` unevenly, so the view runs its own timer and, on the `com.apple.screensaver.willstop` distributed notification, stops and exits the host process two seconds later (Aerial's workaround); macOS starts a fresh one next time. The app's **Install Screen Saver…** opens the bundled copy, so macOS's installer handles placement; at launch, `saver::update` replaces a user-installed copy whose executable differs, copying beside it and swapping.

At 3456x2234 on an M1 Pro, `ps` shows about 5% of one core for Matrix rain and 13-20% of one core for the contour and fluid animations, most of it the shared animation math: 0.5-2% of the whole CPU, in line with Windows.

## Linux host

`src/linux/` mirrors the macOS modules. Everything runs on GLib's main loop on the main thread; callbacks reach the state through `with_app`, which skips re-entrant calls. GTK brings the main loop, D-Bus and fonts too, so the tray, power and single-instance code need no other libraries. X11, EGL and Wayland are loaded at run time.

- **Desktop:** there's no one way to be a wallpaper on Linux. `layer.rs` puts a background-layer surface on each output where the compositor has `wlr-layer-shell`; otherwise `x11.rs` makes a `_NET_WM_WINDOW_TYPE_DESKTOP` window per monitor. Both have an empty input region, so clicks reach the desktop. Screens are compared once a second and the windows rebuilt on any change.
- **GNOME:** it has no wallpaper protocol, but Mutter keeps XWayland's desktop-type windows below the others, off the dock and out of the overview. Ubuntu's icons (the DING extension) are a desktop-type window too and lower themselves whenever a window opens or closes, which leaves the wallpaper on top of them; lowering ours from X11 stops working after the first time. So `linux/gnome-extension` lowers it from inside the shell on `restacked`, only when something else is below it, which settles at once. The window must not have `_NET_WM_STATE_BELOW`: Mutter then puts it in the layer *above* desktop windows. The extension also reports fullscreen windows, which X11 can't see on Wayland. It's installed only on request (`gnome.rs`), since it changes the user's shell settings.
- **Plasma:** it draws its wallpaper and icons in one opaque window, above our layer surface. `linux/plasma-wallpaper` is a wallpaper plugin that draws nothing and makes that window transparent. That only works before the window is first shown, since Qt never withdraws the opaque region it gave the compositor, hence the new login. `kde.rs` selects it through Plasma's scripting interface, only on request, and notes the previous plugins in `plasma-wallpaper` next to the config for `--restore`. KWin puts a new layer surface *above* the desktop while another window has the focus, and keeps asking for frames behind fullscreen windows, so `linux/kwin-script.js`, loaded while the app runs, raises the desktop again and reports fullscreen apps.
- **Rendering:** OpenGL ES 2 through EGL with 4x MSAA, with the macOS renderer's geometry and glyph atlas; Pango and Cairo rasterize the glyphs. The swap interval is 0, because waiting for vsync would block the main loop. On layer surfaces a frame is only drawn when the compositor asked for one, so covered screens cost nothing.
- **Pausing:** properties GIO caches from D-Bus: logind's `LockedHint`, Mutter's `PowerSaveMode` and the power profile.
- **Tray:** a StatusNotifierItem and `com.canonical.dbusmenu` menu, served directly (`tray.rs`).
- **Settings:** GTK 4 controls styled from `bench.rs`. GTK starts when the window first opens. Sliders save 400 ms after they stop moving; our own saves don't trigger a config reload, which could undo a slider still being dragged.
- **Single instance:** the bus name `com.sectr99.Glyphdrift`; a second launch calls `OpenSettings` on it with its activation token, without which Wayland wouldn't give the window focus.

At 3440x1440 on an 8-thread machine with an NVIDIA GPU, most animations take 1-9% of one core and Dune ripples 28% (3.5% of the CPU), with about 135 MB of memory, most of it the driver's; the settings window adds about 100 MB once opened.

## Testing

- Unit tests: config parsing, contours, noise, slider mapping, grouped lists, determinism and bounds for every animation (including a 4K run that once caught a never-ending loop).
- macOS: `cargo test --release snapshots -- --ignored --nocapture` draws every animation through the Metal renderer offscreen, times the CPU side and writes PNGs to `target/snapshots`.
- Website live previews: `web/` builds the portable core to WebAssembly with a plain C ABI (no bindings generator, no extra dependencies): JavaScript passes strings through `gd_alloc`, steps an animation and reads each frame back from linear memory (cells as `char | brightness << 21`, shapes as `f32` records, curves already as Bézier segments). `site/live.js` draws them on a canvas: grid rows as runs of same-colored text, then the shapes. Each card simulates its screenshot's scene (1200x750 px, same scale, theme and seed, 20 s warm-up), so the live frame picks up where the still left off; the clock shows the visitor's local time. Cards are drawn in the theme picked on the page (recolored in place when it changes) and move only while hovered or keyboard-focused, at half speed; the viewer moves while open. One animation runs at a time, at its own rate: with several running at once the contour ones were too heavy for a page. Reduced motion keeps the drawn frames still; without WebAssembly the screenshots stay. The header runs Topographic drift the same way, at the app's own speed and from a random seed per visit, flowing around the logo box through `Animation::set_keep_clear` (the box the clock normally reserves, without the clock). It replaced a separate JavaScript port, so the header can't drift from the app.
- Website images: `glyphdrift --screenshots <dir>` (`src/macos/screenshots.rs`) renders the gallery and the Settings window offscreen (`render::render_offscreen`, `settings::render_offscreen`), so no screen capture and no personal content. Gallery images use 150% Overall scale (130% Object scale for Loops) to read as small cards, except Ripples, Wind and Flow field, which add drops, gusts or particles per cell or area and would look sparse. A disabled `NSSlider` draws its knob at the far left offscreen, so the Settings image shows a Loops animation, where every slider is enabled.
- Manual: Windows 10 and 11, multi-monitor, DPI, Explorer restart, fullscreen apps, battery saver. macOS so far: macOS 26 on Apple silicon, one Retina screen. Linux so far: GNOME 50 and Plasma 6.6 on Ubuntu 26.04, in headless sessions (`gnome-shell --headless --virtual-monitor`, `kwin_wayland --virtual`) with one and two monitors. Give those their own PID namespace (`bwrap --unshare-pid`): the icons extension kills every other copy of itself it finds in `/proc`, including the real desktop's.
