#!/usr/bin/env bash
set -euo pipefail

# RigBuilder one-command macOS Universal Release script
# Builds Universal (arm64 + x86_64) rig-scan & RigBuilder.app, deep ad-hoc signs,
# packages a UDZO .dmg, uploads to GitHub Releases, updates supplanter64/homebrew-tap
# with the exact version & SHA-256, and refreshes ~/Applications/RigBuilder.app.
#
# Usage:
#   ./scripts/release-macos.sh [options]
#
# Options:
#   --version <ver>   Override version (default: workspace.package.version from Cargo.toml)
#   --tag <tag>       Override Git tag / GitHub Release tag (default: v<version>)
#   --skip-tests      Skip `cargo test --workspace`
#   --no-upload       Skip GitHub Release upload and Homebrew tap update
#   --no-tap          Skip updating supplanter64/homebrew-tap
#   --no-install      Skip installing/relaunching ~/Applications/RigBuilder.app
#   -h, --help        Show this help message

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

VERSION=""
TAG=""
SKIP_TESTS=0
NO_UPLOAD=0
NO_TAP=0
NO_INSTALL=0
GITHUB_REPO="supplanter64/RigBuilder"
TAP_REPO="supplanter64/homebrew-tap"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --tag)
      TAG="${2:-}"
      shift 2
      ;;
    --skip-tests)
      SKIP_TESTS=1
      shift
      ;;
    --no-upload)
      NO_UPLOAD=1
      NO_TAP=1
      shift
      ;;
    --no-tap)
      NO_TAP=1
      shift
      ;;
    --no-install)
      NO_INSTALL=1
      shift
      ;;
    -h|--help)
      sed -n '3,20p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [[ -z "$VERSION" ]]; then
  VERSION="$(awk -F'"' '/^version = / { print $2; exit }' Cargo.toml)"
fi
if [[ -z "$VERSION" ]]; then
  echo "Failed to determine version from Cargo.toml" >&2
  exit 1
fi
if [[ -z "$TAG" ]]; then
  TAG="v${VERSION}"
fi

echo "==> RigBuilder macOS Universal Release: ${VERSION} (tag: ${TAG})"

# 1. Build UI & run tests
echo "==> [1/6] Building UI..."
npm --prefix ui run build
if [[ "$SKIP_TESTS" -eq 0 ]]; then
  echo "==> [1/6] Running workspace test suite..."
  cargo test --workspace
fi

# 2. Build Universal rig-scan sidecar
echo "==> [2/6] Building Universal rig-scan (arm64 + x86_64)..."
cargo build --release --bin rig-scan --target aarch64-apple-darwin
cargo build --release --bin rig-scan --target x86_64-apple-darwin
lipo -create \
  target/aarch64-apple-darwin/release/rig-scan \
  target/x86_64-apple-darwin/release/rig-scan \
  -output src-tauri/binaries/rig-scan-universal-apple-darwin
chmod +x src-tauri/binaries/rig-scan-universal-apple-darwin

# 3. Build & deep ad-hoc sign Universal RigBuilder.app
echo "==> [3/6] Building Universal RigBuilder.app..."
./ui/node_modules/.bin/tauri build --target universal-apple-darwin --bundles app

APP="target/universal-apple-darwin/release/bundle/macos/RigBuilder.app"
lipo -info "$APP/Contents/MacOS/rigbuilder-app" "$APP/Contents/MacOS/rig-scan"
codesign --force --deep --sign - "$APP"
codesign --verify --deep --strict "$APP"

# 4. Package UDZO DMG & compute SHA-256
echo "==> [4/6] Packaging Universal DMG..."
DMG_DIR="target/universal-apple-darwin/release/bundle/dmg"
DMG="${DMG_DIR}/RigBuilder_${VERSION}_universal.dmg"
STAGE="$(mktemp -d /tmp/rigbuilder-dmg-stage.XXXXXX)"
TMP_TAP=""
cleanup() {
  rm -rf "$STAGE"
  if [[ -n "$TMP_TAP" && -d "$TMP_TAP" ]]; then
    rm -rf "$TMP_TAP"
  fi
}
trap cleanup EXIT

