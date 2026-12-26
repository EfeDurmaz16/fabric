#!/bin/sh
# The call at EOF prevents a partial script download from starting an install.
set -eu
# `fabric dashboard` refuses to run from a directory others can write.
umask 022

# The release this script installs. docs/release.md says how to move it: the
# tag and every digest change together. An empty digest is a target the
# release does not have.
release=v0.5.0

fail() {
    printf 'Fabric: %s\n' "$*" >&2
    exit 1
}

verify() {
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$1")
    else
        actual=$(shasum -a 256 "$1")
    fi
    [ "${actual%% *}" = "$2" ] || fail "SHA256 mismatch. Nothing installed."
}

install_fabric() {
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64)
            target=aarch64-apple-darwin
            digest=d1ef00c54dd1cb9f978ff1dc6e34c37e2832a874fcff73bd4d6f0349e990c2d3 ;;
        Darwin-x86_64)
            target=x86_64-apple-darwin
            digest=2f76c336811eeb6fa1e3b2e3d4bbd9ecc34581309832bdbac4a8281045863153 ;;
        Linux-aarch64)
            target=aarch64-unknown-linux-gnu
            digest= ;;
        Linux-x86_64)
            target=x86_64-unknown-linux-gnu
            digest=49bfddfcbedab15f80e14dd749f5f568df1315acbdca52e6feed05ff1ebbcb86 ;;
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
        *) fail "Usage: sh install.sh [--artifact ID SHA256]" ;;
    esac
    tar -xOzf "$tmp/$file" "fabric-$target/fabric" > "$tmp/fabric"
    chmod 755 "$tmp/fabric"
    "$tmp/fabric" --version >/dev/null
    dashboard=
    if tar -tzf "$tmp/$file" | grep -x "fabric-$target/fabric-dashboard" >/dev/null; then
        dashboard=1
        tar -xOzf "$tmp/$file" "fabric-$target/fabric-dashboard" > "$tmp/fabric-dashboard"
        chmod 755 "$tmp/fabric-dashboard"
        mv -f "$tmp/fabric-dashboard" "$bin/fabric-dashboard"
    fi
    mv -f "$tmp/fabric" "$bin/fabric"
    printf 'Installed %s/fabric\n' "$bin"
    if [ -z "$dashboard" ]; then
        printf 'This release does not include the dashboard. A later release will.\n'
    elif [ -n "$(find "$bin" -prune \( -perm -020 -o -perm -002 \))" ]; then
        printf 'Other users can write to %s, so fabric dashboard will not start. To fix it: chmod go-w "%s"\n' "$bin" "$bin"
    fi
}

install_fabric "$@"
