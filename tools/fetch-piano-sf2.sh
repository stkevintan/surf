#!/usr/bin/env sh
# Download and verify the CC0 FreePats Upright Piano KW (small) SoundFont (.sf2)
# and install it into Surf's soundfonts directory so Surf upgrades its default
# piano from the built-in synth to a real sampled piano automatically.
#
# Asset:   FreePats Upright Piano KW (small, 2019-07-03)
# License: Creative Commons CC0 1.0 Public Domain
# Source:  https://freepats.zenvoid.org/Piano/acoustic-grand-piano.html
#
# Usage:
#   sh tools/fetch-piano-sf2.sh [DEST_DIR]
#
# If DEST_DIR is omitted, installs into Surf's default soundfonts directory:
#   - $SURF_STATE_DIR/soundfonts (if SURF_STATE_DIR is set)
#   - macOS: ~/Library/Application Support/Surf/soundfonts
#   - Linux: ${XDG_DATA_HOME:-$HOME/.local/share}/surf/soundfonts

set -eu

URL="https://freepats.zenvoid.org/Piano/UprightPianoKW/UprightPianoKW-small-SF2-20190703.7z"
ARCHIVE_NAME="UprightPianoKW-small-SF2-20190703.7z"
ARCHIVE_SHA256="3bd025e7c2ffa9e6f3f99215ce383c9cebbac991cfbf9be1453cdb4328ec3492"
INNER_SF2="UprightPianoKW-small-SF2-20190703/UprightPianoKW-small-20190703.sf2"
SF2_NAME="UprightPianoKW-small-20190703.sf2"
SF2_SHA256="cf2a98eb38a32c4954b4b6e2caae4112d62dd8e892eceefdd7942b0e7d01ac2f"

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

extract_7z() {
    archive="$1"
    outdir="$2"
    if command -v 7zz >/dev/null 2>&1; then
        7zz x -y -o"$outdir" "$archive" >/dev/null
    elif command -v 7z >/dev/null 2>&1; then
        7z x -y -o"$outdir" "$archive" >/dev/null
    elif command -v 7za >/dev/null 2>&1; then
        7za x -y -o"$outdir" "$archive" >/dev/null
    elif command -v bsdtar >/dev/null 2>&1; then
        bsdtar -xf "$archive" -C "$outdir"
    elif [ "$(uname -s)" = "Darwin" ] && command -v tar >/dev/null 2>&1; then
        tar -xf "$archive" -C "$outdir"
    else
        echo "error: need 7zz, 7z, 7za, or bsdtar to extract .7z archive" >&2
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

ARCHIVE_PATH="$TMP_DIR/$ARCHIVE_NAME"
echo "Downloading FreePats Upright Piano KW (CC0, ~5.8 MiB)..."
curl -fSL --retry 3 -o "$ARCHIVE_PATH" "$URL"

ACTUAL_ARCHIVE="$(sha256_file "$ARCHIVE_PATH")"
if [ "$ACTUAL_ARCHIVE" != "$ARCHIVE_SHA256" ]; then
    echo "error: archive SHA-256 mismatch" >&2
    echo "  expected: $ARCHIVE_SHA256" >&2
    echo "  actual:   $ACTUAL_ARCHIVE" >&2
    exit 1
fi

echo "Extracting SoundFont..."
extract_7z "$ARCHIVE_PATH" "$TMP_DIR"

EXTRACTED="$TMP_DIR/$INNER_SF2"
if [ ! -f "$EXTRACTED" ]; then
    echo "error: expected $INNER_SF2 inside archive" >&2
    exit 1
fi

ACTUAL_SF2="$(sha256_file "$EXTRACTED")"
if [ "$ACTUAL_SF2" != "$SF2_SHA256" ]; then
    echo "error: SoundFont SHA-256 mismatch" >&2
    echo "  expected: $SF2_SHA256" >&2
    echo "  actual:   $ACTUAL_SF2" >&2
    exit 1
fi

mkdir -p "$DEST_DIR"
TMP_TARGET="$DEST_DIR/.$SF2_NAME.tmp.$$"
cp "$EXTRACTED" "$TMP_TARGET"
mv -f "$TMP_TARGET" "$TARGET"

echo "Installed verified CC0 piano SoundFont to:"
echo "  $TARGET"
echo "Restart Surf (or click SCAN in Library) to use it as the default Surf Piano."
