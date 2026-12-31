#!/usr/bin/env bash
# Build and deploy RigBuilder natively on a Raspberry Pi (aarch64 Linux, e.g. Pi 5 on Debian 13).
# Syncs source + pre-built Web UI + cached VST3 SDK to a persistent build directory on the Pi
# so incremental rebuilds only recompile changed crates, then installs ~/RigBuilder, the desktop
# launcher, and restarts rigbuilder-server.service.
#
# Usage:
#   ./scripts/deploy-pi.sh [user@host] [--server-only] [--clean-build]
#
# Examples:
#   ./scripts/deploy-pi.sh james@rigbuilder-pi.local
#   ./scripts/deploy-pi.sh james@rigbuilder-pi.local --server-only

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_HOST="${RIGBUILDER_PI_HOST:-}"
REMOTE_APP_DIR="RigBuilder"
REMOTE_BUILD_DIR=".cache/rigbuilder-src"
SERVER_ONLY=0
CLEAN_BUILD=0
CPU_FLAGS="${RIGBUILDER_PI_RUSTFLAGS:--Ctarget-cpu=native}"

for arg in "$@"; do
  case "$arg" in
    --server-only) SERVER_ONLY=1 ;;
    --clean-build) CLEAN_BUILD=1 ;;
    --help|-h)
      sed -n '2,13p' "$0"
      exit 0
      ;;
    *) TARGET_HOST="$arg" ;;
  esac
done

if [ -z "$TARGET_HOST" ]; then
  echo "Usage: $0 <user@host> [--server-only] [--clean-build]" >&2
  exit 1
fi

echo "==> 1/4 Building Web UI locally (ui/dist)..."
npm --prefix "$ROOT_DIR/ui" run build

echo "==> 2/4 Syncing source & UI to $TARGET_HOST:~/$REMOTE_BUILD_DIR ..."
ssh "$TARGET_HOST" "mkdir -p ~/$REMOTE_BUILD_DIR"
rsync -az --delete \
  --exclude '/target' \
  --exclude '/target-linux' \
  --exclude '/dist-linux' \
  --exclude '/dist-windows' \
  --exclude '/ui/node_modules' \
  --exclude '/src-tauri/target' \
  --exclude '/src-tauri/binaries' \
  --exclude '/vendor/rack/rack-sys/external/vst3sdk' \
  --exclude '/laptop-stand-100mm' \
  --exclude '/temp.cho' \
  --exclude '/.git' \
  "$ROOT_DIR/" "$TARGET_HOST:~/$REMOTE_BUILD_DIR/"

# Seed cached VST3 SDK from local host if missing on the Pi
SDK=$(ls -d "$ROOT_DIR"/target/release/build/rack-*/out/vst3sdk 2>/dev/null | head -n 1 || true)
if [ -n "$SDK" ]; then
  if ! ssh "$TARGET_HOST" "test -f ~/$REMOTE_BUILD_DIR/vendor/rack/rack-sys/external/vst3sdk/CMakeLists.txt"; then
    echo "    Seeding cached VST3 SDK to Pi..."
    ssh "$TARGET_HOST" "mkdir -p ~/$REMOTE_BUILD_DIR/vendor/rack/rack-sys/external/vst3sdk"
    rsync -az --exclude '.git' "$SDK/" "$TARGET_HOST:~/$REMOTE_BUILD_DIR/vendor/rack/rack-sys/external/vst3sdk/"
  fi
fi

echo "==> 3/4 Compiling natively on $TARGET_HOST (RUSTFLAGS='$CPU_FLAGS', server_only=$SERVER_ONLY)..."
REMOTE_BUILD_Q="$(printf '%q' "$REMOTE_BUILD_DIR")"
CPU_FLAGS_Q="$(printf '%q' "$CPU_FLAGS")"
ssh "$TARGET_HOST" "bash -se -- $REMOTE_BUILD_Q $CPU_FLAGS_Q $SERVER_ONLY $CLEAN_BUILD" <<'REMOTE_BUILD_EOF'
set -euo pipefail
BUILD_DIR="$HOME/$1"
export RUSTFLAGS="$2"
SERVER_ONLY="$3"
CLEAN_BUILD="$4"
export PATH="$HOME/.cargo/bin:$PATH"

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: Rust toolchain (cargo) not found on remote host. Install rustup first." >&2
  exit 1
fi

cd "$BUILD_DIR"
if [ "$CLEAN_BUILD" -eq 1 ]; then
  cargo clean
fi

