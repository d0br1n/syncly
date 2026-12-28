#!/bin/sh
# Builds dist/Syncly-<version>-macos.dmg, for both Apple and Intel Macs. Needs Rust and Xcode's
# command line tools.
set -eu
cd "$(dirname "$0")/../.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
export MACOSX_DEPLOYMENT_TARGET=14.2
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo build --release --target aarch64-apple-darwin --target x86_64-apple-darwin

app=dist/Syncly.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/syncly" \
  target/aarch64-apple-darwin/release/syncly target/x86_64-apple-darwin/release/syncly
cp LICENSE "$app/Contents/Resources/LICENSE"
cp assets/fonts/Figtree-OFL.txt "$app/Contents/Resources/Figtree-OFL.txt"
sed "s/VERSION/$version/" packaging/macos/Info.plist > "$app/Contents/Info.plist"

icons=$(mktemp -d)/Syncly.iconset
mkdir -p "$icons"
for size in 16 32 128 256 512; do
  sips -z $size $size packaging/icon.png --out "$icons/icon_${size}x${size}.png" > /dev/null
  sips -z $((size * 2)) $((size * 2)) packaging/icon.png --out "$icons/icon_${size}x${size}@2x.png" > /dev/null
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/Syncly.icns"

# Signed for this Mac only: there is no developer account behind it. Without any signature
# macOS would refuse to run it at all.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

# A disk image, not a zip: some programs unpack zips without the permission to run what is in them.
disk=$(mktemp -d)
ditto "$app" "$disk/Syncly.app"
ln -s /Applications "$disk/Applications"
hdiutil create -quiet -ov -format UDZO -volname Syncly -srcfolder "$disk" "dist/Syncly-$version-macos.dmg"
