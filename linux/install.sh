#!/bin/sh
# Install Glyphdrift for this user, or remove it: ./install.sh [--uninstall]
# PREFIX=/usr/local ./install.sh installs elsewhere.
set -eu
cd "$(dirname "$0")"
prefix=${PREFIX:-$HOME/.local}

if [ "${1:-}" = --uninstall ]; then
    "$prefix/bin/glyphdrift" --quit 2>/dev/null || true
    # Plasma would keep an empty background; elsewhere there's nothing to restore.
    "$prefix/bin/glyphdrift" --restore 2>/dev/null || true
    # Exactly the files this archive installs; your settings stay.
    find bin share -type f | while read -r f; do rm -f "$prefix/$f"; done
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/glyphdrift.desktop"
    echo "Removed. Your settings are still in ${XDG_CONFIG_HOME:-$HOME/.config}/glyphdrift."
    exit
fi

find bin share -type f | while read -r f; do
    mkdir -p "$prefix/$(dirname "$f")"
    # Replaced, not overwritten, so updating works while Glyphdrift runs.
    cp "$f" "$prefix/$f.new"
    mv -f "$prefix/$f.new" "$prefix/$f"
done
# The full path: ~/.local/bin isn't always on the launcher's PATH.
sed -i "s|^Exec=glyphdrift|Exec=\"$prefix/bin/glyphdrift\"|" \
    "$prefix/share/applications/glyphdrift.desktop"
echo "Installed. Start Glyphdrift from your applications, or run $prefix/bin/glyphdrift"
