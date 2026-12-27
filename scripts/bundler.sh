#!/usr/bin/env bash
set -euo pipefail

BINARY_NAME="tiles"
# Folder where final tar.gz will be created
DIST_DIR="dist"
# Folder where we store the modelfiles, which will be copied to installer
MODELFILE_DIR="modelfiles"
# Py server folder, which will be copied to installer
SERVER_DIR="server"
# cargo build mode for production
TARGET="release"

# Fetching the tiles binary version from its cargo.toml version
VERSION=$(grep '^version' tiles/Cargo.toml | head -1 | awk -F'"' '{print $2}')
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)
case "${OS}" in
  darwin) STACK_SPEC="server/stack/macos/venvstacks.toml" ;;
  linux) STACK_SPEC="server/stack/linux/venvstacks.toml" ;;
  *) echo "Unsupported OS for venvstack bundle: ${OS}" >&2; exit 1 ;;
esac
case "${ARCH}" in
  x86_64) PI_ARCH="x64" ;;
  aarch64|arm64) PI_ARCH="arm64" ;;
  *) echo "Unsupported architecture for Pi bundle: ${ARCH}" >&2; exit 1 ;;
esac
PI_TARBALL="pi-${OS}-${PI_ARCH}.tar.gz"

# Name for final tar.gz 
OUT_NAME="${BINARY_NAME}-v${VERSION}-${ARCH}-${OS}"

echo "🚀 Building ${BINARY_NAME} (${TARGET} mode)..."

cargo build -p tiles --${TARGET}


# Destination where the release binary is generated
CLI_BIN_PATH="target/${TARGET}/${BINARY_NAME}"
  
chmod +x "${CLI_BIN_PATH}"

if [[ "${OS}" == "darwin" ]]; then
  echo "Signing the Tiles binary..."

  codesign --force \
    --sign "$DEVELOPER_ID_APPLICATION"\
    --options runtime \
    --timestamp \
    --strict \
    "${CLI_BIN_PATH}"
fi


mkdir -p "${DIST_DIR}/tmp"

cp "${CLI_BIN_PATH}"  "${DIST_DIR}/tmp/"

echo "Embedding Pi"
PI_VERSION=$(grep '^pi' toolchain.toml | head -1 | awk -F'"' '{print $2}')
curl -fsSL --retry 3 "https://github.com/badlogic/pi-mono/releases/download/${PI_VERSION}/${PI_TARBALL}" \
  | tar -xz -C "${DIST_DIR}/tmp"

# removing unnecessary files
# rm -rf "${DIST_DIR}/tmp/pi/examples"

# Signing the pi binary

if [[ "${OS}" == "darwin" ]]; then
  echo "Signing Pi binary..."

  codesign --force \
    --sign "$DEVELOPER_ID_APPLICATION" \
    --options runtime \
    --timestamp \
    --entitlements entitleme.plist \
    --strict \
    "${DIST_DIR}/tmp/pi/pi"
fi


echo "🧩 Provisioning llama-server binary into ${SERVER_DIR}/bin..."
./scripts/fetch_llama_server.sh

if [[ "${OS}" == "darwin" ]]; then
  echo "Signing llama-server binaries..."
  for f in "${SERVER_DIR}/bin/llama-server" "${SERVER_DIR}/bin/"*.dylib; do
    [[ -e "$f" ]] || continue
    codesign --force \
      --sign "$DEVELOPER_ID_APPLICATION" \
      --options runtime \
      --timestamp \
      --entitlements entitleme.plist \
      --strict \
      "$f"
  done
fi

# flushing this folder, else the final zip will have previous app-server zips too (#84)
rm -rf "${SERVER_DIR}/stack_export_prod"

echo "🔒 Locking the venvstack...."

venvstacks lock "${STACK_SPEC}"

echo "🛠️ Building the venvstack...."

venvstacks build "${STACK_SPEC}"

echo "📦 Publishing the venvstack...."

venvstacks publish --tag-outputs --output-dir ../../stack_export_prod "${STACK_SPEC}"

cp -r "${SERVER_DIR}" "${DIST_DIR}/tmp/"

rm -rf "${DIST_DIR}/tmp/server/__pycache__"
# rm -rf "${DIST_DIR}/tmp/server/mem_agent/__pycache__"
# rm -rf "${DIST_DIR}/tmp/server/backend/__pycache__"
rm -rf "${DIST_DIR}/tmp/server/.venv"
rm -rf "${DIST_DIR}/tmp/server/stack"

cp -r "${MODELFILE_DIR}" "${DIST_DIR}/tmp/"

echo "🖥️ Embedding the web UI and the desktop app..."
./scripts/fetch_tiles_ui.sh
cp -r ui "${DIST_DIR}/tmp/"
if [[ -d desktop ]]; then
  if [[ "${OS}" == "darwin" ]]; then
    APP_PLIST="desktop/Tiles.app/Contents/Info.plist"

    plutil -replace NSLocalNetworkUsageDescription \
      -string "Tiles uses your local network to discover nearby devices, enable remote inference and sync data." \
      "$APP_PLIST"

    plutil -replace NSBonjourServices \
      -json '["_irohv1._udp"]' \
      "$APP_PLIST"

    codesign --force \
      --sign "$DEVELOPER_ID_APPLICATION" \
      --options runtime \
      --timestamp \
      --strict \
      desktop/Tiles.app
  fi
  cp -R desktop "${DIST_DIR}/tmp/"
fi

echo "📦 Creating ${OUT_NAME}.tar.gz..."
tar --exclude-from=scripts/tar.exclude -czf "${DIST_DIR}/${OUT_NAME}.tar.gz" -C "${DIST_DIR}/tmp" .

rm -rf "${DIST_DIR}/tmp"

echo "✅ Bundle created: ${DIST_DIR}/${OUT_NAME}.tar.gz"
