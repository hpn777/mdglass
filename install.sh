#!/usr/bin/env bash
# mdglass installer for Ubuntu. Run as your normal user; sudo is used only for
# the copy steps that need it.
#   ./install.sh                 build + install mdglass to /usr/local/bin
#   ./install.sh --with-desktop  also add the GNOME viewer + terminal entries
#                                to the file manager's "Open With" menus
#   ./install.sh --uninstall     remove the binary and desktop entry
#   PREFIX=~/.local/bin ./install.sh   install without sudo
set -euo pipefail

BIN_NAME=mdglass
PREFIX="${PREFIX:-/usr/local/bin}"
# Resolve relative PREFIX before changing directory into the repository root.
case "$PREFIX" in
    /*) ;;
    *) PREFIX="$PWD/$PREFIX" ;;
esac
ACTION=install
DESKTOP=0
for arg in "$@"; do
    case "$arg" in
        --with-desktop) DESKTOP=1 ;;
        --uninstall) ACTION=uninstall ;;
        -h|--help) sed -n '2,8s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) echo "mdglass: unknown option $arg (try --help)" >&2; exit 2 ;;
    esac
done
cd "$(dirname "$0")"

if [ "$(id -u)" -eq 0 ] && [ -n "${SUDO_USER:-}" ]; then
    echo "mdglass: run ./install.sh without sudo; it asks for sudo only when installing." >&2
    exit 1
fi

# Prints "sudo" when writing into directory $1 needs it.
# Always assign the result to a variable (SUDO="$(sudo_for ...)") so `set -e`
# propagates a non-zero exit status instead of silently executing without sudo.
sudo_for() {
    local dir="$1"
    while [ ! -d "$dir" ]; do dir="$(dirname "$dir")"; done
    if [ -w "$dir" ]; then
        echo ""
    elif command -v sudo >/dev/null 2>&1; then
        echo "sudo"
    else
        echo "mdglass: $1 is not writable and sudo is unavailable; try PREFIX=\$HOME/.local/bin" >&2
        exit 1
    fi
}

# Keep local installs under /usr/local/share so they never collide with
# dpkg-owned files in /usr/share.
case "$PREFIX" in
    "$HOME"/*) SHARE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}" ;;
    /usr/local|/usr/local/*) SHARE_DIR=/usr/local/share ;;
    *) SHARE_DIR=/usr/share ;;
esac
APPS_DIR="$SHARE_DIR/applications"
MAN_DIR="$SHARE_DIR/man/man1"
DESKTOP_FILE="$APPS_DIR/io.github.hpn777.MdGlass.desktop"
TERM_DESKTOP_FILE="$APPS_DIR/mdglass-terminal.desktop"
ICON_DIR="$SHARE_DIR/icons/hicolor"
ICON_FILE="$ICON_DIR/scalable/apps/io.github.hpn777.MdGlass.svg"
MAN_FILE="$MAN_DIR/mdglass.1"

if [ "$ACTION" = uninstall ]; then
    SUDO_BIN="$(sudo_for "$PREFIX")"
    SUDO_APPS="$(sudo_for "$APPS_DIR")"
    SUDO_ICON="$(sudo_for "$ICON_DIR")"
    SUDO_MAN="$(sudo_for "$MAN_DIR")"
    $SUDO_BIN rm -f "$PREFIX/$BIN_NAME"
    $SUDO_MAN rm -f "$MAN_FILE"
    $SUDO_APPS rm -f "$DESKTOP_FILE" "$TERM_DESKTOP_FILE"
    [ -e "$ICON_FILE" ] && $SUDO_ICON rm -f "$ICON_FILE"
    command -v update-desktop-database >/dev/null 2>&1 && $SUDO_APPS update-desktop-database "$APPS_DIR" >/dev/null 2>&1 || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && $SUDO_ICON gtk-update-icon-cache -qf "$ICON_DIR" >/dev/null 2>&1 || true
    echo ">> mdglass uninstalled."
    exit 0
fi

# 1. Rust toolchain (installs rustup with the minimal profile if cargo is absent)
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi
if ! command -v cargo >/dev/null 2>&1; then
    echo ">> Rust toolchain not found - installing rustup (minimal profile)..."
    if ! command -v curl >/dev/null 2>&1; then
        if command -v apt-get >/dev/null 2>&1; then
            sudo apt-get update -q && sudo apt-get install -y curl
        else
            echo "mdglass: curl is required to install rustup; install curl and retry" >&2
            exit 1
        fi
    fi
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
    # shellcheck disable=SC1091
    . "${CARGO_HOME:-$HOME/.cargo}/env"
fi
if ! command -v cc >/dev/null 2>&1; then
    if command -v apt-get >/dev/null 2>&1; then
        echo ">> C linker not found - installing build-essential..."
        sudo apt-get update -q && sudo apt-get install -y build-essential
    else
        echo "mdglass: a C compiler/linker (cc) is required to build mdglass" >&2
        exit 1
    fi
fi

# 2. Build release binary
echo ">> Building mdglass (release)..."
cargo build --release --locked
TARGET_DIR="$(cargo metadata --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -1)"
BIN="$TARGET_DIR/release/$BIN_NAME"
[ -f "$BIN" ] || { echo "mdglass: build produced no binary at $BIN" >&2; exit 1; }

# 3. Install binary and manpage
SUDO_BIN="$(sudo_for "$PREFIX")"
SUDO_MAN="$(sudo_for "$MAN_DIR")"
$SUDO_BIN install -Dm755 "$BIN" "$PREFIX/$BIN_NAME"
$SUDO_MAN install -Dm644 packaging/mdglass.1 "$MAN_FILE"
echo ">> Installed $PREFIX/$BIN_NAME ($("$PREFIX/$BIN_NAME" --version))"
case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *) echo ">> Note: $PREFIX is not on your PATH" ;;
esac

# 4. Optional "Open With" entries + icon.
if [ "$DESKTOP" = 1 ]; then
    SUDO_APPS="$(sudo_for "$APPS_DIR")"
    SUDO_ICON="$(sudo_for "$ICON_DIR")"
    # Escape & and \ for safe replacement in desktop Exec= lines without sed delimiter issues.
    BIN_PATH="$PREFIX/$BIN_NAME"
    awk -v bin="$BIN_PATH" 'sub(/^Exec=mdglass /, "Exec=" bin " ") || 1' \
        packaging/io.github.hpn777.MdGlass.desktop \
        | $SUDO_APPS install -Dm644 /dev/stdin "$DESKTOP_FILE"
    awk -v bin="$BIN_PATH" 'sub(/^Exec=mdglass /, "Exec=" bin " ") || 1' \
        packaging/mdglass-terminal.desktop \
        | $SUDO_APPS install -Dm644 /dev/stdin "$TERM_DESKTOP_FILE"
    $SUDO_ICON install -Dm644 packaging/io.github.hpn777.MdGlass.svg "$ICON_FILE"
    command -v update-desktop-database >/dev/null 2>&1 && $SUDO_APPS update-desktop-database "$APPS_DIR" >/dev/null 2>&1 || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 && $SUDO_ICON gtk-update-icon-cache -qf "$ICON_DIR" >/dev/null 2>&1 || true
    echo ">> Added desktop entries and icon ($APPS_DIR)"
fi

echo ">> Done. Try: mdglass README.md"
