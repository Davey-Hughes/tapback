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

# The line-coverage floor and the cargo-llvm-cov version, read from CI's rust job (which says why
# the floor is what it is), so this gate cannot check another floor or run another version than
# CI's. Each must come out as exactly one value: two matches, or none, stop the run.
ci=.forgejo/workflows/ci.yml
floor=$(sed -n 's/^ *floor=\([0-9][0-9]*\)$/\1/p' "$ci")
llvm_cov=$(sed -n 's#.*/cargo-llvm-cov/releases/download/v\([0-9.]*\)/.*#\1#p' "$ci")
[[ $floor =~ ^[0-9]+$ ]] || {
  echo "error: no single \`floor=N\` line in $ci to read the floor from" >&2
  exit 1
}
[[ $llvm_cov =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
  echo "error: no single cargo-llvm-cov release URL in $ci to read the version from" >&2
  exit 1
}

# Checked first, so a missing tool stops the run before the slow steps rather than after them. The
# version must be CI's: another could count lines differently, and pass a floor CI fails.
have=$(cargo llvm-cov --version 2>/dev/null) || have="none"
if [ "$have" != "cargo-llvm-cov $llvm_cov" ]; then
  echo "error: needs cargo-llvm-cov $llvm_cov, found: $have" >&2
  echo "       cargo install cargo-llvm-cov --locked --version $llvm_cov" >&2
  exit 1
fi
# Captured, not piped into `grep -q`: grep stops at the first match, and under pipefail a write by
# rustup after that can fail the check with the component installed.
components=$(rustup component list --installed)
grep -q '^llvm-tools' <<<"$components" || {
  echo "error: needs llvm-tools: rustup component add llvm-tools" >&2
  exit 1
}

# --- the `rust` job ---
for f in scripts/*.sh; do run bash -n "$f"; done
run cargo fmt --all --check
run cargo clippy --locked --all-targets -- -D warnings
# cargo llvm-cov fails under the floor without saying so, hence the message.
run cargo llvm-cov --locked --fail-under-lines "$floor" || {
  echo "error: cargo llvm-cov failed. If it built and every test passed, compare TOTAL's" >&2
  echo "       Lines Cover with the $floor% floor" >&2
  exit 1
}
run cargo test --locked --doc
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
