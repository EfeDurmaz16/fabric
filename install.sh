#!/bin/sh
# The call at EOF prevents a partial script download from starting an install.
set -eu
# `fabric dashboard` refuses to run from a directory others can write.
umask 022

# The release this script installs. docs/release.md says how to move it: the
# tag and every digest change together. An empty digest is a target the
# release does not have.
release=v0.6.0

fail() {
    printf 'Fabric: %s\n' "$*" >&2
    exit 1
}

digest_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sum=$(sha256sum <"$1")
    else
        sum=$(shasum -a 256 <"$1")
    fi
    printf '%s\n' "${sum%% *}"
}

verify() {
    [ "$(digest_of "$1")" = "$2" ] || fail "SHA256 mismatch. Nothing installed."
}

# Makes a new terminal find $bin: one marked line at the end of the shell's
# startup file. fabric uninstall removes the same lines, so a change here is
# one in crates/fabric/src/install.rs too. $1 is empty to change nothing.
add_to_path() {
    case ":$PATH:" in *":$bin:"*) return ;; esac
    # The startup file expands these, not this script.
    # shellcheck disable=SC2016
    line='export PATH="$HOME/.local/bin:$PATH"'
    rc='' why=''
    shell=${SHELL:-}
    case "${shell##*/}" in
        zsh)
            rc=${ZDOTDIR:-$HOME}/.zshrc
            # Set there and not exported, it is invisible here.
            if [ -z "${ZDOTDIR:-}" ] && grep -q ZDOTDIR "$HOME/.zshenv" 2>/dev/null; then
                rc='' why="$HOME/.zshenv puts the zsh startup files elsewhere. "
            fi ;;
        bash)
            # A macOS terminal opens a login shell, which reads the first of these.
            if [ "$(uname -s)" = Darwin ]; then
                for name in .bash_profile .bash_login .profile; do
                    rc=$HOME/$name
                    if [ -e "$rc" ] || [ -L "$rc" ]; then break; fi
                done
            else
                rc=$HOME/.bashrc
            fi ;;
        fish)
            rc=${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish
            # shellcheck disable=SC2016
            line='set -gx PATH "$HOME/.local/bin" $PATH' ;;
    esac
    marked="$line # Added by the Fabric installer"
    dir=${rc%/*}
    if [ -z "$1" ] || [ -z "$rc" ]; then
        :
    elif [ -L "$rc" ] || { [ "$dir" != "$HOME" ] && [ -L "$dir" ]; }; then
        why="$rc is a symlink. "
    elif [ -e "$rc" ] && { [ ! -f "$rc" ] || [ ! -w "$rc" ]; }; then
        why="$rc cannot be written. "
    elif grep -Fqx -e "$line" -e "$marked" "$rc" 2>/dev/null; then
        printf '%s already adds %s to your PATH. Open a new terminal to use it.\n' "$rc" "$bin"
        return
    else
        # A last line without a line break must stay a line of its own.
        gap=
        if [ -s "$rc" ] && [ -n "$(tail -c 1 "$rc")" ]; then gap='\n'; fi
        if (mkdir -p "$dir" && printf "$gap%s\n" "$marked" >>"$rc") 2>/dev/null; then
            printf 'Added one line to the end of %s, so that a new terminal finds fabric:\n  %s\nTo use fabric in this terminal, run that line here.\n' "$rc" "$marked"
            return
        fi
        why="$rc cannot be written. "
    fi
    printf '%sYour shell does not look in %s, and nothing was changed. Add this line to its startup file:\n  %s\n' "$why" "$bin" "$line"
}

# Offers the next step. The script itself may be on standard input, so the
# answer comes from the terminal. $1 is empty to never ask.
next_step() {
    if [ -n "$1" ] && [ -z "${CI:-}" ] && [ -t 1 ] && [ -t 2 ] && (: </dev/tty) 2>/dev/null; then
        printf 'Set up this machine now? fabric init starts its Fabric node and makes no model call. [y/N] '
        read -r answer </dev/tty || answer=
        case "$answer" in
            y | Y | yes | Yes | YES)
                # It says itself what is missing. Fabric is installed either way.
                "$bin/fabric" init </dev/tty || :
                return ;;
        esac
    fi
    printf 'Next, set up this machine: fabric init\n'
}

install_fabric() {
    modify_path=1 ask=1
    while :; do
        case "${1:-}" in
            --no-modify-path) modify_path='' ;;
            --non-interactive) ask='' ;;
            *) break ;;
        esac
        shift
    done
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64)
            target=aarch64-apple-darwin
            digest=560b00503a6ec1c4cc15ab5c0a4e0b5ba53ac8e8bf7c58568eeade274303c6d2 ;;
        Darwin-x86_64)
            target=x86_64-apple-darwin
            digest=67301df416f380e0f2372224aba86499eaffe8d04cc6df74421fbc228fec5868 ;;
        Linux-aarch64)
            target=aarch64-unknown-linux-gnu
            digest=ea0b95566453fcdea47385741c029be4d72d3c03db92a8e9f5a75c62472bb243 ;;
        Linux-x86_64)
            target=x86_64-unknown-linux-gnu
            digest=819edd4239e3597706150b8cbf1a3037ecbf137fbacdce486b9169ce64b8683a ;;
        *) fail "Supported targets: macOS arm64 or x86_64, Linux arm64 or x86_64 with glibc 2.35+." ;;
    esac
    [ "$#" -ne 0 ] || [ -n "$digest" ] ||
        fail "Release $release has no build for Linux on arm64. A later release will. Nothing installed."
    bin=${HOME:?Missing HOME}/.local/bin
    mkdir -p "$bin"
    for name in fabric fabric-dashboard; do
        [ ! -d "$bin/$name" ] && [ ! -L "$bin/$name" ] ||
            fail "Refusing to replace $bin/$name, a directory or symlink. Nothing installed."
    done
    tmp=$(mktemp -d "$bin/.fabric-install.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    file=fabric-$target.tar.gz
    case "$#:${1:-}" in
        0:)
            curl -qfsSL --proto '=https' --max-time 120 -o "$tmp/$file" \
                "https://github.com/EfeDurmaz16/fabric/releases/download/$release/$file"
            verify "$tmp/$file" "$digest" ;;
        3:--artifact)
            # For pre-release tests, authenticate only to the GitHub artifact API.
            case "$2" in ''|*[!0-9]*) fail "Invalid artifact ID." ;; esac
            gh api "repos/EfeDurmaz16/fabric/actions/artifacts/$2/zip" > "$tmp/build.zip"
            verify "$tmp/build.zip" "$3"
            unzip -p "$tmp/build.zip" "$file" > "$tmp/$file" ;;
        *) fail "Usage: sh install.sh [--no-modify-path] [--non-interactive] [--artifact ID SHA256]" ;;
    esac
    tar -xOzf "$tmp/$file" "fabric-$target/fabric" > "$tmp/fabric"
    chmod 755 "$tmp/fabric"
    "$tmp/fabric" --version >/dev/null
    dashboard=
    if tar -tzf "$tmp/$file" | grep -x "fabric-$target/fabric-dashboard" >/dev/null; then
        dashboard=1
        tar -xOzf "$tmp/$file" "fabric-$target/fabric-dashboard" > "$tmp/fabric-dashboard"
        chmod 755 "$tmp/fabric-dashboard"
    fi
    # What this script put here, for fabric update and fabric uninstall. It
    # lists the old files too until the new ones are in place.
    receipt=$HOME/.local/share/fabric/installed
    mkdir -p "${receipt%/*}"
    {
        printf '# The files the Fabric installer put in %s, by SHA-256.\n' "$bin"
        for name in fabric fabric-dashboard; do
            [ ! -f "$tmp/$name" ] || printf '%s  %s\n' "$(digest_of "$tmp/$name")" "$name"
        done
    } >"$tmp/installed"
    cat "$tmp/installed" "$receipt" 2>/dev/null >"$tmp/both" || :
    mv -f "$tmp/both" "$receipt"
    [ -z "$dashboard" ] || mv -f "$tmp/fabric-dashboard" "$bin/fabric-dashboard"
    mv -f "$tmp/fabric" "$bin/fabric"
    mv -f "$tmp/installed" "$receipt"
    printf 'Installed %s/fabric\n' "$bin"
    if [ -z "$dashboard" ]; then
        printf 'This release does not include the dashboard. A later release will.\n'
    elif [ -n "$(find "$bin" -prune \( -perm -020 -o -perm -002 \))" ]; then
        printf 'Other users can write to %s, so fabric dashboard will not start. To fix it: chmod go-w "%s"\n' "$bin" "$bin"
    fi
    add_to_path "$modify_path"
    next_step "$ask"
}

install_fabric "$@"
