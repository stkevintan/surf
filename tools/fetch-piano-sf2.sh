#!/usr/bin/env sh
# Download and verify Signal's A320U General MIDI SoundFont (.sf2) and install
# it into Surf's soundfonts directory.
#
# Surf downloads A320U.sf2 automatically on first launch unless disabled with
# SURF_AUTO_DOWNLOAD_SOUNDFONT=0. This script lets you pre-install or cache it
# manually.
#
# Asset:   A320U General MIDI SoundFont (~9.25 MiB, 128 GM instruments + drums)
# Author:  Milton Paredes (Copyright 2005)
# License: GNU GPL v2 (separate asset; not bundled in Surf's source or binaries)
#          https://cdn.jsdelivr.net/gh/ryohey/signal@4569a31/public/A320U-license.txt
# Source:  https://github.com/ryohey/signal (public/A320U.sf2)
#
# Usage:
#   sh tools/fetch-piano-sf2.sh [DEST_DIR]
#
# If DEST_DIR is omitted, installs into Surf's default soundfonts directory:
#   - $SURF_STATE_DIR/soundfonts (if SURF_STATE_DIR is set)
#   - macOS: ~/Library/Application Support/Surf/soundfonts
#   - Linux: ${XDG_DATA_HOME:-$HOME/.local/share}/surf/soundfonts

set -eu

URL="https://cdn.jsdelivr.net/gh/ryohey/signal@4569a31/public/A320U.sf2"
SF2_NAME="A320U.sf2"
SF2_SHA256="c3455f5ce7425e5ec737b4c6e8dd2ea2bd4ad407908853413ce7c44480bf89c8"

default_dest_dir() {
    if [ -n "${SURF_STATE_DIR:-}" ]; then
        printf '%s/soundfonts' "$SURF_STATE_DIR"
        return
    fi
    case "$(uname -s)" in
        Darwin)
            printf '%s/Library/Application Support/Surf/soundfonts' "$HOME"
            ;;
        *)
            printf '%s/surf/soundfonts' "${XDG_DATA_HOME:-$HOME/.local/share}"
            ;;
    esac
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print tolower($NF)}'
    else
        echo "error: need sha256sum, shasum, or openssl to verify download" >&2
        exit 1
    fi
}

DEST_DIR="${1:-$(default_dest_dir)}"
TARGET="$DEST_DIR/$SF2_NAME"

if [ -f "$TARGET" ]; then
    ACTUAL="$(sha256_file "$TARGET")"
    if [ "$ACTUAL" = "$SF2_SHA256" ]; then
        echo "Already installed and verified: $TARGET"
        exit 0
    fi
    echo "Existing file hash mismatch ($ACTUAL); re-downloading..." >&2
fi

if ! command -v curl >/dev/null 2>&1; then
    echo "error: curl is required to download $URL" >&2
    exit 1
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/surf-sf2.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

DOWNLOADED="$TMP_DIR/$SF2_NAME"
echo "Downloading A320U General MIDI SoundFont (GPL v2, ~9.25 MiB)..."
curl -fSL --retry 3 -o "$DOWNLOADED" "$URL"

ACTUAL_SF2="$(sha256_file "$DOWNLOADED")"
if [ "$ACTUAL_SF2" != "$SF2_SHA256" ]; then
    echo "error: SoundFont SHA-256 mismatch" >&2
    echo "  expected: $SF2_SHA256" >&2
    echo "  actual:   $ACTUAL_SF2" >&2
    exit 1
fi

mkdir -p "$DEST_DIR"
TMP_TARGET="$DEST_DIR/.$SF2_NAME.tmp.$$"
cp "$DOWNLOADED" "$TMP_TARGET"
mv -f "$TMP_TARGET" "$TARGET"

echo "Installed verified A320U General MIDI SoundFont to:"
echo "  $TARGET"
echo "Restart Surf (or click Rescan in Library) to use it."
