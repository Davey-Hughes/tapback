#!/usr/bin/env bash
# The local mirror of the gui job in .forgejo/workflows/ci.yml: for the Qt app under gui/qt/,
# clang-format, qmllint, the build through the C++ bindings generated from ffi/, the tests, the
# C++ floor, and a Release build of every target. Run it, as well as scripts/check-all.sh, before
# opening a pull request or pushing a branch that changes gui/ or any of the Rust: the bindings
# build on core, and the window tests launch tapback-fake-imsg.
#
#   scripts/check-gui.sh
#
# The job's steps, in its order, with its commands; when a step changes there, change it here.
# check-all.sh stays Rust-only, so that it still works on a machine without the C++ tools.
#
# Needs cmake, ninja, clang-format, Corrosion, Qt 6.12 (Quick, Test, qmllint), gcovr with the gcov
# of the compiler CMake picks, and the bindgen at CI's tag, installed with `cargo install` (the
# error says how). The build directory is TAPBACK_GUI_BUILD, or one per checkout under the XDG
# cache: a CMake build directory belongs to one source directory, and it is large, with a build
# of the Rust inside. The Release build goes in a directory beside it, with `-release` added to
# the name.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

[ "$#" -eq 0 ] || { echo "error: check-gui.sh takes no arguments" >&2; exit 2; }

run() { echo; echo "==> $*"; "$@"; }

# The C++ line floor and the bindgen's tag, read from CI's job (which says why the floor is what
# it is), so that this gate cannot check another floor or generate with another bindgen than CI
# installs. The bindgen has no --version, so the installed one's tag comes from cargo's list of its
# install root. gui/qt/CMakeLists.txt finds the copy there, and regenerates the bindings when a
# newer copy is installed, so a reused build directory keeps none from an older copy. Each must
# come out as exactly one value, and both Forgejo CI files must agree on the tag.
ci=.forgejo/workflows/ci.yml
macos_ci=.forgejo/workflows/macos.yml
floor=$(sed -n 's/^ *cpp_floor=\([0-9][0-9]*\)$/\1/p' "$ci")
[[ $floor =~ ^[0-9]+$ ]] || {
  echo "error: no single \`cpp_floor=N\` line in $ci to read the floor from" >&2
  exit 1
}
tag=$(sed -n 's#.*cargo install uniffi-bindgen-cpp .* --tag \([^ ]*\) .*#\1#p' "$ci")
[[ $tag =~ ^v[0-9.]+\+v[0-9.]+$ ]] || {
  echo "error: no single \`cargo install uniffi-bindgen-cpp\` line in $ci to read the tag from" >&2
  exit 1
}
macos_tag=$(sed -n 's#.*cargo install uniffi-bindgen-cpp .* --tag \([^ ]*\) .*#\1#p' "$macos_ci")
[[ $macos_tag =~ ^v[0-9.]+\+v[0-9.]+$ ]] || {
  echo "error: no single \`cargo install uniffi-bindgen-cpp\` line in $macos_ci to read the tag from" >&2
  exit 1
}
if [ "$macos_tag" != "$tag" ]; then
  echo "error: uniffi-bindgen-cpp tag mismatch: $ci has $tag, $macos_ci has $macos_tag" >&2
  exit 1
fi
# Checked before the slow steps, as it is needed only after them.
command -v gcovr >/dev/null || {
  echo "error: needs gcovr, for the C++ floor: https://gcovr.com" >&2
  exit 1
}
installed=$(cargo install --list)
have=$(sed -n 's|^uniffi-bindgen-cpp .*[?&]tag=\([^#&]*\)#.*|\1|p' <<<"$installed")
if [ "$have" != "$tag" ]; then
  echo "error: needs uniffi-bindgen-cpp $tag, found: ${have:-none}" >&2
  echo "       cargo install uniffi-bindgen-cpp --git https://github.com/NordSecurity/uniffi-bindgen-cpp --tag $tag --locked" >&2
  exit 1
fi

key=$(printf '%s' "$PWD" | cksum | cut -d' ' -f1)
build=${TAPBACK_GUI_BUILD:-${XDG_CACHE_HOME:-$HOME/.cache}/tapback-check-gui/$key}
release=${build%/}-release

# As in CI: which Rust this was, in the log (rust-toolchain.toml names it).
run rustc --version
# Untracked files too, unlike the job's clean checkout, so that a new file is checked before `git
# add`; and only files that exist, as a tracked file removed with `rm` is still listed, and
# clang-format stops on a path that is not there. The list goes through a file first, so that a
# git that fails stops the run, where a partial list could pass. An empty list stops it, as
# clang-format given no file reads an empty stdin and passes.
echo; echo "==> clang-format over gui/qt/"
listed=$(mktemp)
trap 'rm -f "${listed:?}"' EXIT
git ls-files -z --cached --others --exclude-standard 'gui/qt/*.cpp' 'gui/qt/*.h' 'gui/qt/*.hpp' >"$listed"
cpp=()
while IFS= read -r -d '' f; do
  if [ -e "$f" ]; then cpp+=("$f"); fi
done <"$listed"
[ "${#cpp[@]}" -gt 0 ] || {
  echo "error: no C++ under gui/qt/ for clang-format to check" >&2
  exit 1
}
clang-format --dry-run -Werror "${cpp[@]}"
run cmake -S gui/qt -B "$build" -G Ninja -DCMAKE_BUILD_TYPE=Debug -DTAPBACK_COVERAGE=ON
run cmake --build "$build" --target all_qmllint
run cmake --build "$build"
# The counts an earlier run left in this build directory would add to this run's, and a line only
# that run reached would pass the floor here and fail it in CI's fresh build.
find "${build:?}" -name '*.gcda' -delete
# As in CI: finding no tests fails, as CTest alone passes with none run.
run ctest --test-dir "$build" --output-on-failure --no-tests=error
run gcovr --root . --filter gui/qt/src/ --exclude gui/qt/src/main.cpp --merge-lines \
  --fail-under-line "$floor" "$build"
# As in CI: a Release build of every target, the tests built but not run; optimisation brings out
# GCC warnings that the Debug build never runs.
run cmake -S gui/qt -B "$release" -G Ninja -DCMAKE_BUILD_TYPE=Release
run cmake --build "$release"

echo
echo "all green"
