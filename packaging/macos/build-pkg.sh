#!/usr/bin/env bash
# 构建 macOS .pkg（只包含 GUI，不含 BlackHole）。
#
# 用法：
#   cargo build --release -p micweave-gui
#   PRODUCTSIGN_IDENTITY="Developer ID Installer: Foo (TEAMID)" packaging/macos/build-pkg.sh [version]
#
# 产物： dist/MicWeave-<version>.pkg
#
# 虚拟麦克风依赖用户通过 Homebrew 安装的 BlackHole（`micweave virtual backend install`）。
# BlackHole 自带签名与公证，本项目不重分发；因此本 pkg 只需要对自身二进制签名即可。
# 未设置 PRODUCTSIGN_IDENTITY 时会产出未签名 pkg，仅用于本地验证。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

VERSION="${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)}"
GUI_BIN="target/release/micweave-gui"
IDENTITY="${PRODUCTSIGN_IDENTITY:-}"
STAGE="dist/pkgroot"

if [[ ! -x "$GUI_BIN" ]]; then
    echo "error: $GUI_BIN not found; run: cargo build --release -p micweave-gui" >&2
    exit 1
fi

rm -rf "$STAGE"
# BSD install（macOS 自带）没有 GNU 的 `-D`（自动建父目录），必须先自己建目录，
# 否则会报 `install: dist/pkgroot/usr/local/bin/INS@xxxxxx: No such file or directory`。
mkdir -p "$STAGE/usr/local/bin" "$STAGE/usr/local/share/doc/micweave"

# 图标：唯一源是 packaging/icons/micweave.png，.icns 由
# tools/icons/generate-icons.ps1 生成（不要在这里现画一套）。
ICNS="packaging/macos/micweave.icns"
if [[ ! -f "$ICNS" ]]; then
    echo "error: $ICNS missing; run tools/icons/generate-icons.ps1" >&2
    exit 1
fi

# 最小 .app：pkg 里同时装 CLI 与可直接双击的 App，App 的图标就是这枚 .icns。
APP="$STAGE/Applications/MicWeave.app/Contents"
mkdir -p "$APP/MacOS" "$APP/Resources"
install -m 755 "$GUI_BIN" "$APP/MacOS/micweave-gui"
install -m 644 "$ICNS" "$APP/Resources/micweave.icns"
cat > "$APP/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>MicWeave</string>
    <key>CFBundleDisplayName</key><string>MicWeave</string>
    <key>CFBundleIdentifier</key><string>dev.micweave</string>
    <key>CFBundleExecutable</key><string>micweave-gui</string>
    <key>CFBundleIconFile</key><string>micweave</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>__VERSION__</string>
    <key>CFBundleVersion</key><string>__VERSION__</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSMicrophoneUsageDescription</key><string>MicWeave 需要麦克风来采集与回声消除。</string>
</dict>
</plist>
PLIST
sed -i '' "s/__VERSION__/${VERSION}/g" "$APP/Info.plist"

install -m 755 "$GUI_BIN" "$STAGE/usr/local/bin/micweave-gui"
cp docs/user-guide.md docs/install.md docs/virtual-audio.md docs/privacy.md \
   docs/troubleshooting.md docs/third-party-licenses.md CHANGELOG.md \
   "$STAGE/usr/local/share/doc/micweave/"

mkdir -p dist
if [[ -n "$IDENTITY" ]]; then
    # Hardened runtime + timestamp 是公证的前置条件。
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$APP/MacOS/micweave-gui"
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$STAGE/Applications/MicWeave.app"
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$STAGE/usr/local/bin/micweave-gui"
    pkgbuild --root "$STAGE" \
             --identifier dev.micweave \
             --version "$VERSION" \
             --install-location / \
             --sign "$IDENTITY" \
             "dist/MicWeave-${VERSION}.pkg"
    if [[ -n "${NOTARY_PROFILE:-}" ]]; then
        xcrun notarytool submit "dist/MicWeave-${VERSION}.pkg" \
              --keychain-profile "$NOTARY_PROFILE" --wait
        xcrun stapler staple "dist/MicWeave-${VERSION}.pkg"
    fi
else
    echo "warning: PRODUCTSIGN_IDENTITY not set, building unsigned pkg" >&2
    pkgbuild --root "$STAGE" \
             --identifier dev.micweave \
             --version "$VERSION" \
             --install-location / \
             "dist/MicWeave-${VERSION}.pkg"
fi

echo "built dist/MicWeave-${VERSION}.pkg"
