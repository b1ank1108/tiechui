#!/bin/sh
# Installs chui and tiechui, plus the bundled rg, from a GitHub release.
# Usage: curl -fsSL https://github.com/b1ank1108/tiechui/releases/latest/download/install.sh | sh
# Environment: TIECHUI_VERSION (default: latest), TIECHUI_INSTALL_DIR (default: ~/.local/bin),
#   TIECHUI_NON_INTERACTIVE (1/true/yes to skip prompts).
set -eu

repo="https://github.com/b1ank1108/tiechui"
dir="${TIECHUI_INSTALL_DIR:-$HOME/.local/bin}"
# chui looks for its bundled rg here, so the user's own rg on PATH is never replaced.
libexec="$(dirname "$dir")/libexec/tiechui"
non_interactive="${TIECHUI_NON_INTERACTIVE:-false}"
os=""

fail() {
    echo "install.sh: $*" >&2
    exit 1
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$1" -o "$2"
    elif command -v wget >/dev/null 2>&1; then
        wget -q "$1" -O "$2"
    else
        fail "curl or wget is required"
    fi
}

controlling_tty() {
    if [ "$os" = apple-darwin ]; then
        # macOS cannot poll /dev/tty for keyboard events; resolve the real controlling device.
        tty_name=$(ps -p "$$" -o tty= 2>/dev/null | awk '{ print $1 }')
        case "$tty_name" in
            "" | "?" | "??") return 1 ;;
            /dev/*) tty_path="$tty_name" ;;
            *) tty_path="/dev/$tty_name" ;;
        esac
        if [ -r "$tty_path" ] && [ -w "$tty_path" ]; then
            printf '%s\n' "$tty_path"
            return 0
        fi
        return 1
    fi
    if ( : <>/dev/tty ) 2>/dev/null; then
        printf '/dev/tty\n'
        return 0
    fi
    return 1
}

prompt_yes_no() {
    prompt="$1"
    case "$non_interactive" in
        1 | [Tt][Rr][Uu][Ee] | [Yy][Ee][Ss]) return 1 ;;
    esac
    if [ ! -t 1 ]; then
        return 1
    fi

    if [ -t 0 ]; then
        printf '%s [y/N] ' "$prompt"
        if ! IFS= read -r answer; then
            return 1
        fi
    elif tty_device=$(controlling_tty); then
        printf '%s [y/N] ' "$prompt" >"$tty_device"
        if ! IFS= read -r answer <"$tty_device"; then
            return 1
        fi
    else
        return 1
    fi

    case "$answer" in
        y | Y | yes | YES) return 0 ;;
        *) return 1 ;;
    esac
}

maybe_launch() {
    if ! prompt_yes_no "Start chui now?"; then
        return 0
    fi
    if [ -t 0 ]; then
        "$dir/chui" || true
    elif tty_device=$(controlling_tty); then
        "$dir/chui" <"$tty_device" || true
    fi
}

main() {
    case "$(uname -s)" in
        Darwin) os=apple-darwin ;;
        Linux) os=unknown-linux-gnu ;;
        *) fail "unsupported OS $(uname -s); on Windows use install.ps1" ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) cpu=x86_64 ;;
        arm64 | aarch64) cpu=aarch64 ;;
        *) fail "unsupported CPU $(uname -m)" ;;
    esac
    # An x86_64 shell under Rosetta still runs on Apple silicon.
    if [ "$os" = apple-darwin ] && [ "$cpu" = x86_64 ] &&
        [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
        cpu=aarch64
    fi

    version="${TIECHUI_VERSION:-}"
    if [ -z "$version" ]; then
        if command -v curl >/dev/null 2>&1; then
            latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$repo/releases/latest")
        else
            latest=$(wget -S --spider "$repo/releases/latest" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tail -n 1)
        fi
        version=${latest##*/}
    fi
    version=${version#v}
    case "$version" in
        [0-9]*) ;;
        *) fail "could not determine the latest version; set TIECHUI_VERSION" ;;
    esac

    asset="tiechui-$version-$cpu-$os.tar.gz"
    temp=$(mktemp -d)
    trap 'rm -rf "$temp"' EXIT INT TERM
    echo "Downloading $asset"
    fetch "$repo/releases/download/v$version/$asset" "$temp/$asset"
    fetch "$repo/releases/download/v$version/SHA256SUMS" "$temp/SHA256SUMS"

    expected=$(awk -v name="$asset" '$2 == name { print $1 }' "$temp/SHA256SUMS")
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$temp/$asset" | awk '{ print $1 }')
    else
        actual=$(shasum -a 256 "$temp/$asset" | awk '{ print $1 }')
    fi
    [ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "checksum mismatch for $asset"

    tar -xzf "$temp/$asset" -C "$temp" chui tiechui
    # Older releases do not bundle rg.
    if tar -tzf "$temp/$asset" | grep -qx rg; then
        tar -xzf "$temp/$asset" -C "$temp" rg
        mkdir -p "$libexec"
        mv -f "$temp/rg" "$libexec/rg"
        chmod 755 "$libexec/rg"
    fi
    mkdir -p "$dir"
    for name in chui tiechui; do
        mv -f "$temp/$name" "$dir/$name"
        chmod 755 "$dir/$name"
    done
    echo "Installed chui $version to $dir"

    case ":$PATH:" in
        *":$dir:"*) ;;
        *) echo "Add $dir to PATH, for example: export PATH=\"$dir:\$PATH\"" ;;
    esac

    maybe_launch
}

if [ "${TIECHUI_INSTALL_SOURCE_ONLY:-0}" != 1 ]; then
    main "$@"
fi
