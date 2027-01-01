#!/usr/bin/env bash
# 构建 Linux AppImage（只包含 GUI，无驱动）。
#
# 用法： cargo build --release -p micweave-gui && packaging/linux/build-appimage.sh [version]
# 产物： dist/MicWeave-<version>-<arch>.AppImage
#
# 依赖： appimagetool（https://github.com/AppImage/AppImageKit/releases），
#        容器内可用 `--appimage-extract` 后的 appimagetool 运行。
# 虚拟音频依赖宿主机的 PipeWire（pw-loopback），AppImage 不携带虚拟声卡实现。
#
# appimagetool 自身就是 AppImage，直接执行需要宿主机有 libfuse.so.2；没有 FUSE 的环境
# （ubuntu-24.04 runner、容器）会报 `dlopen(): error loading libfuse.so.2` 后退出。
# 这里默认改用官方 runtime 的「自解压再执行」模式：不需要 FUSE，也不需要 root 装包。
export APPIMAGE_EXTRACT_AND_RUN="${APPIMAGE_EXTRACT_AND_RUN:-1}"
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

VERSION="${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)}"
GUI_BIN="target/release/micweave-gui"
APPIMAGETOOL="${APPIMAGETOOL:-appimagetool}"
DESKTOP="packaging/linux/micweave-gui.desktop"
ICONS_DIR="packaging/linux/icons"

if [[ ! -x "$GUI_BIN" ]]; then
    echo "error: $GUI_BIN not found; run: cargo build --release -p micweave-gui" >&2
    exit 1
fi
if ! command -v "$APPIMAGETOOL" >/dev/null 2>&1; then
    echo "error: appimagetool not found; set APPIMAGETOOL=/path/to/appimagetool" >&2
    exit 1
fi

# desktop 的 Icon 值决定了 AppDir 里必须存在哪个图标文件：appimagetool 找不到会直接
# 失败（`<name>{.png,.svg,.xpm} defined in desktop file but not found`），所以在建
# AppDir 之前就把「desktop 引用的图标」和「仓库里有没有这个文件」对齐检查一遍。
ICON_NAME="$(sed -n 's/^Icon=//p' "$DESKTOP" | head -n1)"
if [[ -z "$ICON_NAME" ]]; then
    echo "error: $DESKTOP has no Icon= entry; AppImage needs one" >&2
    exit 1
fi
ICON_SRC=""
for ext in png svg xpm; do
    if [[ -f "$ICONS_DIR/${ICON_NAME}.${ext}" ]]; then
        ICON_SRC="$ICONS_DIR/${ICON_NAME}.${ext}"
        break
    fi
done
if [[ -z "$ICON_SRC" ]]; then
    echo "error: missing icon for Icon=${ICON_NAME}: expected $ICONS_DIR/${ICON_NAME}.png" >&2
    echo "       appimagetool refuses to package an AppDir whose desktop Icon is not present" >&2
    exit 1
fi

APPDIR="dist/MicWeave.AppDir"
rm -rf "$APPDIR"
install -Dm755 "$GUI_BIN" "$APPDIR/usr/bin/micweave-gui"
install -Dm644 "$DESKTOP" "$APPDIR/usr/share/applications/micweave-gui.desktop"
cp "$DESKTOP" "$APPDIR/micweave.desktop"

# 图标放在 AppDir 根目录（appimagetool 只认这里），同时放进 hicolor 主题目录供桌面环境使用。
ICON_EXT="${ICON_SRC##*.}"
install -Dm644 "$ICON_SRC" "$APPDIR/${ICON_NAME}.${ICON_EXT}"
install -Dm644 "$ICON_SRC" "$APPDIR/usr/share/icons/hicolor/256x256/apps/${ICON_NAME}.${ICON_EXT}"
ln -sf "${ICON_NAME}.${ICON_EXT}" "$APPDIR/.DirIcon"

# 兜底断言：desktop 里的 Icon 必须能在 AppDir 根目录找到对应文件，否则立刻失败并说清缺什么。
if [[ ! -f "$APPDIR/${ICON_NAME}.${ICON_EXT}" ]]; then
    echo "error: desktop Icon=${ICON_NAME} but $APPDIR/${ICON_NAME}.${ICON_EXT} is missing" >&2
    exit 1
fi

# 始终启动 GUI（CLI 不是发布物，需要校准时用 micweave calibrate-peer 临时构建）。
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/micweave-gui" "$@"
EOF
chmod +x "$APPDIR/AppRun"

mkdir -p dist
OUT="dist/MicWeave-${VERSION}-x86_64.AppImage"
ARCH=x86_64 "$APPIMAGETOOL" --no-appstream "$APPDIR" "$OUT"
# appimagetool 退出码为 0 但产物缺失属于「假成功」，必须在这里挡住，
# 否则上层只能靠 upload-artifact 的 "No files were found" 才发现，信息很含混。
[[ -s "$OUT" ]] || { echo "error: $OUT was not produced" >&2; exit 1; }
echo "built $OUT"
