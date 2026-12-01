#!/usr/bin/env bash
# uninstall.sh — remove Alphacode installed by install.sh
set -euo pipefail

# --- Determine paths (mirrors install.sh and launcher_dir() in Rust) ---
PREFIX="${R3V_CODE_PREFIX:-$HOME/.local}"
BIN_DIR="${R3V_CODE_BIN_DIR:-$PREFIX/bin}"
TARGET="$BIN_DIR/r3v_code"

# Custom install dir overrides everything.
if [ -n "${R3V_CODE_INSTALL_DIR:-}" ]; then
  BIN_DIR="$R3V_CODE_INSTALL_DIR"
  TARGET="$BIN_DIR/r3v_code"
fi

# R3V_CODE_HOME sandboxed layout.
if [ -n "${R3V_CODE_HOME:-}" ]; then
  BIN_DIR="$R3V_CODE_HOME/bin"
  TARGET="$BIN_DIR/r3v_code"
fi

HOME_DIR="${R3V_CODE_HOME:-$HOME/.r3v_code}"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/r3v_code"

# --- Remove launcher binary ---
found_any=false
for candidate in \
  "$TARGET" \
  "$HOME/.local/bin/r3v_code" \
  "$HOME/.local/bin/r3v_code.exe" \
; do
  if [ -e "$candidate" ] || [ -L "$candidate" ]; then
    rm -f "$candidate"
    echo "Removed $candidate"
    found_any=true
  fi
done

if [ "$found_any" = false ]; then
  echo "No r3v_code binary found — nothing to do." >&2
  exit 0
fi

# --- Remove data directory (~/.r3v_code) ---
if [ -d "$HOME_DIR" ]; then
  rm -rf "$HOME_DIR"
  echo "Removed $HOME_DIR"
fi

# --- Remove config directory (~/.config/r3v_code) ---
if [ -d "$CONFIG_DIR" ]; then
  rm -rf "$CONFIG_DIR"
  echo "Removed $CONFIG_DIR"
fi

# --- macOS hotkey LaunchAgent ---
PLIST="$HOME/Library/LaunchAgents/com.r3v_code.hotkey.plist"
if [ -f "$PLIST" ]; then
  launchctl unload "$PLIST" 2>/dev/null || true
  rm -f "$PLIST"
  echo "Removed $PLIST"
fi

echo ""
echo "Alphacode has been uninstalled."
