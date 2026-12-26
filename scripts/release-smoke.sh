#!/bin/sh
# Runs a built release archive the way a user would, on a machine that did
# not build it: the checksum, the version, the CLI contract against a node
# it starts, and on macOS the quarantine behaviour README.md describes. The
# release workflow runs it on clean runners for every target before anything
# is hosted (.github/workflows/release-smoke.yml); run it locally after
# `dist build` the same way.
#
# Usage: scripts/release-smoke.sh <dir> <target> <app>
# <app> is the shipped crate and binary name (the plan's app_name). <dir>
# holds <app>-<target>.tar.gz and its .sha256 file, as dist writes them to
# target/distrib. The expected version is the one in Cargo.toml.
#
# Needs only a POSIX shell, tar, git, curl and a sha256 tool: no Rust toolchain.
set -eu

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <dir> <target> <app>" >&2
  exit 2
fi
dir=$1
target=$2
app=$3

toplevel=$(git rev-parse --show-toplevel)
# The one version, from [workspace.package] in Cargo.toml.
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$toplevel/Cargo.toml")
[ -n "$version" ] || { echo "error: no version in Cargo.toml" >&2; exit 1; }

archive=$app-$target.tar.gz
fail() {
  echo "error: $*" >&2
  exit 1
}
step() {
  echo "smoke: $*" >&2
}

work=$(mktemp -d)
node_pid=
dash_pid=
cleanup() {
  for pid in $dash_pid $node_pid; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf "$work"
}
trap cleanup EXIT INT TERM

step "checksum of $archive"
cp "$dir/$archive" "$work/"
grep -F "$archive" "$dir/$archive.sha256" >"$work/sum" || fail "$archive.sha256 names no $archive"
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$work" && sha256sum -c sum) >&2
else
  (cd "$work" && shasum -a 256 -c sum) >&2
fi

tar -xzf "$work/$archive" -C "$work"
bin=$work/$app-$target/$app
[ -x "$bin" ] || fail "the archive has no executable $app-$target/$app"
dashboard=$work/$app-$target/fabric-dashboard
set -- "$bin"
if [ "$app" = fabric ]; then
  [ -x "$dashboard" ] || fail "the archive has no executable $app-$target/fabric-dashboard"
  set -- "$bin" "$dashboard"
fi

if [ "$(uname -s)" = Darwin ]; then
  # A file fetched by curl, as Homebrew fetches a formula's archive, carries
  # no quarantine attribute, so Gatekeeper never checks it and brew install
  # needs no extra step. A browser download is quarantined; README.md says
  # to clear the attribute with the command below.
  step "macOS: no quarantine on a file fetched without a browser"
  for f in "$work/$archive" "$@"; do
    if xattr -p com.apple.quarantine "$f" >/dev/null 2>&1; then
      fail "$f is quarantined"
    fi
  done
  # Apple silicon runs only signed code, so the linker signs arm64 output ad
  # hoc, which is all an unsigned release has. It does not sign x86_64
  # output, and an Intel Mac runs it unsigned.
  case $target in
  aarch64-apple-darwin)
    step "macOS: ad hoc signature verifies"
    for f in "$@"; do
      codesign --verify "$f" || fail "the ad hoc signature of $f does not verify"
    done
    ;;
  esac
  # Only the attribute is checked: launching a quarantined copy would put
  # up a Gatekeeper dialog on a headless runner. The CLI checks below run
  # this same binary after the attribute is gone.
  step "macOS: the documented command clears a browser's quarantine"
  for f in "$@"; do
    xattr -w com.apple.quarantine "0083;$(printf '%x' "$(date +%s)");Safari;" "$f"
    xattr -p com.apple.quarantine "$f" >/dev/null || fail "quarantine was not set"
  done
  xattr -dr com.apple.quarantine "$work/$app-$target"
  for f in "$@"; do
    if xattr -p com.apple.quarantine "$f" >/dev/null 2>&1; then
      fail "xattr -dr left the quarantine attribute on $f"
    fi
  done
fi

# Runs the binary, keeping stdout, stderr and the exit code apart.
run() {
  set +e
  "$bin" "$@" >"$work/out" 2>"$work/err"
  code=$?
  set -e
}
expect_exit() {
  [ "$code" -eq "$1" ] || { cat "$work/err" >&2; fail "$2: exit $code, want $1"; }
}

# Each binary keeps its state under <APP>_HOME, such as FABRIC_HOME.
home_var=$(printf '%s' "$app" | tr 'a-z-' 'A-Z_')_HOME
export "$home_var=$work/home"
export CI=1

step "--version is $version"
run --version
expect_exit 0 "--version"
[ "$(cat "$work/out")" = "$version" ] || fail "--version printed $(cat "$work/out"), want $version"
run --version --json
expect_exit 0 "--version --json"
[ "$(cat "$work/out")" = "{\"version\":\"$version\"}" ] || fail "--version --json printed $(cat "$work/out")"