mkdir -p "$DMG_DIR"
cp -R "$APP" "$STAGE/RigBuilder.app"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname "RigBuilder ${VERSION}" -srcfolder "$STAGE" -ov -format UDZO "$DMG"

SHA256="$(shasum -a 256 "$DMG" | awk '{print $1}')"
echo "==> Built: ${DMG} ($(du -h "$DMG" | awk '{print $1}'))"
echo "==> SHA-256: ${SHA256}"

# 5. Upload DMG to GitHub Release & update Homebrew Tap
if [[ "$NO_UPLOAD" -eq 0 ]]; then
  echo "==> [5/6] Uploading DMG to GitHub Release ${TAG}..."
  if gh release view "$TAG" --repo "$GITHUB_REPO" >/dev/null 2>&1; then
    gh release upload "$TAG" "$DMG" --repo "$GITHUB_REPO" --clobber
  else
    PRERELEASE_FLAG=()
    if [[ "$VERSION" == *-* ]]; then
      PRERELEASE_FLAG=(--prerelease)
    fi
    gh release create "$TAG" "$DMG" \
      --repo "$GITHUB_REPO" \
      --title "RigBuilder ${TAG}" \
      --generate-notes \
      "${PRERELEASE_FLAG[@]}"
  fi
else
  echo "==> [5/6] Skipping GitHub Release upload (--no-upload)"
fi

if [[ "$NO_TAP" -eq 0 ]]; then
  echo "==> [5/6] Updating Homebrew cask in ${TAP_REPO}..."
  TMP_TAP="$(mktemp -d /tmp/homebrew-tap-release.XXXXXX)"
  git clone "https://github.com/${TAP_REPO}.git" "$TMP_TAP"
  CASK="$TMP_TAP/Casks/rigbuilder.rb"
  sed -i '' "s/version \"[^\"]*\"/version \"${VERSION}\"/" "$CASK"
  sed -i '' "s/sha256 \"[0-9a-f]*\"/sha256 \"${SHA256}\"/" "$CASK"
  ruby -c "$CASK"
  if ! git -C "$TMP_TAP" diff --quiet -- Casks/rigbuilder.rb; then
    git -C "$TMP_TAP" add Casks/rigbuilder.rb
    git -C "$TMP_TAP" commit -m "Update RigBuilder ${TAG} Universal macOS cask"
    git -C "$TMP_TAP" push origin main
    echo "==> Homebrew tap updated to ${VERSION} (${SHA256})"
  else
    echo "==> Homebrew tap already up to date"
  fi
else
  echo "==> [5/6] Skipping Homebrew tap update"
fi

# 6. Refresh local ~/Applications/RigBuilder.app
if [[ "$NO_INSTALL" -eq 0 ]]; then
  echo "==> [6/6] Refreshing ~/Applications/RigBuilder.app..."
  curl -fsS -X POST http://127.0.0.1:8787/api/rigs/flush-draft >/dev/null 2>&1 || true
  osascript -e 'tell application "RigBuilder" to quit' >/dev/null 2>&1 || true
  sleep 1
  pkill -f "RigBuilder.app/Contents/MacOS/rigbuilder-app" >/dev/null 2>&1 || true
  mkdir -p "$HOME/Applications"
  rm -rf "$HOME/Applications/RigBuilder.app"
  cp -R "$APP" "$HOME/Applications/RigBuilder.app"
  codesign --force --deep --sign - "$HOME/Applications/RigBuilder.app"
  touch "$HOME/Applications/RigBuilder.app"
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$HOME/Applications/RigBuilder.app" >/dev/null 2>&1 || true
  open "$HOME/Applications/RigBuilder.app"
else
  echo "==> [6/6] Skipping local app install (--no-install)"
fi

echo "==> Done! Release ${TAG} ready (SHA-256: ${SHA256})"
