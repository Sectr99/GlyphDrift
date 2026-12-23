#!/bin/sh
# Build dist/Glyphdrift-linux-<arch>.deb (Ubuntu, Debian) and
# dist/Glyphdrift-linux-<machine>.tar.gz (any distribution). Fixed names, like the other
# platforms', keep releases/latest/download/<name> links valid.
# The binary needs at least the glibc and GTK of the machine that built it, so build on the
# oldest distribution to support: releases use Ubuntu 22.04.
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
machine=$(uname -m)
extension=glyphdrift@sectr99.com
wallpaper=com.sectr99.glyphdrift
cargo build --locked --release

out=dist/linux
rm -rf dist/linux
mkdir -p "$out"

# The files under a prefix: $1/bin, $1/share.
files() {
    install -Dm755 target/release/glyphdrift "$1/bin/glyphdrift"
    install -Dm644 linux/glyphdrift.desktop "$1/share/applications/glyphdrift.desktop"
    install -Dm644 config.example.toml "$1/share/doc/glyphdrift/config.example.toml"
    for f in metadata.json extension.js; do
        install -Dm644 "linux/gnome-extension/$f" \
            "$1/share/gnome-shell/extensions/$extension/$f"
    done
    for f in metadata.json contents/ui/main.qml; do
        install -Dm644 "linux/plasma-wallpaper/$f" "$1/share/plasma/wallpapers/$wallpaper/$f"
    done
    # The exe icon's green, which reads on light and dark backgrounds.
    icons="$1/share/icons/hicolor/scalable/apps"
    mkdir -p "$icons"
    sed 's/currentColor/#00ff66/' assets/icon.svg > "$icons/glyphdrift.svg"
    chmod 644 "$icons/glyphdrift.svg"
}

tar_root="$out/glyphdrift-$version"
files "$tar_root"
install -m755 linux/install.sh "$tar_root/install.sh"
tar -C "$out" --owner=0 --group=0 --numeric-owner \
    -czf "dist/Glyphdrift-linux-$machine.tar.gz" "glyphdrift-$version"
echo "dist/Glyphdrift-linux-$machine.tar.gz"

command -v dpkg-deb >/dev/null || exit 0
arch=$(dpkg --print-architecture)
deb="$out/deb"
files "$deb/usr"
glibc=$(objdump -T target/release/glyphdrift | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1)
mkdir -p "$deb/DEBIAN"
# X11, EGL and Wayland are loaded at run time, so nothing else would pull them in.
cat > "$deb/DEBIAN/control" <<EOF
Package: glyphdrift
Version: $version
Architecture: $arch
Maintainer: Sectr99 <Sectr99@users.noreply.github.com>
Installed-Size: $(du -sk "$deb/usr" | cut -f1)
Depends: libc6 (>= ${glibc#GLIBC_}), libgtk-4-1 (>= 4.6), libegl1, libgles2, libx11-6, libxrandr2, libxfixes3, libwayland-client0, libwayland-egl1
Section: x11
Priority: optional
Homepage: https://glyphdrift.com
Description: Live wallpaper of contour maps, ASCII art and geometry
 Animations that move slowly behind your desktop icons, in 23 color themes.
 Pauses while the screen is locked, an app is fullscreen or power saver is on.
EOF
dpkg-deb --root-owner-group --build "$deb" "dist/Glyphdrift-linux-$arch.deb"
