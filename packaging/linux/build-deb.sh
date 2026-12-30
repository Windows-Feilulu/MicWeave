#!/usr/bin/env bash
# 构建 Linux .deb 包（同时包含 GUI 与 CLI，无驱动）。
#
# 用法： cargo build --release -p micweave-cli -p micweave-gui && packaging/linux/build-deb.sh [version]
# 产物： dist/micweave_<version>_<arch>.deb
#
# 虚拟音频依赖 PipeWire（`pw-loopback`），由 deb 的 Depends 声明，
# 本包不携带任何虚拟声卡实现或内核模块。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

VERSION="${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)}"
ARCH="${ARCH:-$(dpkg --print-architecture 2>/dev/null || echo amd64)}"
BIN="target/release/micweave"
GUI_BIN="target/release/micweave-gui"

if [[ ! -x "$BIN" || ! -x "$GUI_BIN" ]]; then
    echo "error: $BIN / $GUI_BIN not found; run: cargo build --release -p micweave-cli -p micweave-gui" >&2
    exit 1
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

install -Dm755 "$BIN" "$STAGE/usr/bin/micweave"
install -Dm755 "$GUI_BIN" "$STAGE/usr/bin/micweave-gui"
install -Dm644 packaging/linux/micweave.desktop "$STAGE/usr/share/applications/micweave.desktop"
install -Dm644 packaging/linux/micweave-gui.desktop "$STAGE/usr/share/applications/micweave-gui.desktop"
install -Dm644 docs/user-guide.md "$STAGE/usr/share/doc/micweave/user-guide.md"
install -Dm644 docs/install.md "$STAGE/usr/share/doc/micweave/install.md"
install -Dm644 docs/virtual-audio.md "$STAGE/usr/share/doc/micweave/virtual-audio.md"
install -Dm644 docs/privacy.md "$STAGE/usr/share/doc/micweave/privacy.md"
install -Dm644 docs/troubleshooting.md "$STAGE/usr/share/doc/micweave/troubleshooting.md"
install -Dm644 docs/third-party-licenses.md "$STAGE/usr/share/doc/micweave/third-party-licenses.md"
install -Dm644 CHANGELOG.md "$STAGE/usr/share/doc/micweave/CHANGELOG.md"

mkdir -p "$STAGE/DEBIAN"
cat > "$STAGE/DEBIAN/control" <<EOF
Package: micweave
Version: $VERSION
Section: sound
Priority: optional
Architecture: $ARCH
Depends: libasound2, pipewire, pipewire-bin, libxkbcommon0, libwayland-client0, libgl1
Recommends: wireplumber
Maintainer: MicWeave Contributors <dev@micweave.invalid>
Homepage: https://github.com/micweave/micweave
Description: cross-platform shared audio microphone (Opus/UDP + AEC)
 MicWeave routes microphones, system loopback and network peers to speakers or
 a virtual microphone. Linux virtual devices are user-space PipeWire nodes
 created with pw-loopback; no kernel module or driver is shipped.
 .
 This package installs both micweave-gui (desktop window) and micweave (CLI).
EOF

mkdir -p dist
dpkg-deb --build --root-owner-group "$STAGE" "dist/micweave_${VERSION}_${ARCH}.deb"
echo "built dist/micweave_${VERSION}_${ARCH}.deb"