step "help on stdout, exit 0"
run --help
expect_exit 0 "--help"
[ -s "$work/out" ] || fail "--help printed nothing on stdout"

step "a usage error exits 2 with one JSON error on stderr"
run --no-such-option --json
expect_exit 2 "an unknown option"
[ ! -s "$work/out" ] || fail "a failure under --json wrote to stdout"
tail -n 1 "$work/err" | grep -q '"reason":"unknown_option"' || fail "no unknown_option reason on stderr"

# What the binary is for. The archive's app name says which binary it is.
case $app in
fabric-sync)
  # A tree with a commit, a change, an untracked file and a secret, pushed
  # to a directory and pulled into a new one: the work travels, the secret
  # stays behind.
  step "push a tree to a directory, then pull it into a new one"
  tree=$work/tree
  mkdir -p "$tree"
  git -C "$tree" init -q
  printf 'one\n' >"$tree/tracked.txt"
  git -C "$tree" add tracked.txt
  git -C "$tree" -c user.name=smoke -c user.email=smoke@example.invalid commit -q -m one
  printf 'two\n' >"$tree/tracked.txt"
  printf 'new\n' >"$tree/untracked.txt"
  printf 'TOKEN=secret\n' >"$tree/.env"

  run push "$work/target" --tree "$tree" --name app --json
  expect_exit 0 "push"
  grep -q '"outcome":"pushed"' "$work/out" || fail "push printed $(cat "$work/out")"
  grep -q '"left_behind":\[".env"\]' "$work/out" || fail "push did not leave .env behind"

  run pull "$work/target" --name app --tree "$work/copy" --json
  expect_exit 0 "pull"
  [ "$(cat "$work/copy/tracked.txt")" = two ] || fail "the pull lost the unstaged change"
  [ "$(cat "$work/copy/untracked.txt")" = new ] || fail "the pull lost the untracked file"
  [ ! -e "$work/copy/.env" ] || fail "the secret travelled"
  [ "$(git -C "$work/copy" log -1 --format=%s)" = one ] || fail "the pull lost the commit"

  step "a pull onto another tree with content is refused, exit 84"
  mkdir "$work/other"
  printf 'mine\n' >"$work/other/file.txt"
  run pull "$work/target" --name app --tree "$work/other" --json
  expect_exit 84 "a pull over a tree with content"
  tail -n 1 "$work/err" | grep -q '"reason":"target_not_empty"' || fail "no target_not_empty reason on stderr"
  [ "$(cat "$work/other/file.txt")" = mine ] || fail "the refused pull changed the tree"
  ;;
*)
  step "no node: exit 80, reason no_daemon"
  run node id --json
  expect_exit 80 "node id without a node"
  tail -n 1 "$work/err" | grep -q '"reason":"no_daemon"' || fail "no no_daemon reason on stderr"

  step "serve, then the commands that talk to it"
  mkdir -p "$work/home"
  "$bin" serve --listen 127.0.0.1:0 >"$work/serve.out" 2>"$work/serve.err" &
  node_pid=$!
  tries=0
  # The control socket is the one socket the node makes in its home.
  until [ -n "$(find "$work/home" -maxdepth 1 -type s)" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 300 ] || ! kill -0 "$node_pid" 2>/dev/null; then
      cat "$work/serve.err" >&2
      fail "serve did not open its control socket"
    fi
    sleep 0.1
  done

  run node id
  expect_exit 0 "node id"
  [ "$(wc -l <"$work/out" | tr -d ' ')" = 1 ] || fail "node id printed more than one line"

  run job ls
  expect_exit 0 "job ls on a new node"
  [ ! -s "$work/out" ] || fail "an empty job list wrote to stdout"

  run doctor --json
  expect_exit 0 "doctor --json"
  [ ! -s "$work/err" ] || fail "doctor --json wrote to stderr on success"
  grep -q '^{' "$work/out" || fail "doctor --json did not print a JSON document"

  step "dashboard: starts from the archive and serves its page"
  (cd "$work" && exec "$bin" dashboard) >"$work/dash.out" 2>"$work/dash.err" &
  dash_pid=$!
  tries=0
  # It prints its private link once it listens.
  until [ -s "$work/dash.out" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 300 ] || ! kill -0 "$dash_pid" 2>/dev/null; then
      cat "$work/dash.err" >&2
      fail "the dashboard did not start"
    fi
    sleep 0.1
  done
  url=$(head -n 1 "$work/dash.out")
  curl -qfsS --noproxy '*' --max-time 10 "${url%%#*}" >"$work/page" || fail "the dashboard did not answer"
  grep -q '<title>Fabric</title>' "$work/page" || fail "the dashboard served $(cat "$work/page")"
  ;;
esac

echo "smoke: $app $version for $target passed" >&2
