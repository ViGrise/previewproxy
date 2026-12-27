#!/usr/bin/env bash
set -euo pipefail

REPO="vigrise/previewproxy"
BIN_NAME="previewproxy"
INSTALL_DIR="${INSTALL_DIR:-/usr/local/bin}"
VERSION="${VERSION:-latest}"

# Detect OS
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
case "$OS" in
  linux | darwin) ;;
  *) echo "Unsupported OS: $OS" >&2; exit 1 ;;
esac

# Detect architecture
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64)  ARCH="x86_64" ;;
  aarch64 | arm64) ARCH="arm64" ;;
  *) echo "Unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

if [ "$OS-$ARCH" = "darwin-x86_64" ]; then
  case "$VERSION" in
    v1.[0-8].*) ;;
    *)
      echo "Releases after v1.8.0 have no binary for macOS on Intel." >&2
      echo "Use the Docker image, build from source, or set VERSION=v1.8.0." >&2
      exit 1
      ;;
  esac
fi

ARTIFACT="${BIN_NAME}-${OS}-${ARCH}"
if [ "$VERSION" = "latest" ]; then
  URL_BASE="https://github.com/${REPO}/releases/latest/download"
else
  URL_BASE="https://github.com/${REPO}/releases/download/${VERSION}"
fi
DEST="${INSTALL_DIR}/${BIN_NAME}"

download() {
  if command -v curl &>/dev/null; then
    curl -fL --progress-bar "$1" -o "$2"
  elif command -v wget &>/dev/null; then
    wget -qO "$2" --show-progress "$1"
  else
    echo "curl or wget is required" >&2
    exit 1
  fi
}

sha256() {
  if command -v sha256sum &>/dev/null; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${ARTIFACT}..."
download "${URL_BASE}/${ARTIFACT}" "${TMP_DIR}/${ARTIFACT}"

# Releases up to v1.8.0 publish no checksums.
if download "${URL_BASE}/SHA256SUMS" "${TMP_DIR}/SHA256SUMS" 2>/dev/null; then
  EXPECTED="$(awk -v name="$ARTIFACT" '$2 == name { print $1 }' "${TMP_DIR}/SHA256SUMS")"
  if [ -z "$EXPECTED" ] || [ "$EXPECTED" != "$(sha256 "${TMP_DIR}/${ARTIFACT}")" ]; then
    echo "Checksum of ${ARTIFACT} does not match" >&2
    exit 1
  fi
else
  echo "Warning: this release publishes no checksums, so the download is not verified" >&2
fi

chmod 755 "${TMP_DIR}/${ARTIFACT}"
mv "${TMP_DIR}/${ARTIFACT}" "$DEST"
echo "Installed to $DEST"
"$DEST" --version
