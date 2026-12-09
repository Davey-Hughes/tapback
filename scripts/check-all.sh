#!/usr/bin/env bash
# The local mirror of CI's gating jobs in .forgejo/workflows/ci.yml: the same steps, in the same
# order, with the same flags, so the local gate and the CI gate cannot drift. Run it before opening
# a pull request. When a job changes there, change it here.
#
#   scripts/check-all.sh
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

[ "$#" -eq 0 ] || { echo "error: check-all.sh takes no arguments" >&2; exit 2; }

run() { echo; echo "==> $*"; "$@"; }

# --- the `rust` job ---
for f in scripts/*.sh; do run bash -n "$f"; done
run cargo fmt --all --check
run cargo clippy --locked --all-targets -- -D warnings
run cargo test --locked
run env RUSTDOCFLAGS=-Dwarnings cargo doc --locked --no-deps --document-private-items --workspace

# --- the `scripts` job ---
# The tests of scripts/forge-commit-message.mjs, the script the pr-title and merge-message workflows
# run. Node and git alone: the tests stand a forge up on localhost and reach no network. A machine
# without node skips them with a note rather than failing, since CI's `scripts` job runs them anyway.
if command -v node >/dev/null 2>&1; then
  run node --test scripts/forge-commit-message.test.mjs
else
  echo; echo "==> SKIPPED: node --test scripts/forge-commit-message.test.mjs (node not on PATH)"
  echo "    CI's scripts job still runs it."
fi

echo
echo "all green"
