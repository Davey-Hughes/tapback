# tapback

A terminal iMessage client, on the Mac or over SSH.

tapback will read and send iMessages through [imsg](https://github.com/openclaw/imsg) on a Mac,
with a [ratatui](https://ratatui.rs) interface. It runs in one of two ways:

- On the Mac itself, talking to a local `imsg rpc`.
- On another machine, such as a Linux desktop, talking to `imsg rpc` on the Mac over SSH. Only imsg
  runs on the Mac; drawing and key handling stay on the machine you type on, so the interface
  responds at local speed.

## Status

Early. The program draws a placeholder screen and quits on `q` or Ctrl-C. Nothing above works yet.

## Building

`rust-toolchain.toml` pins the Rust version, and rustup installs it on the first `cargo` run.

```sh
cargo run
```

## Development

`scripts/check-all.sh` runs the checks of the forge's CI job locally: the shell scripts' syntax,
formatting, clippy with warnings as errors, the tests, the docs, and the tests of the
commit-message script when node is installed. Run it before opening a pull request. The tests run
under [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov), and the check fails when they
reach too few of the lines. So the script needs llvm-tools (`rustup component add llvm-tools`) and
the cargo-llvm-cov version CI installs, and stops first, naming it, when either is missing.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