cargo +1.96 build --release --bin rig-scan --bin rig-server
if [ "$SERVER_ONLY" -eq 0 ]; then
  TRIPLE="$(rustc +1.96 -vV | awk '/^host:/{print $2}')"
  mkdir -p src-tauri/binaries
  cp -f target/release/rig-scan "src-tauri/binaries/rig-scan-${TRIPLE}"
  cargo +1.96 build --release --bin rigbuilder-app
fi
REMOTE_BUILD_EOF

echo "==> 4/4 Installing into $TARGET_HOST:~/$REMOTE_APP_DIR and restarting service..."
REMOTE_APP_Q="$(printf '%q' "$REMOTE_APP_DIR")"
ssh "$TARGET_HOST" "bash -se -- $REMOTE_BUILD_Q $REMOTE_APP_Q $SERVER_ONLY" <<'REMOTE_INSTALL_EOF'
set -euo pipefail
SRC="$HOME/$1"
APP_DIR="$HOME/$2"
SERVER_ONLY="$3"

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
mkdir -p "$APP_DIR/ui/dist" "$APP_DIR/starter"
systemctl --user stop rigbuilder-server.service >/dev/null 2>&1 || true

cp -f "$SRC/target/release/rig-server" "$APP_DIR/"
cp -f "$SRC/target/release/rig-scan" "$APP_DIR/"
if [ "$SERVER_ONLY" -eq 0 ] && [ -f "$SRC/target/release/rigbuilder-app" ]; then
  cp -f "$SRC/target/release/rigbuilder-app" "$APP_DIR/"
fi
cp -f "$SRC/src-tauri/icons/icon.png" "$APP_DIR/rigbuilder.png"
rm -rf "$APP_DIR/ui/dist" && cp -R "$SRC/ui/dist" "$APP_DIR/ui/dist"
if [ -d "$SRC/assets/starter" ]; then
  rm -rf "$APP_DIR/starter" && cp -R "$SRC/assets/starter" "$APP_DIR/starter"
fi

cat > "$APP_DIR/start-server.sh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
export RIGBUILDER_UI_DIR="$DIR/ui/dist"
exec "$DIR/rig-server" "$@"
SH
chmod +x "$APP_DIR/start-server.sh"

if [ "$SERVER_ONLY" -eq 0 ]; then
  cat > "$APP_DIR/start-desktop.sh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
export RIGBUILDER_UI_DIR="$DIR/ui/dist"
export WEBKIT_DISABLE_DMABUF_RENDERER="${WEBKIT_DISABLE_DMABUF_RENDERER:-1}"
exec "$DIR/rigbuilder-app" "$@"
SH
  chmod +x "$APP_DIR/start-desktop.sh"

  mkdir -p "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor/256x256/apps"
  cp -f "$APP_DIR/rigbuilder.png" "$HOME/.local/share/icons/hicolor/256x256/apps/rigbuilder.png"
  cat > "$HOME/.local/share/applications/rigbuilder.desktop" <<DESK
[Desktop Entry]
Type=Application
Name=RigBuilder
GenericName=Guitar Rig & NAM Host
Comment=Standalone multi-effects guitar rig, NAM capture, IR, LV2 & VST3 host
Exec=$APP_DIR/start-desktop.sh
Icon=$APP_DIR/rigbuilder.png
Terminal=false
Categories=AudioVideo;Audio;Music;
Keywords=guitar;amp;nam;vst3;lv2;effects;rig;
StartupWMClass=rigbuilder-app
DESK
  chmod 644 "$HOME/.local/share/applications/rigbuilder.desktop"
  command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$HOME/.local/share/applications" || true
fi

mkdir -p "$HOME/.config/systemd/user"
cat > "$HOME/.config/systemd/user/rigbuilder-server.service" <<SVC
[Unit]
Description=RigBuilder Headless Guitar Rig & NAM Server
After=pipewire.service pipewire-pulse.service wireplumber.service graphical-session.target
Wants=pipewire.service

[Service]
Type=simple
Environment=RIGBUILDER_UI_DIR=$APP_DIR/ui/dist
ExecStart=$APP_DIR/rig-server
Restart=on-abnormal
RestartForceExitStatus=42
RestartSec=1
LimitRTPRIO=95
LimitMEMLOCK=infinity
Nice=-9

[Install]
WantedBy=default.target
SVC

systemctl --user daemon-reload
systemctl --user enable --now rigbuilder-server.service
sleep 1
systemctl --user is-active rigbuilder-server.service
REMOTE_INSTALL_EOF

echo ""
echo "Deployed to $TARGET_HOST:~/$REMOTE_APP_DIR"
echo "  Web UI: http://${TARGET_HOST#*@}:8787"
