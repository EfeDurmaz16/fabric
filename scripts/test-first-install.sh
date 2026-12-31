#!/bin/sh
# No network, release credentials or user files.
set -eu
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export HOME="$root"
# The caller's own could lead to real startup files.
unset ZDOTDIR XDG_CONFIG_HOME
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

# A new terminal finds fabric: one marked line in the shell's startup file,
# once, and nothing else in the file changes. HOME is a new one per case.
rm -f "$root/uname"
case "$(uname -s)" in Darwin) login=.bash_profile ;; *) login=.bashrc ;; esac
new_home() {
    HOME=$(mktemp -d "$root/home.XXXXXX")
}
again() { sh install.sh "$@" --artifact 1 "${sum%% *}" >"$root/log" 2>&1 </dev/null; }
shown() { (cd "$HOME" && ls -A | sed '/^\.local$/d' && cat dotfiles .z* 2>/dev/null) || :; }
marked() { grep -c '# Added by the Fabric installer$' "$1"; }

new_home
printf 'alias a=b' >"$HOME/.zshrc"
SHELL=/bin/zsh again
SHELL=/bin/zsh again
test "$(sed -n 1p "$HOME/.zshrc")" = 'alias a=b'
test "$(wc -l <"$HOME/.zshrc" | tr -d ' ')" = 2
test "$(marked "$HOME/.zshrc")" = 1
grep -q "$HOME/.zshrc" "$root/log"
grep -q 'fabric init' "$root/log"
test "$(HOME=$HOME PATH=/usr/bin:/bin sh -c '. "$HOME/.zshrc"; command -v fabric')" = "$HOME/.local/bin/fabric"

new_home
: >"$HOME/$login"
SHELL=/bin/bash again
test "$(marked "$HOME/$login")" = 1

new_home
SHELL=/opt/bin/fish again
test "$(marked "$HOME/.config/fish/config.fish")" = 1
grep -q '^set -gx PATH ' "$HOME/.config/fish/config.fish"

# Already on the PATH, or told not to: nothing is written.
new_home
(PATH="$HOME/.local/bin:$PATH" SHELL=/bin/zsh again)
test ! -e "$HOME/.zshrc"
SHELL=/bin/zsh again --no-modify-path
test ! -e "$HOME/.zshrc"
grep -q 'export PATH="$HOME/.local/bin:$PATH"' "$root/log"

# A link, a read-only file, a zsh directory named elsewhere and an unknown
# shell are left alone, and the line is printed.
for case in link readonly zdotdir unknown; do
    new_home
    echo keep >"$HOME/dotfiles"
    shell=/bin/zsh
    case $case in
        link) ln -s dotfiles "$HOME/.zshrc" ;;
        readonly) [ "$(id -u)" != 0 ] || continue; echo keep >"$HOME/.zshrc"; chmod 444 "$HOME/.zshrc" ;;
        zdotdir) echo 'ZDOTDIR=$HOME/.zsh' >"$HOME/.zshenv" ;;
        unknown) shell=/bin/tcsh ;;
    esac
    before=$(shown)
    SHELL=$shell again
    after=$(shown)
    test "$before" = "$after"
    grep -q 'export PATH="$HOME/.local/bin:$PATH"' "$root/log"
done

# What fabric update and fabric uninstall go by.
new_home
again --no-modify-path
(cd "$HOME/.local/bin" && grep -v '^#' "$HOME/.local/share/fabric/installed" | shasum -a 256 -c -) >/dev/null

# Piped to sh in a terminal it asks, reading the answer from the terminal
# and not from the script. In CI it does not ask.
printf '#!/bin/sh\necho "ran $*"\n' >"$build/fabric"
new_home
install_built
# $1 the answer, "" for none; $2 the value of CI
in_terminal() {
    CI=$2 SHELL=/bin/zsh python3 - "$1" "${sum%% *}" >"$root/log" <<'PY'
import os, pty, select, sys, time
answer, digest = sys.argv[1:]
pid, tty = pty.fork()
if pid == 0:
    os.execvp("sh", ["sh", "-c", "cat install.sh | sh -s -- --artifact 1 " + digest])
said, asked, end = b"", False, time.time() + 60
while time.time() < end:
    if not select.select([tty], [], [], 1)[0]:
        continue
    try:
        part = os.read(tty, 4096)
    except OSError:
        part = b""
    if not part:
        break
    said += part
    if b"[y/N]" in said and not asked:
        asked = True
        os.write(tty, answer.encode() + b"\n")
else:
    os.kill(pid, 9)
    sys.exit("timed out: " + said.decode())
print(said.decode())
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
PY
}
in_terminal y ''
grep -q 'ran init' "$root/log"
in_terminal n ''
grep -q '\[y/N\]' "$root/log"
if grep -q 'ran init' "$root/log"; then exit 1; fi
in_terminal y 1
if grep -q '\[y/N\]\|ran init' "$root/log"; then exit 1; fi
