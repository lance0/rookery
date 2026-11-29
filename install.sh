#!/bin/sh
# rookery installer - https://github.com/lance0/rookery
# Usage: curl -fsSL https://raw.githubusercontent.com/lance0/rookery/main/install.sh | sh

set -e

REPO="lance0/rookery"
INSTALL_DIR="${INSTALL_DIR:-/usr/local/bin}"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/rookery"

# Detect OS and architecture
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)

case "$OS" in
  linux)
    case "$ARCH" in
      x86_64)  TARGET="x86_64-unknown-linux-gnu" ;;
      aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
      arm64)   TARGET="aarch64-unknown-linux-gnu" ;;
      *) echo "Unsupported architecture: $ARCH"; exit 1 ;;
    esac
    ;;
  *)
    echo "Rookery requires Linux with an NVIDIA GPU."
    echo "Unsupported OS: $OS"
    exit 1
    ;;
esac

# Get latest version
VERSION=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | grep '"tag_name"' | cut -d'"' -f4)
if [ -z "$VERSION" ]; then
  echo "Failed to get latest version"
  exit 1
fi

URL="https://github.com/$REPO/releases/download/$VERSION/rookery-$TARGET.tar.gz"
SUMS_URL="https://github.com/$REPO/releases/download/$VERSION/SHA256SUMS"

echo "Installing rookery $VERSION for $TARGET..."

# Download, verify, then extract. The archive is never piped straight into tar:
# a truncated download or a swapped-in artifact would otherwise be unpacked and
# installed without complaint.
TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT

ARCHIVE="$TMPDIR/rookery-$TARGET.tar.gz"
SUMS_FILE="$TMPDIR/SHA256SUMS"
SUMS_PATTERN="^[0-9a-f]{64} [ *]rookery-$TARGET\.tar\.gz\$"

curl -fsSL -o "$ARCHIVE" "$URL"
curl -fsSL -o "$SUMS_FILE" "$SUMS_URL"

if ! grep -Eq "$SUMS_PATTERN" "$SUMS_FILE"; then
  echo "error: SHA256SUMS has no entry for rookery-$TARGET.tar.gz" >&2
  exit 1
fi

# Check only this target's line; --ignore-missing is irrelevant here, and other
# targets' archives are not downloaded.
if ! (cd "$TMPDIR" && grep -E "$SUMS_PATTERN" "$SUMS_FILE" | sha256sum -c -); then
  echo "error: checksum verification failed for rookery-$TARGET.tar.gz" >&2
  exit 1
fi

tar xzf "$ARCHIVE" -C "$TMPDIR"

# Create install directory if it doesn't exist
if [ ! -d "$INSTALL_DIR" ]; then
  echo "Creating $INSTALL_DIR..."
  sudo mkdir -p "$INSTALL_DIR"
fi

# Install binaries
if [ -w "$INSTALL_DIR" ]; then
  mv "$TMPDIR/rookeryd" "$INSTALL_DIR/rookeryd"
  mv "$TMPDIR/rookery" "$INSTALL_DIR/rookery"
else
  echo "Installing to $INSTALL_DIR (requires sudo)..."
  sudo mv "$TMPDIR/rookeryd" "$INSTALL_DIR/rookeryd"
  sudo mv "$TMPDIR/rookery" "$INSTALL_DIR/rookery"
fi

# Create config directory and seed example config if no config exists
mkdir -p "$CONFIG_DIR"
if [ ! -f "$CONFIG_DIR/config.toml" ]; then
  if [ -f "$TMPDIR/config.example.toml" ]; then
    cp "$TMPDIR/config.example.toml" "$CONFIG_DIR/config.toml"
    echo "Created default config at $CONFIG_DIR/config.toml"
  fi
else
  echo "Config already exists at $CONFIG_DIR/config.toml (not overwritten)"
fi

# Render the systemd unit into a durable location. The template ships inside the
# release archive, but $TMPDIR is deleted when this script exits, so a path into
# it is useless to the user. Filling the placeholders here also means the unit
# works as printed: bindir is whatever was installed above, and User/HF_HOME are
# the invoking user's, not root's.
SERVICE_PATH="$CONFIG_DIR/rookery.service"

# Escape the replacement side of a sed expression; paths may contain `&`, `\`,
# or the `|` delimiter we use.
escape_sed() {
  printf '%s' "$1" | sed 's/[&|\\]/\\&/g'
}

if [ -f "$TMPDIR/rookery.service.in" ]; then
  SERVICE_USER="${SUDO_USER:-$(whoami)}"
  SERVICE_HOME=""
  if [ -n "$SUDO_USER" ]; then
    SERVICE_HOME=$(getent passwd "$SUDO_USER" | cut -d: -f6)
  fi
  [ -n "$SERVICE_HOME" ] || SERVICE_HOME="$HOME"
  HF_HOME_DIR="${HF_HOME:-$SERVICE_HOME/.cache/huggingface}"

  # Render to a temporary file and rename, so a failed render cannot leave a
  # half-written unit at the path we tell the user to install.
  SERVICE_TMP=$(mktemp "$CONFIG_DIR/.rookery.service.XXXXXX")
  sed -e "s|@BINDIR@|$(escape_sed "$INSTALL_DIR")|g" \
      -e "s|@USER@|$(escape_sed "$SERVICE_USER")|g" \
      -e "s|@HF_HOME@|$(escape_sed "$HF_HOME_DIR")|g" \
      "$TMPDIR/rookery.service.in" > "$SERVICE_TMP"
  # mktemp creates 0600; a unit meant to be copied to /etc/systemd/system and
  # reviewed by the user should be world-readable.
  chmod 644 "$SERVICE_TMP"
  mv "$SERVICE_TMP" "$SERVICE_PATH"
  echo "Rendered systemd unit at $SERVICE_PATH"
else
  echo "warning: rookery.service.in missing from archive; no systemd unit rendered" >&2
  SERVICE_PATH=""
fi

echo ""
echo "Installed rookeryd and rookery to $INSTALL_DIR"
echo ""
echo "Next steps:"
echo "  1. Edit config:    \$EDITOR $CONFIG_DIR/config.toml"
echo "  2. Set llama_server path to your llama-server binary"
echo "  3. Start daemon:   rookeryd &"
echo ""
if [ -n "$SERVICE_PATH" ]; then
  echo "For systemd setup, install the rendered unit (paths and user already filled in):"
  echo "  sudo cp $SERVICE_PATH /etc/systemd/system/rookery.service"
  echo "  sudo systemctl daemon-reload && sudo systemctl enable --now rookery"
  echo ""
fi
echo "Run 'rookery --help' to get started"
