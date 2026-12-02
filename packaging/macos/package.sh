#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Builds supaS3.app and a .dmg holding it, from a release binary.
#   packaging/macos/package.sh <binary> <licenses-file> <out-dir>
# Output disk image architecture suffix (x64, arm64, universal) is detected from
# the Mach-O binary via lipo, or overridden with MACOS_ARCH.
# Without further settings the bundle is signed ad hoc: it runs, but macOS
# asks the user to confirm the first launch. Two optional settings change that:
#   MACOS_SIGN_IDENTITY   a "Developer ID Application: ..." identity in the
#                         keychain; the app and the disk image are signed with
#                         it, with the hardened runtime and a timestamp.
#   MACOS_NOTARIZE=1      also submit the disk image to Apple and staple the
#                         ticket. Needs MACOS_SIGN_IDENTITY and APPLE_ID,
#                         APPLE_PASSWORD (app-specific) and APPLE_TEAM_ID.
set -euo pipefail
binary=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
licenses=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
mkdir -p "$3"
out=$(cd "$3" && pwd)
cd "$(dirname "$0")/../.."

detect_macos_arch() {
  if [ -n "${MACOS_ARCH:-}" ]; then
    case "$MACOS_ARCH" in
      x64|arm64|universal) printf '%s\n' "$MACOS_ARCH"; return 0 ;;
      *) echo "unsupported MACOS_ARCH: $MACOS_ARCH (expected x64, arm64, or universal)" >&2; return 2 ;;
    esac
  fi
  local archs has_x64=0 has_arm64=0 a
  archs=$(lipo -archs "$binary" 2>/dev/null || true)
  for a in $archs; do
    case "$a" in
      x86_64|x86_64h) has_x64=1 ;;
      arm64|arm64e|arm64e.*) has_arm64=1 ;;
      *) echo "unsupported architecture '$a' in $binary ($archs)" >&2; return 2 ;;
    esac
  done
  if [ "$has_x64" -eq 1 ] && [ "$has_arm64" -eq 1 ]; then
    printf 'universal\n'
  elif [ "$has_x64" -eq 1 ]; then
    printf 'x64\n'
  elif [ "$has_arm64" -eq 1 ]; then
    printf 'arm64\n'
  else
    echo "could not detect macOS binary architecture for $binary" >&2
    return 2
  fi
}

version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/supas3-app/Cargo.toml | head -1)
arch=$(detect_macos_arch)
work=$(mktemp -d)
mount_point=""
cleanup() {
  if [ -n "$mount_point" ]; then
    hdiutil detach "$mount_point" -quiet 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

hdiutil_retry() {
  local attempt
  for attempt in 1 2 3; do
    if hdiutil "$@"; then
      return 0
    fi
    if [ "$attempt" -lt 3 ]; then
      echo "hdiutil $1 failed (attempt $attempt/3); retrying..." >&2
      sleep 3
    fi
  done
  return 1
}

app=$work/dmg/supaS3.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/Licenses/LICENSES"
cp "$binary" "$app/Contents/MacOS/supas3"
chmod 755 "$app/Contents/MacOS/supas3"
sed "s/@VERSION@/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

# The .icns holds the icon at every size the system asks for.
iconset=$work/supas3.iconset
mkdir "$iconset"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" packaging/icons/supas3-1024.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" packaging/icons/supas3-1024.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/supas3.icns"

cp LICENSE THIRD_PARTY_NOTICES.md "$app/Contents/Resources/Licenses/"
cp LICENSES/* "$app/Contents/Resources/Licenses/LICENSES/"
cp "$licenses" "$app/Contents/Resources/Licenses/THIRD_PARTY_LICENSES.txt"

identity=${MACOS_SIGN_IDENTITY:-}
if [ -n "$identity" ]; then
  codesign --force --options runtime --timestamp --sign "$identity" "$app"
else
  codesign --force --sign - "$app"
fi
codesign --verify --strict "$app"

# The disk image shows the app next to a shortcut to Applications.
ln -s /Applications "$work/dmg/Applications"
cp LICENSE "$work/dmg/LICENSE.txt"
name=supas3-$version-macos-$arch
hdiutil_retry create -volname "supaS3 $version" -srcfolder "$work/dmg" -ov -format UDZO "$out/$name.dmg" >/dev/null
hdiutil_retry verify "$out/$name.dmg" >/dev/null

if [ -n "$identity" ]; then
  codesign --force --timestamp --sign "$identity" "$out/$name.dmg"
  codesign --verify --strict "$out/$name.dmg"
fi
if [ "${MACOS_NOTARIZE:-}" = 1 ]; then
  [ -n "$identity" ] || { echo "notarization needs MACOS_SIGN_IDENTITY" >&2; exit 2; }
  : "${APPLE_ID:?}" "${APPLE_PASSWORD:?}" "${APPLE_TEAM_ID:?}"
  apple_id=$(printf '%s' "$APPLE_ID" | tr -d '[:space:]')
  apple_password=$(printf '%s' "$APPLE_PASSWORD" | tr -d '[:space:]')
  apple_team_id=$(printf '%s' "$APPLE_TEAM_ID" | tr -d '[:space:]')
  if [ -z "$apple_id" ] || [ -z "$apple_password" ] || [ -z "$apple_team_id" ]; then
    echo "notarization credentials must not be blank" >&2
    exit 2
  fi
  # notarytool does not support altool's @env: syntax; pass the trimmed secret directly.
  xcrun notarytool submit "$out/$name.dmg" --apple-id "$apple_id" --team-id "$apple_team_id" \
    --password "$apple_password" --wait --timeout 30m | tee "$work/notary.log"
  if ! grep -q "status: Accepted" "$work/notary.log"; then
    submission_id=$(sed -n 's/^[[:space:]]*id:[[:space:]]*\([^[:space:]]*\).*/\1/p' "$work/notary.log" | head -1)
    if [ -n "$submission_id" ]; then
      xcrun notarytool log "$submission_id" --apple-id "$apple_id" --team-id "$apple_team_id" \
        --password "$apple_password" >&2 || true
    fi
    echo "Apple did not accept the disk image" >&2
    exit 1
  fi
  xcrun stapler staple "$out/$name.dmg"
  xcrun stapler validate "$out/$name.dmg"
  spctl --assess --type open --context context:primary-signature --verbose "$out/$name.dmg"
  mount_point=$work/mnt
  mkdir -p "$mount_point"
  hdiutil_retry attach "$out/$name.dmg" -nobrowse -readonly -mountpoint "$mount_point" >/dev/null
  codesign --verify --deep --strict --verbose=2 "$mount_point/supaS3.app"
  spctl --assess --type exec --verbose "$mount_point/supaS3.app"
  hdiutil_retry detach "$mount_point" -quiet
  mount_point=""
fi

ls -l "$out"
