#!/usr/bin/env bash
# Assembles a rediff-desktop.app bundle from a compiled binary and zips it.
#
# Usage: make_app_bundle.sh <binary> <version> <arch> <out-dir>
#   <binary>   path to the compiled rediff-desktop executable
#   <version>  plain version (no leading v), stamped into Info.plist
#   <arch>     arm64 or x86_64, only used for the zip name
#   <out-dir>  where the .app and the zip are written
#
# The bundle is ad-hoc signed (`codesign --sign -`): Apple Silicon refuses to
# run unsigned binaries, and an ad-hoc signature is the minimum that works.
# For real distribution, replace that with a Developer ID signature plus
# notarization — the release workflow currently ships unsigned on purpose.
set -euo pipefail

binary=$1
version=$2
arch=$3
out_dir=$4

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# icons/ sits at the crate root — two levels above packaging/macos/.
icon_png="$here/../../icons/rediff-1024.png"

mkdir -p "$out_dir"
app="$out_dir/rediff-desktop.app"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

cp "$binary" "$app/Contents/MacOS/rediff-desktop"
sed "s/__VERSION__/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"

# icon.icns: iconset from the 1024px source png, then iconutil. The file
# names are the exact set iconutil expects (base + @2x retina pairs).
iconset="$out_dir/rediff.iconset"
rm -rf "$iconset"
mkdir -p "$iconset"
make_icon() { # $1 = iconset file name, $2 = pixel size
  sips -z "$2" "$2" "$icon_png" --out "$iconset/$1" > /dev/null
}
make_icon icon_16x16.png 16
make_icon icon_16x16@2x.png 32
make_icon icon_32x32.png 32
make_icon icon_32x32@2x.png 64
make_icon icon_128x128.png 128
make_icon icon_128x128@2x.png 256
make_icon icon_256x256.png 256
make_icon icon_256x256@2x.png 512
make_icon icon_512x512.png 512
make_icon icon_512x512@2x.png 1024
iconutil -c icns "$iconset" -o "$app/Contents/Resources/rediff.icns"
rm -rf "$iconset"

codesign --force --sign - "$app"

cd "$out_dir"
zip --quiet --recurse-paths "rediff-desktop-$version-$arch-apple-darwin.zip" rediff-desktop.app
echo "bundled: $out_dir/rediff-desktop-$version-$arch-apple-darwin.zip"