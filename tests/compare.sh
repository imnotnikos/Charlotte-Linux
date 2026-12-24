#!/bin/sh
# Compares Charlotte on Linux with Chrome and Firefox: with an empty page, or with the four sites of docs/PLAN.md after
# "compare.sh sites". Run it more than once, because it differs per run. Build it first, with cargo build --release.
set -u
cd "$(dirname "$0")/.."
sites="https://www.youtube.com https://www.bbc.com https://github.com https://en.wikipedia.org/wiki/Spider"
measure() { dbus-run-session -- xvfb-run -a -s "-screen 0 1280x900x24" python3 tests/memory.py "$@"; }
# shellcheck disable=SC2086 # Every site is an argument of its own.
[ "${1:-}" = sites ] && pages=$sites || pages=about:blank
measure Charlotte env XDG_DATA_HOME=PROFILE target/release/charlotte $pages
measure Chrome google-chrome --no-first-run --no-default-browser-check --user-data-dir=PROFILE $pages
measure Firefox firefox --no-remote --profile PROFILE $pages
