// Plasma draws its wallpaper and icons in one window, above Glyphdrift's. This wallpaper
// draws nothing and makes that window transparent, so Glyphdrift shows through.
// It only works in a window that hasn't been shown yet: Qt tells the compositor an opaque
// window hides what's below it once, and never takes that back. Hence the new login.
import QtQuick
import QtQuick.Window
import org.kde.plasma.plasmoid

WallpaperItem {
    id: root

    readonly property var view: Window.window
    property var changed: null
    property color before: "black"

    onViewChanged: {
        if (view && !changed) {
            changed = view;
            before = view.color;
            view.color = "transparent";
        }
    }
    Component.onDestruction: {
        if (changed) {
            changed.color = before;
        }
    }
}
