#!/usr/bin/env bash
# 构建 macOS .pkg（同时包含 GUI 与 CLI，不含 BlackHole）。
#
# 用法：
#   cargo build --release -p micweave-cli -p micweave-gui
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
BIN="target/release/micweave"
GUI_BIN="target/release/micweave-gui"
IDENTITY="${PRODUCTSIGN_IDENTITY:-}"
STAGE="dist/pkgroot"

if [[ ! -x "$BIN" || ! -x "$GUI_BIN" ]]; then
    echo "error: $BIN / $GUI_BIN not found; run: cargo build --release -p micweave-cli -p micweave-gui" >&2
    exit 1
fi

rm -rf "$STAGE"
install -Dm755 "$BIN" "$STAGE/usr/local/bin/micweave"
install -Dm755 "$GUI_BIN" "$STAGE/usr/local/bin/micweave-gui"
mkdir -p "$STAGE/usr/local/share/doc/micweave"
cp docs/user-guide.md docs/install.md docs/virtual-audio.md docs/privacy.md \
   docs/troubleshooting.md docs/third-party-licenses.md CHANGELOG.md \
   "$STAGE/usr/local/share/doc/micweave/"

mkdir -p dist
if [[ -n "$IDENTITY" ]]; then
    # Hardened runtime + timestamp 是公证的前置条件。
    codesign --force --options runtime --timestamp --sign "$IDENTITY" "$STAGE/usr/local/bin/micweave"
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
