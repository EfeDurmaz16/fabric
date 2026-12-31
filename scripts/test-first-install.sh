#!/bin/sh
# No network, release credentials or user files.
set -eu
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export HOME="$root"
mkdir -p "$root/.local/bin"
dest=$root/.local/bin/fabric
echo previous >"$dest"
cat >"$root/curl" <<'STUB'
#!/bin/sh
while [ "$1" != -o ]; do shift; done
printf 'corrupt' > "$2"
STUB
chmod +x "$root/curl"
export PATH="$root:$PATH"
if sh install.sh 2>"$root/log"; then exit 1; fi
grep -q 'SHA256 mismatch' "$root/log"
test "$(cat "$dest")" = previous
test "$(ls -A "$root/.local/bin")" = fabric
mv "$dest" "$root/original"
ln -s "$root/original" "$dest"
if sh install.sh 2>"$root/log"; then exit 1; fi
grep -q 'symlink' "$root/log"
test -L "$dest"
test "$(cat "$dest")" = previous

# From here an archive made here stands in for a release, through the
# pre-release path, whose gh is a stub that hands over a zip of it.
rm "$dest" "$root/original"
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Linux-aarch64) target=aarch64-unknown-linux-gnu ;;
    Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
esac
printf '#!/bin/sh\ncat "%s/build.zip"\n' "$root" >"$root/gh"
chmod +x "$root/gh"
build=$root/fabric-$target
mkdir "$build"
printf '#!/bin/sh\necho test\n' >"$build/fabric"
install_built() {
    (cd "$root" && rm -f build.zip && tar -czf "fabric-$target.tar.gz" "fabric-$target" &&
        zip -q build.zip "fabric-$target.tar.gz")
    sum=$(shasum -a 256 "$root/build.zip")
    sh install.sh --artifact 1 "${sum%% *}" >"$root/log"
}

# A release without the dashboard installs, and says so.
install_built
grep -q 'does not include the dashboard' "$root/log"
test "$(ls -A "$root/.local/bin")" = fabric

# One with it installs both, neither writable by others.
printf '#!/bin/sh\necho dashboard\n' >"$build/fabric-dashboard"
rm -r "$root/.local"
(umask 002 && install_built)
test "$("$root/.local/bin/fabric-dashboard")" = dashboard
test -x "$dest"
test -z "$(find "$root/.local" -perm -020)"
if grep -q 'does not include' "$root/log"; then exit 1; fi

# Into a directory others can write, where the dashboard will not start.
chmod g+w "$root/.local/bin"
install_built
grep -q 'chmod go-w' "$root/log"

# A machine the pinned release has no build for, while it has none.
if grep -q '^ *digest= ;;' install.sh; then
    printf '#!/bin/sh\n[ "$1" = -s ] && echo Linux || echo aarch64\n' >"$root/uname"
    chmod +x "$root/uname"
    if sh install.sh 2>"$root/log"; then exit 1; fi
    grep -q 'no build for Linux on arm64' "$root/log"
fi
