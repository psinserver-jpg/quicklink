#!/usr/bin/env bash
# 더블클릭으로 실행하는 QuickLink.app을 만든다 → host/dist/QuickLink.app
set -e
cd "$(dirname "$0")"
VERSION="${1:-0.3.0}"
swift build -c release
APP=dist/QuickLink.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp .build/release/QuickLinkHost "$APP/Contents/MacOS/QuickLink"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.github.psinserver-jpg.quicklink</string>
<key>CFBundleName</key><string>QuickLink</string>
<key>CFBundleExecutable</key><string>QuickLink</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$VERSION</string>
<key>CFBundleVersion</key><string>$VERSION</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>LSUIElement</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>같은 네트워크의 Windows PC로 화면과 소리를 보냅니다.</string>
</dict></plist>
PLIST
codesign --force --sign - "$APP"
echo "완료: host/$APP"
