#!/usr/bin/env bash
# 构建 Linux AppImage（仅应用，无驱动）。
#
# 用法： cargo build --release -p micweave-cli && packaging/linux/build-appimage.sh [version]
# 产物： dist/MicWeave-<version>-<arch>.AppImage
#
# 依赖： appimagetool（https://github.com/AppImage/AppImageKit/releases），
#        容器内可用 `--appimage-extract` 后的 appimagetool 运行。
# 虚拟音频依赖宿主机的 PipeWire（pw-loopback），AppImage 不携带虚拟声卡实现。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

VERSION="${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)}"
BIN="target/release/micweave"
APPIMAGETOOL="${APPIMAGETOOL:-appimagetool}"

if [[ ! -x "$BIN" ]]; then
    echo "error: $BIN not found; run: cargo build --release -p micweave-cli" >&2
    exit 1
fi
if ! command -v "$APPIMAGETOOL" >/dev/null 2>&1; then
    echo "error: appimagetool not found; set APPIMAGETOOL=/path/to/appimagetool" >&2
    exit 1
fi

APPDIR="dist/MicWeave.AppDir"
rm -rf "$APPDIR"
install -Dm755 "$BIN" "$APPDIR/usr/bin/micweave"
install -Dm644 packaging/linux/micweave.desktop "$APPDIR/usr/share/applications/micweave.desktop"
cp packaging/linux/micweave.desktop "$APPDIR/micweave.desktop"

cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/micweave" "$@"
EOF
chmod +x "$APPDIR/AppRun"

mkdir -p dist
ARCH=x86_64 "$APPIMAGETOOL" --no-appstream "$APPDIR" "dist/MicWeave-${VERSION}-x86_64.AppImage"
echo "built dist/MicWeave-${VERSION}-x86_64.AppImage"
