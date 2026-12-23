// Companion to the Glyphdrift live wallpaper. GNOME has no way for an app to say "I am the
// wallpaper": the wallpaper is a desktop-type window, and Ubuntu's desktop icons, another
// one, lower themselves below it whenever a window opens or closes. So put it back at the
// bottom whenever the order changes, and tell it when an app is fullscreen.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const APP = 'com.sectr99.Glyphdrift';

function isWallpaper(window) {
    return window.get_window_type() === Meta.WindowType.DESKTOP &&
        window.get_wm_class() === 'glyphdrift';
}

export default class GlyphdriftExtension extends Extension {
    enable() {
        this._restacked = global.display.connect('restacked', () => this._lower());
        this._fullscreen = global.display.connect('in-fullscreen-changed', () => this._report());
        this._watch = Gio.bus_watch_name(Gio.BusType.SESSION, APP,
            Gio.BusNameWatcherFlags.NONE, () => this._report(), null);
        this._lower();
    }

    disable() {
        global.display.disconnect(this._restacked);
        global.display.disconnect(this._fullscreen);
        Gio.bus_unwatch_name(this._watch);
        this._restacked = this._fullscreen = this._watch = null;
    }

    // Lowering restacks again, but only happens while something else is below a wallpaper,
    // so it settles at once.
    _lower() {
        // Not get_window_actors(): the desktop icons hide their window from it.
        const windows = global.window_group.get_children()
            .map(actor => actor.meta_window)
            .filter(window => window);
        const last = windows.findLastIndex(isWallpaper);
        if (windows.slice(0, last + 1).some(window => !isWallpaper(window)))
            windows.filter(isWallpaper).forEach(window => window.lower());
    }

    _report() {
        const display = global.display;
        let fullscreen = false;
        for (let i = 0; i < display.get_n_monitors(); i++)
            fullscreen ||= display.get_monitor_in_fullscreen(i);
        Gio.DBus.session.call(APP, '/com/sectr99/Glyphdrift', APP, 'SetFullscreen',
            new GLib.Variant('(b)', [fullscreen]), null,
            Gio.DBusCallFlags.NO_AUTO_START, -1, null, null);
    }
}
