#!/usr/bin/env bash
# 构建 Linux AppImage（同时包含 GUI 与 CLI，无驱动）。
#
# 用法： cargo build --release -p micweave-cli -p micweave-gui && packaging/linux/build-appimage.sh [version]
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
GUI_BIN="target/release/micweave-gui"
APPIMAGETOOL="${APPIMAGETOOL:-appimagetool}"

if [[ ! -x "$BIN" || ! -x "$GUI_BIN" ]]; then
    echo "error: $BIN / $GUI_BIN not found; run: cargo build --release -p micweave-cli -p micweave-gui" >&2
    exit 1
fi
if ! command -v "$APPIMAGETOOL" >/dev/null 2>&1; then
    echo "error: appimagetool not found; set APPIMAGETOOL=/path/to/appimagetool" >&2
    exit 1
fi

APPDIR="dist/MicWeave.AppDir"
rm -rf "$APPDIR"
install -Dm755 "$BIN" "$APPDIR/usr/bin/micweave"
install -Dm755 "$GUI_BIN" "$APPDIR/usr/bin/micweave-gui"
install -Dm644 packaging/linux/micweave.desktop "$APPDIR/usr/share/applications/micweave.desktop"
install -Dm644 packaging/linux/micweave-gui.desktop "$APPDIR/usr/share/applications/micweave-gui.desktop"
cp packaging/linux/micweave-gui.desktop "$APPDIR/micweave.desktop"

# 无参数启动 GUI；带参数时按 CLI 语义执行（`./MicWeave.AppImage devices`）。
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
if [ "$#" -gt 0 ]; then
    exec "$HERE/usr/bin/micweave" "$@"
fi
exec "$HERE/usr/bin/micweave-gui"
EOF
chmod +x "$APPDIR/AppRun"

mkdir -p dist
ARCH=x86_64 "$APPIMAGETOOL" --no-appstream "$APPDIR" "dist/MicWeave-${VERSION}-x86_64.AppImage"
echo "built dist/MicWeave-${VERSION}-x86_64.AppImage"
