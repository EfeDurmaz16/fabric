#!/usr/bin/env bash
# Build a disposable offline x86_64 GNU/Linux runtime for the tool-free pilot.
# Usage: bash build-linux.sh /path/to/hermes-stock
set -euo pipefail
cd "${1:?Pass the pinned Hermes checkout}"
rev=db230aed6d41b1bd3e48133980a7b491474c0bee
test "$(git rev-parse HEAD)" = "$rev"
git diff --quiet "$rev" -- pyproject.toml uv.lock
umask 077
d=$(mktemp -d /tmp/fab-hermes-linux.XXXXXX)
printf 'Build directory: %s\n' "$d"
uv python install --no-bin -i "$d/uv" cpython-3.14.6-linux-x86_64-gnu
uv export --frozen --no-dev --no-emit-project > "$d/req"
uv pip install --require-hashes --only-binary=:all: --python-version 3.14 \
    --python-platform x86_64-manylinux_2_28 --target "$d/root/deps" -r "$d/req"
mkdir -p "$d/root/stock" "$d/root/python/bin"
p="$d/uv/cpython-3.14.6-linux-x86_64-gnu"
cp "$p/bin/python3.14" "$d/root/python/bin"
cp -R "$p/lib" "$d/root/python"
git archive "$rev" -- ':(top,glob)*.py' pyproject.toml agent tools hermes_cli \
    gateway tui_gateway cron acp_adapter plugins providers hermes_platform \
    hermes_agent hermes_secret_port pm persistence session_rules utils browser \
    speech approval bots terminal_backends | tar -xf - -C "$d/root/stock"

# Omit unused native helpers, image formats, package installers and tests.
cat > "$d/filter" <<'EXCLUDES'
deps/nemo_relay*
deps/pillow_heif*
deps/anydoc
deps/firecrawl_anydoc*
deps/_quickjs*
deps/quickjs*
deps/bin
python/lib/python3.14/site-packages
python/lib/python3.14/ensurepip
python/lib/python3.14/test
python/lib/python3.14/idlelib
python/lib/tcl*
python/lib/tk*
python/lib/libtcl*
python/lib/itcl*
*.pyc
__pycache__
EXCLUDES
export COPYFILE_DISABLE=1
tar --no-xattrs -C "$d/root" -X "$d/filter" -czf "$d/hermes.tar.gz" python stock deps
shasum -a 256 "$d/hermes.tar.gz"
