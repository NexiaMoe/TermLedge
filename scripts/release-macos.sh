#!/usr/bin/env bash
set -euo pipefail

# Build TermLedge.app on macOS and optionally upload it to a GitHub Release.
# Usage:
#   ./scripts/release-macos.sh              # builds dist/termledge-macos-<arch>.tar.gz locally
#   ./scripts/release-macos.sh v0.1.1       # builds and uploads to GitHub release v0.1.1

TAG="${1:-}"
PACKAGE_ID="$(cargo pkgid --locked -p termledge)"
VERSION="${PACKAGE_ID##*#}"
VERSION="${VERSION##*@}"
if [[ -z "$VERSION" || ( -n "$TAG" && "$TAG" != "v$VERSION" ) ]]; then
  echo "Expected release tag v$VERSION for this workspace" >&2
  exit 1
fi
ARCH="$(uname -m)"
if [ "$ARCH" = "arm64" ]; then
  TARGET="aarch64-apple-darwin"
  ARTIFACT="termledge-macos-arm64.tar.gz"
else
  TARGET="x86_64-apple-darwin"
  ARTIFACT="termledge-macos-x64.tar.gz"
fi

cargo build --release --locked --target "$TARGET" -p termledge

rm -rf dist/macos
APP="dist/macos/TermLedge.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "target/${TARGET}/release/termledge" "$APP/Contents/MacOS/termledge"
cp assets/icons/termledge.icns "$APP/Contents/Resources/termledge.icns"
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>TermLedge</string>
  <key>CFBundleDisplayName</key><string>TermLedge</string>
  <key>CFBundleIdentifier</key><string>moe.nexia.termledge</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleExecutable</key><string>termledge</string>
  <key>CFBundleIconFile</key><string>termledge.icns</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
cp README.md dist/macos/
tar -czf "dist/${ARTIFACT}" -C dist/macos .
echo "Built dist/${ARTIFACT}"

if [ -n "$TAG" ]; then
  gh release upload "$TAG" "dist/${ARTIFACT}" --clobber
  echo "Uploaded dist/${ARTIFACT} to release ${TAG}"
fi
