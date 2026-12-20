#!/bin/sh
# The call at EOF prevents a partial script download from starting an install.
set -eu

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
            digest=21f4819242fa282dba34d72e1967754dc1b1682e370e24316bf08f49b0d82daf ;;
        Darwin-x86_64)
            target=x86_64-apple-darwin
            digest=9e6b2505eec17e2b900de51f096700a7e888e20d79c803fc2454f6a6a977578c ;;
        Linux-x86_64)
            target=x86_64-unknown-linux-gnu
            digest=867f547975d025642b80f835362179fe44590a0817d326bc15169b51dcedc646 ;;
        *) fail "Supported targets: macOS arm64 or x86_64, Linux x86_64 with glibc 2.35+." ;;
    esac
    bin=${HOME:?Missing HOME}/.local/bin
    mkdir -p "$bin"
    [ ! -d "$bin/fabric" ] && [ ! -L "$bin/fabric" ] || fail "Refusing to replace a directory or symlink."
    tmp=$(mktemp -d "$bin/.fabric-install.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    file=fabric-$target.tar.gz
    case "$#:${1:-}" in
        0:)
            curl -qfsSL --proto '=https' --max-time 120 -o "$tmp/$file" \
                "https://github.com/EfeDurmaz16/fabric/releases/download/v0.4.0/$file"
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
    mv -f "$tmp/fabric" "$bin/fabric"
    printf 'Installed %s/fabric\n' "$bin"
}

install_fabric "$@"
