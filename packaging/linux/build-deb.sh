#!/bin/sh
# Builds dist/syncly_<version>_<arch>.deb from an existing release build:
#   cargo build --release && packaging/linux/build-deb.sh
set -eu
cd "$(dirname "$0")/../.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
arch=$(dpkg --print-architecture)
root=$(mktemp -d)
chmod 755 "$root"
trap 'rm -rf "$root"' EXIT

install -Dm755 target/release/syncly "$root/usr/bin/syncly"
install -Dm644 packaging/linux/syncly.desktop "$root/usr/share/applications/syncly.desktop"
install -Dm644 packaging/icon.svg "$root/usr/share/icons/hicolor/scalable/apps/syncly.svg"
mkdir -p "$root/DEBIAN" dist
# The window toolkit loads the graphics and keyboard libraries at run time, so they are listed by
# hand. pulseaudio-utils provides pactl and works with PipeWire too.
cat > "$root/DEBIAN/control" <<CONTROL
Package: syncly
Version: $version
Architecture: $arch
Maintainer: Syncly <noreply@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= 2.35), libgcc-s1, libgl1, libegl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, pulseaudio-utils
Section: sound
Priority: optional
Description: Play the same sound, in sync, on several Bluetooth speakers
 Works with speakers of different brands. Syncly measures how late each one is
 with the computer's microphone and delays the others to match.
CONTROL
deb="dist/syncly_${version}_${arch}.deb"
dpkg-deb --build --root-owner-group "$root" "$deb"
