#!/bin/sh
set -eu
src=${1:?pass a local nanocodexyz/nanocode checkout}
dir=${2:?pass a fresh build directory}
rev=3696f9d069d909a8cd77fb647b86383547f956df
here=$(CDPATH= cd "$(dirname "$0")" && pwd)
if [ ! -e "$dir" ]; then
  mkdir -m 700 "$dir"
  git -C "$src" archive "$rev" Cargo.toml Cargo.lock crates bin examples vendor/cargo assets | tar -x -C "$dir"
  # Prime Cargo before adding two dependencies that are already in the lockfile.
  (cd "$dir" && cargo fetch --locked)
  cat >> "$dir/crates/nanocode/Cargo.toml" <<'TOML'

[dev-dependencies.nanocode-hands]
workspace = true

[dev-dependencies.nanocode-tool-contracts]
workspace = true

[[example]]
name = "hand_session"
path = "examples/hand_session/main.rs"
TOML
  echo "$rev" > "$dir/.hands-build"
fi
cd "$dir"
test "$(cat .hands-build)" = "$rev"
mkdir -p crates/nanocode/examples/hand_session
cp "$here/main.rs" "$here/host.rs" crates/nanocode/examples/hand_session/

# Match the SQLite flag from upstream without installing the buildcache wrapper.
LIBSQLITE3_FLAGS=-DHAVE_FDATASYNC=1 cargo build --offline --target-dir target --no-default-features -p nanocode --example hand_session
