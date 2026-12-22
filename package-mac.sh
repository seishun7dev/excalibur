#!/bin/sh
# Makes dist/Excalibur.app, dist/Excalibur.dmg (first install) and dist/Excalibur-mac.zip (updates).
# Run it in this folder.
set -e
OUT=${OUT:-dist}
APP="$OUT/Excalibur.app/Contents"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/app/Cargo.toml | head -1)
cargo build --release -p app
mkdir -p "$APP/MacOS" "$APP/Resources" "$OUT/icon.iconset"
cp target/release/Excalibur "$APP/MacOS/Excalibur"
for s in 16 32 128 256 512; do
  sips -z $s $s crates/app/assets/icon/icon.png --out "$OUT/icon.iconset/icon_${s}x$s.png" >/dev/null
  sips -z $((s*2)) $((s*2)) crates/app/assets/icon/icon.png --out "$OUT/icon.iconset/icon_${s}x$s@2x.png" >/dev/null
done
iconutil -c icns "$OUT/icon.iconset" -o "$APP/Resources/icon.icns"
cat > "$APP/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Excalibur</string>
<key>CFBundleExecutable</key><string>Excalibur</string>
<key>CFBundleIdentifier</key><string>dev.excalibur.app</string>
<key>CFBundleIconFile</key><string>icon</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$VERSION</string>
<key>CFBundleVersion</key><string>$VERSION</string>
<key>LSMinimumSystemVersion</key><string>15.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSMicrophoneUsageDescription</key><string>Excalibur sends your voice to the people in your room while you are in voice.</string>
<key>NSLocalNetworkUsageDescription</key><string>Excalibur connects directly to people in your room on the same Wi-Fi.</string>
</dict></plist>
P
# An "Excalibur" certificate in the keychain keeps the Screen Recording permission over updates.
SIGN=$(security find-identity -p codesigning | grep -q "\"Excalibur\"" && echo Excalibur || echo -)
codesign --force --sign "$SIGN" "$OUT/Excalibur.app"
rm -rf "$OUT/icon.iconset"
ditto -c -k --keepParent "$OUT/Excalibur.app" "$OUT/Excalibur-mac.zip"
# The window to install from: drag Excalibur onto Applications.
rm -rf "$OUT/dmg"
mkdir "$OUT/dmg"
ditto "$OUT/Excalibur.app" "$OUT/dmg/Excalibur.app"
ln -s /Applications "$OUT/dmg/Applications"
hdiutil create -quiet -ov -format UDZO -volname Excalibur -srcfolder "$OUT/dmg" "$OUT/Excalibur.dmg"
rm -rf "$OUT/dmg"
echo "Made $OUT/Excalibur.app (v$VERSION)"
