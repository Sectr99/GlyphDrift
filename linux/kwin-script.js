// Loaded into KWin while Glyphdrift runs on Plasma. A new layer surface goes above Plasma's
// desktop icons whenever another window has the focus, so put the desktop back on top of it;
// and tell the wallpaper when an app is fullscreen, which KWin doesn't otherwise show.

const APP = "com.sectr99.Glyphdrift";
const DESKTOP_LAYER = 0;

function isWallpaper(w) {
    return w.layer === DESKTOP_LAYER && w.resourceClass === "glyphdrift";
}

// Desktops stay in their layer, below every other window.
function raiseDesktops() {
    const windows = workspace.stackingOrder;
    const first = windows.findIndex(w => w.desktopWindow);
    if (first >= 0 && windows.slice(first).some(isWallpaper))
        windows.filter(w => w.desktopWindow).forEach(w => workspace.raiseWindow(w));
}

let reported = null;

function report() {
    const desktop = workspace.currentDesktop;
    const fullscreen = workspace.stackingOrder.some(w => w.fullScreen && !w.minimized &&
        !w.deleted && (w.onAllDesktops || w.desktops.includes(desktop)));
    if (fullscreen !== reported) {
        reported = fullscreen;
        callDBus(APP, "/com/sectr99/Glyphdrift", APP, "SetFullscreen", fullscreen);
    }
}

function watch(w) {
    w.fullScreenChanged.connect(report);
    w.minimizedChanged.connect(report);
    w.desktopsChanged.connect(report);
}

workspace.stackingOrder.forEach(watch);
workspace.windowAdded.connect(w => {
    watch(w);
    raiseDesktops();
    report();
});
workspace.windowRemoved.connect(report);
workspace.currentDesktopChanged.connect(report);
raiseDesktops();
report();
