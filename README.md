# tapback

A terminal iMessage client, on the Mac or over SSH.

tapback reads and sends iMessages through [imsg](https://github.com/openclaw/imsg) on a Mac, with a
[ratatui](https://ratatui.rs) interface. It runs in one of two modes:

- **Local.** tapback and imsg both run on the Mac.
- **SSH.** tapback runs on another machine, such as a Linux desktop, and starts `imsg rpc` on the
  Mac over SSH. Only imsg runs on the Mac. Drawing, key handling, attachment viewing and files all
  stay on the machine you type on, so the interface responds at local speed.

## Install

Clone the repository and install from it. `rust-toolchain.toml` pins the Rust version, and rustup
fetches it on the first build.

```sh
cargo install --locked --path tui
```

## Set up the Mac

1. Install imsg with Homebrew (see the imsg project for the formula).
2. Grant Full Disk Access so imsg can read the Messages database:
   - In SSH mode, to the SSH service (System Settings, General, Sharing, Remote Login).
   - In local mode, to the terminal app that runs tapback.
3. Allow Automation (controlling Messages) when macOS asks. Sending needs it; reading does not.

For SSH mode, tapback runs `ssh` with `BatchMode`, so it never asks for a password. Use key or agent
authentication. Aliases from `~/.ssh/config` work as the host. Homebrew's bin directory is not on
`PATH` for commands run over ssh, so `imsg_path` defaults to the absolute `/opt/homebrew/bin/imsg`.

## Run

```sh
tapback
```

With no config file, a Mac runs imsg locally, and any other system exits with a message saying to set
`[ssh].host`. Local mode finds imsg on `PATH`, then at `/opt/homebrew/bin/imsg`.

### Config file

`$XDG_CONFIG_HOME/tapback/config.toml`, which is `~/.config/tapback/config.toml` by default, on macOS
too. A missing file is the default config. An unknown key is an error.

```toml
# Leave out [ssh] to run imsg on this machine.
[ssh]
host = "mac"                          # anything ssh accepts: an alias, user@host
imsg_path = "/opt/homebrew/bin/imsg"  # the default

[ui]
mouse = true                          # the default
open_command = "feh --scale-down"     # default: open on macOS, xdg-open elsewhere
```

| Key | Default | Meaning |
|---|---|---|
| `ssh.host` | none | The Mac to run imsg on. Required if `[ssh]` is present. |
| `ssh.imsg_path` | `/opt/homebrew/bin/imsg` | Where imsg is on that Mac. |
| `ui.mouse` | `true` | Capture the mouse. `false` leaves it to the terminal. |
| `ui.open_command` | `open` on macOS, `xdg-open` elsewhere | Program that opens an attachment. |

`ui.open_command` is split on whitespace and run without a shell, with the file's path added last,
for example `open -a Preview` or `feh --scale-down`. A viewer whose own path contains a space needs
a wrapper script.

### Flags

| Flag | Effect |
|---|---|
| `--host <host>` | Run imsg on this Mac over ssh, in place of `[ssh].host`. |
| `--local` | Run imsg on this machine and set `[ssh]` aside. Cannot be combined with `--host`. |
| `--read-only` | Turn the compose line off, so nothing can be sent. |
| `--log <file>` | Append protocol events to the file. |

The log holds method names, request ids, error codes, timings and link state. It never holds message
text, handles, names or paths. Without `--log`, nothing is logged.

## Keys and mouse

Focus moves between three panes: the chat list, the messages and the compose line.

| Key | Where | Does |
|---|---|---|
| Tab, Shift-Tab | anywhere | Move focus forward or back through list, messages, compose. |
| Up, Down, k, j | list | Move the chat selection. |
| Enter | list | Open the chat. Focus goes to compose if you can send, otherwise to the messages. |
| Up, Down, k, j | messages | Move the message selection. |
| Enter | messages | Open the selected message's first attachment. |
| 1 to 9 | messages | Open that attachment of the selected message. |
| e | messages | On a message that was not sent, copy its text into the compose line, on a new line after anything typed there. |
| Enter | compose | Send. A blank line sends nothing. Shift-Enter sends too. |
| Alt-Enter, Ctrl-J | compose | Start a new line. |
| Left, Right, Home, End, Backspace, Delete | compose | Edit the draft. |
| Esc | compose | Move focus to the messages. |
| PageUp, PageDown | anywhere | Scroll the conversation by a page, even while typing. |
| r | outside compose | Reconnect now. |
| q | outside compose | Quit. |
| Ctrl-C | anywhere | Quit. |

Each chat keeps its own draft. Pasting inserts the text into the open chat's draft and never sends.

On macOS, Option-Enter counts as Alt-Enter only when the terminal sends Option as Meta: "Use Option
as Meta key" in Terminal.app, the Option key set to Esc+ in iTerm2, `macos-option-as-alt` in
Ghostty. Without that setting Option-Enter arrives as Enter and sends. Ctrl-J starts a new line in
every terminal.

| Mouse | Does |
|---|---|
| Click a chat | Open it. |
| Click the compose box | Focus it. |
| Click a message | Select it. |
| Click an attachment placeholder | Open the attachment. |
| Wheel over the messages | Scroll the conversation. |
| Wheel over the chat list | Scroll the list and move the selection with it. |

While mouse capture is on, most terminals still select text with Shift-drag. Set `ui.mouse = false`
to turn capture off.

## Sending

A message you send appears at once, marked by its state.

| Shown | Meaning | What to do |
|---|---|---|
| `sending…` | imsg has not answered yet. | Wait. |
| `sent` | imsg sent it. The label goes when the Mac's stored copy of the message replaces the row. | Nothing. |
| (no label) | Sent, and the Mac's stored copy is shown. | Nothing. |
| `not sent` | The message did not leave. | Press `e` to copy it back into the compose line, then send it again. |
| `may not have sent — check your phone` | The link broke or imsg gave no clear answer. | Look at your phone. If it is missing, copy it back with `e` and send it again. |

tapback never resends a message on its own. While the link is down the compose line is disabled, so
nothing queues for later.

## Status line

| Shown | Meaning |
|---|---|
| `connecting…` | The first connection is starting. |
| `connected` | The link is up. |
| `reconnecting at 15:00:04, r: now` | The link dropped and retries at that time. Press `r` to retry at once. |
| `database unreadable (Full Disk Access?)` | imsg cannot read the Messages database. Grant Full Disk Access (see above). tapback keeps retrying. |
| A failure and `r to retry` | tapback stopped retrying, for example imsg is not found or ssh refused the connection. Fix the cause, then press `r`. |

## What v1 does not do

- Show photos inline. An attachment appears as a placeholder, and opening it runs your viewer.
- Send reactions, or edit or unsend messages.
- Send files or photos.
- Start a new chat.
- Search.
- Show typing indicators.
- Send read receipts or mark chats read on the Mac. A chat you read in tapback stays unread on your
  phone. tapback only remembers what you have seen, for its own unread dots.
- Send notifications.

## Where files live

| What | Where |
|---|---|
| Config | `$XDG_CONFIG_HOME/tapback/config.toml`, default `~/.config/tapback/config.toml` |
| Attachment copies (SSH mode) | `$XDG_CACHE_HOME/tapback/attachments`, default `~/.cache/tapback/attachments` |
| `seen.toml` | `$XDG_STATE_HOME/tapback/`, default `~/.local/state/tapback/` |
| Log | none, unless you pass `--log` |

In SSH mode, opening an attachment first copies it from the Mac into the cache. tapback never prunes
the cache. Delete the directory by hand to reclaim space. Quitting in the middle of a copy leaves a
`.part` file there, which is safe to delete.

## Development

`scripts/check-all.sh` runs the checks of the forge's CI job locally: the shell scripts' syntax,
formatting, clippy with warnings as errors, the tests, the docs, and the tests of the
commit-message script when node is installed. Run it before opening a pull request. The tests run
under [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov), and the check fails when they
reach too few of the lines. So the script needs llvm-tools (`rustup component add llvm-tools`) and
the cargo-llvm-cov version CI installs, and stops first, naming it, when either is missing.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
