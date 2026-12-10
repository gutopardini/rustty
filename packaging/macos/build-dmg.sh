#!/bin/sh
set -eu

repo=$(CDPATH='' cd -- "$(dirname "$0")/../.." && pwd)
cd "$repo"
target=aarch64-apple-darwin
target_dir=${CARGO_TARGET_DIR:-"$repo/target"}
case "$target_dir" in
    /*) ;;
    *) target_dir="$repo/$target_dir" ;;
esac
output=${1:-"$target_dir/macos-dist/Rustty.dmg"}
case "$output" in
    /*) ;;
    *) output="$repo/$output" ;;
esac

if [ "$(uname -s)" != Darwin ]; then
    echo "This command builds the macOS disk image on a Mac." >&2
    exit 1
fi

if ! command -v dmgbuild >/dev/null 2>&1; then
    echo "Install dmgbuild and add it to PATH to build the macOS disk image." >&2
    exit 1
fi

CARGO_TARGET_DIR="$target_dir" FREETYPE2_STATIC=1 cargo build --locked --release --target "$target" --bin rustty
binary="$target_dir/$target/release/rustty"
external=$(otool -L "$binary" | awk 'NR > 1 && $1 !~ /^\/(usr\/lib|System\/Library)\// { print $1 }')
if [ -n "$external" ]; then
    printf 'Build FreeType and its dependencies as static libraries before packaging:\n%s\n' "$external" >&2
    exit 1
fi

output_dir=$(dirname "$output")
mkdir -p "$output_dir"
stage=$(mktemp -d "$output_dir/.rustty-build.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM
image_root="$stage/image"
app="$image_root/Rustty.app"
contents="$app/Contents"
resources="$contents/Resources"
iconset="$stage/Rustty.iconset"
mkdir -p "$contents/MacOS" "$resources" "$iconset"
install -m 755 "$binary" "$contents/MacOS/rustty"
install -m 644 packaging/macos/Info.plist "$contents/Info.plist"
install -m 644 LICENSE "$resources/Rustty-LICENSE.txt"
install -m 644 packaging/macos/FreeType-LICENSE.txt "$resources/FreeType-LICENSE.txt"
plutil -lint "$contents/Info.plist"

for size in 16 32 128 256 512; do
    sips -z "$size" "$size" assets/brand/rustty-icon.png \
        --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" assets/brand/rustty-icon.png \
        --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$resources/Rustty.icns"
codesign --force --sign - "$app"
codesign --verify --strict "$app"

swift -module-cache-path "$target_dir/macos-swift-cache" \
    packaging/macos/dmg-background.swift "$stage/background.png"
dmgbuild -s packaging/macos/dmg-layout.py \
    -D "app=$app" -D "artwork=$stage/background.png" Rustty "$stage/Rustty.dmg"
hdiutil verify "$stage/Rustty.dmg"
mv -f "$stage/Rustty.dmg" "$output"
printf 'Created %s\n' "$output"
