# tapback

A terminal (`tapback`) and Qt 6 desktop (`tapback-qt`) iMessage client that drives imsg on a
Mac, locally or over SSH. This file is for working on the code.

## Layout

- The root `Cargo.toml` is a virtual workspace, so a cargo command run at the root covers every
  member: `core/` is `tapback-core`, everything except drawing; `tui/` is `tapback`, the
  ratatui client; `ffi/` is `tapback-ffi`, the UniFFI bridge, with the `tapback-fake-imsg`
  binary the GUI tests launch. A release publishes only `tapback-core` and `tapback`.
- `gui/qt/` is the CMake project for `tapback-qt`, built on generated C++ bindings to `ffi/`.
- `core`'s `test-support` feature (`core/src/test_support/`) is for tests only:
  dev-dependencies turn it on and no normal dependency may.

## Gate and CI

- `scripts/check-all.sh` runs the forge CI's `rust` and `scripts` jobs locally and ends with
  "all green"; run it before opening a PR. `scripts/check-gui.sh` runs the `gui` job; run it as
  well when a change touches `gui/` or any Rust, since the bindings build on `core`. The
  README's Development section lists what each script needs installed.
- In `.forgejo/workflows/`, `ci.yml` (`rust`, `gui`, `scripts`) and `pr-title.yml` (the squash
  subject's width) run on every PR. `macos.yml` (`rust`, `gui`) runs on the Forgejo macOS runner
  and is not required, so it does not block merges. `merge-message.yml` checks after a merge that
  each commit on main is its PR's title and description as the forge wraps them. `advisories.yml`
  runs `cargo deny` and is not required; run it locally with `cargo deny --locked check advisories`.
- Branch protection requires `rust`, `gui`, `scripts` and the pr-title check by name, so
  renaming one of those jobs holds up every PR.
- The Windows leg (`windows` in `.github/workflows/ci.yml`) runs on the GitHub push mirror and
  never reports to the forge's PR, so it cannot block a merge. Before merging, check the branch's
  runs at https://github.com/Davey-Hughes/tapback/actions.
- These move together: a `ci.yml` job and the script that mirrors it; `rust-toolchain.toml`'s
  channel and the `rust:` image tag in `ci.yml`; the `uniffi` pin in the root `Cargo.toml` and
  the `uniffi-bindgen-cpp` tag in `.forgejo/workflows/ci.yml`, `.forgejo/workflows/macos.yml`,
  the README and `gui/qt/CMakeLists.txt`; the node image tag in the three Forgejo workflows that
  use it. The scripts read the coverage floors (`floor=`, `cpp_floor=`) and tool versions out of
  `ci.yml` (and the bindgen tag out of `macos.yml`), so each stays one line of its kind.

## Code

- Clippy's `pedantic` group is on workspace-wide and CI denies warnings; `Cargo.toml` and
  `clippy.toml` say how to add an exception.
- C++ under `gui/qt/` follows `gui/qt/.clang-format`; a qmllint warning fails `all_qmllint`.
- A code comment may point at a README section, a file's header comment or an issue number,
  never at a git-ignored path.

## Privacy

- No real message text, phone numbers, email handles, contact names, host addresses or account
  names in code, tests, fixtures, docs, commit messages or logs. Fixtures are synthetic.
- Automated tests, fixtures and CI never send a real message. A deliberate manual check of the
  send path against a real Mac sends only to the tester's own number.
- The `--log` file holds only what the README's Flags section says it holds.

## README and docs

- `README.md` is the user guide, with a short Development section for contributors. It is also
  the crates.io readme and ships in every release archive.
- How CI and the tooling work is written in the header comments of the file that does the work:
  the workflows, `scripts/*.sh`, `deny.toml`, `rust-toolchain.toml`, `Cargo.toml`. Read the
  header before changing the file.
- A user-visible change updates its README section, and a tooling change the header of the file
  that does the work, in the same PR; neither starts a new top-level file.

## Pull requests

- Open PRs on the Forgejo forge; GitHub is a push mirror and takes none.
- Titles take a conventional prefix: `feat:`, `fix:`, `docs:`, `ci:`, `chore:`. The
  description becomes the squash commit's body.
- A release is a `vX.Y.Z` tag pushed to the forge; `.github/workflows/release.yml` checks it
  against the `tapback-core` and `tapback` versions before publishing.
