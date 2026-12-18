# tapback

A terminal and desktop iMessage client, on the Mac or over SSH.

tapback reads and sends iMessages through [imsg](https://github.com/openclaw/imsg) on a Mac, with a
[ratatui](https://ratatui.rs) terminal client (`tapback`) and a Qt 6 desktop GUI (`tapback-qt`).
Both share `config.toml`, `seen.toml`, and the cache directories, and run in one of two modes:

- **Local.** tapback and imsg both run on the Mac.
- **SSH.** tapback runs on another machine, such as a Linux or Windows desktop, and starts `imsg rpc`
  on the Mac over SSH. Only imsg runs on the Mac. Drawing, key handling, attachment viewing and files
  all stay on the machine you type on, so the interface responds at local speed.

## Install

1. **Homebrew (macOS and Linux):**

   ```sh
   brew install davey-hughes/tap/tapback
   ```

2. **crates.io (macOS, Linux, and Windows):**

   ```sh
   cargo install tapback
   ```

3. **Prebuilt binaries:** Download the `.tar.gz` archive for Linux (`x86_64`, `aarch64`) or macOS (`aarch64`, `x86_64`), or the `.zip` archive for Windows (`x86_64`), from [GitHub Releases](https://github.com/Davey-Hughes/tapback/releases), verify it against `SHA256SUMS`, and place `tapback` (`tapback.exe` on Windows) on your `PATH`.

4. **From source:** Clone the repository and run:

   ```sh
   cargo install --locked --path tui
   ```

   (`rust-toolchain.toml` pins the Rust version, and rustup fetches it on the first build.)

## Set up the Mac

1. Install imsg with Homebrew (see the imsg project for the formula).
2. Grant Full Disk Access so imsg can read the Messages database:
   - In SSH mode, to the SSH service (System Settings, General, Sharing, Remote Login).
   - In local mode, to the terminal app that runs tapback.
3. Allow Automation (controlling Messages) when macOS asks. Sending needs it; reading does not.

For SSH mode, tapback runs `ssh` with `BatchMode`, so it never asks for a password. Use key or agent
authentication. Aliases from `~/.ssh/config` (`%USERPROFILE%\.ssh\config` on Windows), `user@host`,
and `ssh://[user@]host[:port]` (for custom ports) all work as the host. On Windows, tapback uses
built-in OpenSSH with `%USERPROFILE%\.ssh\config` and **OpenSSH Authentication Agent** or key
authentication. Homebrew's bin directory is not on `PATH` for commands run over ssh, so `imsg_path`
defaults to the absolute `/opt/homebrew/bin/imsg`.

## Run

```sh
tapback
```

With no config file, a Mac runs imsg locally, and any other system exits with a message saying to set
`[ssh].host`. Local mode finds imsg on `PATH`, then at `/opt/homebrew/bin/imsg`.

### Config file

`~/.config/tapback/config.toml` on Unix (`$XDG_CONFIG_HOME/tapback/config.toml` when set, on macOS
too), or `%APPDATA%\tapback\config.toml` on Windows (overridden by `XDG_CONFIG_HOME` when set to an
absolute path). A missing file is the default config. An unknown key is an error.

```toml
# Leave out [ssh] to run imsg on this machine.
[ssh]
host = "mac"                          # alias, user@host, or ssh://[user@]host[:port]
imsg_path = "/opt/homebrew/bin/imsg"  # the default

[ui]
mouse = true                          # the default
vim = false                           # the default; opt in to modal Vim motions and compose editing
open_command = "feh --scale-down"     # default: open on macOS, system default app on Windows, xdg-open on Linux
message_style = "box"                 # "box" (default) or "rail"

[photos]
inline = true                         # the default
prefetch_max_mb = 10                  # the default

[cache]
max_age_days = 30                     # the default
max_mb = 1024                         # the default
```

| Key | Default | Meaning |
|---|---|---|
| `ssh.host` | none | The Mac to run imsg on (alias, `user@host`, or `ssh://[user@]host[:port]`). Required if `[ssh]` is present. |
| `ssh.imsg_path` | `/opt/homebrew/bin/imsg` | Where imsg is on that Mac. |
| `ui.mouse` | `true` | Capture the mouse. `false` leaves it to the terminal. |
| `ui.vim` | `false` | Enable opt-in modal Vim editing in compose and Vim pane motions. |
| `ui.open_command` | `open` on macOS, system default app on Windows, `xdg-open` elsewhere | Program that opens an attachment (on Windows when unset, opens in the system default app). |
| `ui.message_style` | `"box"` | How consecutive-sender message groups are framed: `"box"` for a rounded box or `"rail"` for a vertical accent rail. |
| `photos.inline` | `true` | Probe the terminal and show photos inline when supported. `false` skips probing and leaves placeholders only. |
| `photos.prefetch_max_mb` | `10` | Largest photo (in MB) that auto-loads in new or opened chats. |
| `cache.max_age_days` | `30` | Remove cached attachments and previews unused for longer than this many days. |
| `cache.max_mb` | `1024` | Maximum total size (in MB) across cached attachments and previews before oldest files are evicted. |

`ui.open_command` is split on whitespace and run without a shell, with the file's path added last,
for example `open -a Preview` or `feh --scale-down`. A viewer whose own path contains a space needs
a wrapper script.

### Flags

| Flag | Effect |
|---|---|
| `--host <host>` | Run imsg on this Mac over ssh (accepts an SSH alias, `user@host`, or `ssh://[user@]host[:port]`), in place of `[ssh].host`. |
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
| Ctrl-N, Ctrl-P | anywhere | Switch directly to the next or previous chat. |
| Ctrl-F, Ctrl-K | anywhere | Open unified Search to filter chats live by name, phone, or email and search full message history (`Up`/`Down`/`Ctrl-N`/`Ctrl-P` select, `Enter` opens, `Esc` or `Ctrl-K` closes). |
| / | outside compose | Open unified Search. |
| Ctrl-T | anywhere | Open New Chat to jump to an existing 1:1 chat or start a new 1:1 conversation by phone number or email (`Up`/`Down`/`Ctrl-N`/`Ctrl-P` select, `Enter` opens, `Esc` or `Ctrl-T` closes). |
| c | outside compose | Open New Chat. |
| Ctrl-A | anywhere | Open the Attach file prompt (`~` expansion, `Tab` completion, drag-and-drop path cleanup, `Ctrl-V`/`Alt-V` clipboard image) when the open chat can send. |
| A | outside compose | Open the Attach file prompt when the open chat can send. |
| Up, Down, k, j | list | Move the chat selection and show that chat on the right. |
| Right, l | list | Move focus to messages. |
| Enter | list | Open the selected chat and move focus to compose if you can send, otherwise to the messages. |
| Up, Down, k, j | messages | Move the message selection. |
| Left, h | messages | Move focus to the chat list. |
| End | messages | Jump to the newest message, or return to live messages when viewing older history. |
| n, N | messages | Step forward or backward through highlighted matches after jumping from Search (`Esc` clears highlights). |
| Enter | messages | Load the selected message's first photo preview if unloaded, or open its first attachment in your viewer. |
| 1 to 9 | messages | Load that photo preview if unloaded, or open that attachment of the selected message in your viewer. |
| e | messages | On a message that was not sent, copy its text into the compose line (on a new line after anything typed there) and re-stage its local file if it was an attachment. |
| t | messages | Open the read-only Thread overlay for the selected message's thread (Esc or t closes; Up/Down/j/k scroll; Enter and 1–9 open attachments). |
| Enter | compose | Send the draft and any staged attachment. A blank draft without a staged attachment sends nothing. |
| Ctrl-V, Alt-V | compose, attach prompt | Paste an image from the system clipboard (`wl-paste` on Wayland, `xclip` on X11, `pngpaste` or `osascript` on macOS, Windows PowerShell on Windows) and stage it in compose. Use `Alt-V` in Windows Terminal, which intercepts `Ctrl+V` by default. |
| Ctrl-X | compose | Remove the staged attachment without clearing draft text. |
| Shift-Enter, Alt-Enter, Ctrl-J | compose | Start a new line (Shift-Enter requires a terminal that distinguishes it from Enter). |
| Left, Right, Home, End, Backspace, Delete | compose | Edit the draft. |
| Esc | compose | Move focus to the messages. |
| PageUp, PageDown | anywhere | Scroll the conversation by a page, even while typing. |
| Ctrl-L | anywhere | Clear and redraw the screen, reloading inline photos. |
| f | outside compose | Toggle the known-contacts filter on the chat list (`Chats · known`). |
| r | outside compose | Reconnect now. |
| q | outside compose | Quit. |
| Ctrl-C | anywhere | Quit. |

Each chat keeps its own draft. Pasting inserts text into the Search or New Chat overlay when open,
or otherwise into the open chat's draft, and never sends.

### Vim mode (`[ui].vim = true`)

When `ui.vim = true` is set in `config.toml`, tapback adds Vim pane navigation and modal editing in
the compose box (displaying `INSERT` or `NORMAL` in the compose border when focused):

| Key | Where | Does |
|---|---|---|
| `gg`, `G` | list, messages | Jump to the first/last chat or oldest/newest loaded message (`G` in messages also returns to live messages when viewing older history). |
| `Ctrl-D`, `Ctrl-U` | list, messages | Scroll half a page down or up. |
| `i`, `a` | list, messages | Focus the compose box in Insert mode when the chat can send. |
| `Esc` | compose (Insert) | Switch from Insert to Normal mode without leaving compose. |
| `Esc` | compose (Normal) | Cancel a pending operator, or leave compose for messages. |
| `Enter` | compose (Normal) | Send the draft. |
| `h`, `j`, `k`, `l`, `w`, `b`, `e`, `0`, `^`, `$`, `gg`, `G` | compose (Normal) | Move within the draft across characters, words, and lines. |
| `i`, `a`, `I`, `A`, `o`, `O` | compose (Normal) | Enter Insert mode before/after cursor, at line start/end, or on a new line below/above. |
| `x`, `dd`, `D`, `C`, `dw`, `cw`, `cc`, `r<char>`, `u` | compose (Normal) | Delete, change, replace, and undo edits per draft. |

Existing non-conflicting bindings (`1`–`9`, `c`, `e`, `f`, `/`, `n`, `N`, `t`, `r`, `q`, `Tab`, `Ctrl-F`,
`Ctrl-J`, `Ctrl-K`, `Ctrl-L`, `Ctrl-N`, `Ctrl-P`, `Ctrl-T`, `Ctrl-C`) stay active in Vim mode, and `gg`,
`G`, `Ctrl-D`, and `Ctrl-U` also work inside the Thread overlay.

On macOS, Option-Enter counts as Alt-Enter only when the terminal sends Option as Meta: "Use Option
as Meta key" in Terminal.app, the Option key set to Esc+ in iTerm2, `macos-option-as-alt` in
Ghostty. Without that setting Option-Enter arrives as Enter and sends. Ctrl-J starts a new line in
every terminal.

| Mouse | Does |
|---|---|
| Click a chat | Open it. |
| Click the compose box | Focus it. |
| Click a message | Select it. |
| Click a reply quote or `↳ N replies` link | Open that message's Thread overlay. |
| Click a `click to load` photo caption | Load and display its inline photo preview. |
| Click an inline photo, loaded/failed caption, or file placeholder | Open the original attachment in your viewer. |
| Wheel over the messages | Scroll the conversation. |
| Wheel over the chat list | Scroll the list and move the selection with it. |

While mouse capture is on, most terminals still select text with Shift-drag. Set `ui.mouse = false`
to turn capture off.

## Desktop GUI (`tapback-qt`)

`tapback-qt` is a native desktop client built with Qt 6 Quick and UniFFI C++ bindings over the same
core session engine as `tapback`.

### Dependencies

- **Qt 6.12** (`qt6-base` and `qt6-declarative` on Linux; `qtbase` and `qtdeclarative` via Homebrew on macOS)
- **CMake** >= 3.22, **Ninja**, and **Corrosion**
- **Rust toolchain** matching `rust-toolchain.toml` (via `rustup`)
- **`uniffi-bindgen-cpp`** at `v0.10.0+v0.31.0`:

  ```sh
  cargo install uniffi-bindgen-cpp --git https://github.com/NordSecurity/uniffi-bindgen-cpp --tag v0.10.0+v0.31.0 --locked
  ```

### Build and install from source

On Linux:

```sh
cmake -S gui/qt -B build -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build
cmake --install build
```

On macOS with Homebrew, pass `-DCMAKE_PREFIX_PATH="$(brew --prefix)"` when configuring:

```sh
cmake -S gui/qt -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_PREFIX_PATH="$(brew --prefix)"
cmake --build build
cmake --install build
```

### Run

```sh
tapback-qt
```

`tapback-qt` accepts the same `--host`, `--local`, `--read-only`, and `--log` flags as `tapback`
(plus `--help` and `--version`), and reads the same `config.toml`. Inline photo previews are always
enabled regardless of `[photos].inline` (which only gates terminal protocol probing in `tapback`),
while still honoring `[photos].prefetch_max_mb`.

Window size, placement, maximized state, sidebar width, font size, the known-contacts filter, and
the **Use iMessage Blue** accent option (toggled from the sidebar `☰` overflow menu; uses the
system highlight color by default, or Apple iMessage blue for outgoing bubbles and highlights) are
saved in `tapback-qt.conf` (`$XDG_CONFIG_HOME/tapback/tapback-qt.conf`, or native macOS `QSettings`
defaults when `XDG_CONFIG_HOME` is unset).

### Shortcuts and features

| Shortcut / action | Does |
|---|---|
| `Ctrl+F`, `Ctrl+K` | Focus the inline sidebar search field to filter chats and search message history (`Up`/`Down` or `Ctrl+P`/`Ctrl+N` navigate results; `Enter` opens a chat hit and clears search, or jumps to a message hit while keeping results visible). |
| `F3`, `Shift+F3` | Jump to next or previous search match. |
| `Esc` | Clear inline sidebar search when focused, clear active search highlights in the conversation, or close an open dialog or Thread overlay. |
| Click a reply quote or `↳ N replies` link | Open the read-only Thread overlay for that thread; consecutive replies to the same thread group their reply quote on the first message and show a `↳ N replies` footer (`Esc` or clicking outside closes the overlay). |
| `Ctrl+T`, `Ctrl+N` | Open New Chat to jump to or start a 1:1 conversation (`Ctrl+N` opens New Chat outside search, or steps down when sidebar search is focused; `Up`/`Down`, `Ctrl+P`/`Ctrl+N` navigate dialog results). |
| `☰` menu | Open the sidebar overflow menu for **New Chat**, **Attach File**, **Known Contacts Only**, **Use iMessage Blue**, zoom controls, **Jump to Latest**, **Close Direct Chat**, **Reconnect**, **Keyboard Shortcuts**, and **Quit**. |
| `Ctrl+O` | Open the Attach File dialog when the open chat can send. |
| Drag and drop | Drop a file onto the conversation pane to stage it as an attachment. |
| `Ctrl+V` | Paste an image from the system clipboard and stage it in compose (or paste text normally). |
| `Enter`, `Shift+Enter` | Send the draft and any staged attachment (`Enter`), or insert a newline (`Shift+Enter`). |
| `Ctrl+R` | Reconnect now when disconnected. |
| `Ctrl+=` (`Ctrl++`), `Ctrl+-`, `Ctrl+0` | Zoom text in, zoom out, or reset to the default font size. |
| `F1` | Open the Keyboard Shortcuts dialog. |
| `Ctrl+Q` | Quit. |

## Inline photos

Supported terminals draw photo attachments inline under their caption line (`[photo name · 2.1 MB]`),
keeping scrolled-up views anchored while photos above or below load.

- **Auto-loading and on-demand loading.** Opening a chat automatically loads photos in its newest
  20 messages up to `photos.prefetch_max_mb` (10 MB by default), newest first; live incoming photos
  within that limit also auto-load. Older pages, larger photos, and photos without a reported size
  stay as `click to load` placeholders (showing `loading…` while converting). Click the caption, or
  select the message and press `Enter` or `1`–`9`, to load an inline preview. Clicking a drawn
  photo, clicking a loaded or failed (`couldn't load`) caption, or pressing `Enter` or `1`–`9` once
  loaded or failed opens the original attachment in `ui.open_command`.
- **Mac preview conversion.** tapback uses macOS's built-in `sips` tool on the Mac (nothing extra
  to install) to convert photos such as HEIC into resized JPEG previews (up to 1024 px on the
  longest side) before transferring or displaying them.
- **Terminals and fallbacks.** Terminals that support the Kitty graphics protocol (directly or
  through tmux), or Sixel or iTerm2 graphics outside tmux, draw photos inline. Terminals without
  graphics support — such as `mosh`, `screen`, or plain text terminals — as well as Sixel and
  iTerm2 terminals inside tmux fall back to placeholder lines and open attachments in your external
  viewer.
- **tmux.** At startup inside tmux, tapback temporarily sets `allow-passthrough` on its own pane
  only, probes the outer terminal, and restores that pane's previous setting on exit (including on
  panic). Set `photos.inline = false` in `config.toml` to avoid touching tmux at all. Add
  `set -s focus-events on` to `~/.tmux.conf` so tapback can detect photos that arrived while its
  pane was unfocused and retransmit only those on return without re-decoding already-shown photos;
  press `Ctrl-L` anywhere to clear the screen and reload all inline photos (for example, after
  reattaching tmux in a new terminal window).

## Sending

A message you send appears at once, marked by its state.

| Shown | Meaning | What to do |
|---|---|---|
| `uploading…` | The attached file is being staged or uploaded to the Mac over SSH. | Wait. |
| `sending…` | imsg has not answered yet. | Wait. |
| `sent` | imsg sent it. The label goes when the Mac's stored copy of the message replaces the row. | Nothing. |
| (no label) | Sent, and the Mac's stored copy is shown (or delivery status is not yet available). | Nothing. |
| `Delivered` | The recipient's device received the latest outgoing message. | Nothing. |
| `Read HH:MM` / `Read Yesterday` / `Read Mon D` | The recipient read the latest outgoing message (when read receipts are enabled on their side). | Nothing. |
| `Sent as SMS` | The latest outgoing message fell back to SMS. | Nothing. |
| `Not delivered` | The Mac reported that the latest outgoing message failed to deliver. | Check the recipient or retry manually. |
| `not sent` | The message did not leave. | Press `e` to copy it back into the compose line, then send it again. |
| `may not have sent — check your phone` | The link broke or imsg gave no clear answer. | Look at your phone. If it is missing, copy it back with `e` and send it again. |

Delivery and read receipts appear beneath the latest outgoing message in the open chat when imsg
supports `message.send_status`. tapback never resends a message on its own. While the link is down
the compose line is disabled, so nothing queues for later.

## Status line

| Shown | Meaning |
|---|---|
| `connecting…` | The first connection is starting. |
| `connected` | The link is up. |
| `reconnecting at 15:00:04, r: now` | The link dropped and retries at that time. Press `r` to retry at once. |
| `database unreadable (Full Disk Access?)` | imsg cannot read the Messages database. Grant Full Disk Access (see above). tapback keeps retrying. |
| A failure and `r to retry` | tapback stopped retrying, for example imsg is not found or ssh refused the connection. Fix the cause, then press `r`. |

## What v1 does not do

- Send reactions, or edit or unsend messages.
- Create new group chats (starting a new 1:1 chat by phone number or email works; creating new group
  chats requires the bridge).
- Show typing indicators.
- Send read receipts or mark chats read on the Mac. tapback displays delivery and read status for
  your own sent messages, but a chat you read in tapback stays unread on your phone; tapback only
  remembers what you have seen, for its own unread dots.
- Send notifications.

## Where files live

| What | Unix (macOS, Linux) | Windows |
|---|---|---|
| Config | `$XDG_CONFIG_HOME/tapback/config.toml` (default `~/.config/tapback/config.toml`) | `%APPDATA%\tapback\config.toml` |
| Desktop GUI settings | `$XDG_CONFIG_HOME/tapback/tapback-qt.conf` (default `~/.config/tapback/tapback-qt.conf`, or native macOS `QSettings` defaults when `XDG_CONFIG_HOME` is unset) | — |
| Attachment copies (SSH mode) | `$XDG_CACHE_HOME/tapback/attachments` (default `~/.cache/tapback/attachments`) | `%LOCALAPPDATA%\tapback\cache\attachments` |
| Inline photo previews | `$XDG_CACHE_HOME/tapback/previews` (default `~/.cache/tapback/previews`) | `%LOCALAPPDATA%\tapback\cache\previews` |
| Clipboard screenshots | `$XDG_CACHE_HOME/tapback/clipboard` (default `~/.cache/tapback/clipboard`) | `%LOCALAPPDATA%\tapback\cache\clipboard` |
| `seen.toml`, `ui.toml` | `$XDG_STATE_HOME/tapback/` (default `~/.local/state/tapback/`) | `%LOCALAPPDATA%\tapback\state\` |
| Log | none, unless you pass `--log` | none, unless you pass `--log` |

On Windows, setting `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, or `XDG_CACHE_HOME` to an absolute path
overrides the `%APPDATA%` / `%LOCALAPPDATA%` default (`<XDG_*_HOME>\tapback`).

In SSH mode, opening an attachment copies it from the Mac into `attachments`. Inline photo previews
are cached as JPEGs in `previews` in both local and SSH modes, and pasted clipboard images are saved
privately in `clipboard`. tapback prunes all three cache folders automatically at startup and every
24 hours using `[cache]` (`max_age_days` and `max_mb`, evicting oldest-used files first), plus
interrupted `.part` files older than a day. You can still delete any cache directory by hand at any
time to reclaim space.

## Development

`scripts/check-all.sh` runs the checks of the forge's Rust and script CI jobs locally: the shell
scripts' syntax, formatting, clippy with warnings as errors, the tests, the docs, and the tests of
the commit-message script when node is installed. Run it before opening a pull request. The tests run
under [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov), and the check fails when they
reach too few of the lines. So the script needs llvm-tools (`rustup component add llvm-tools`) and
the cargo-llvm-cov version CI installs, and stops first, naming it, when either is missing.

`scripts/check-gui.sh` runs the checks of the forge's `gui` CI job locally: `clang-format` on C++
under `gui/qt/`, `all_qmllint`, a Debug build with `TAPBACK_COVERAGE=ON` and generated C++ bindings,
the offscreen CTest suite (launching `tapback-fake-imsg`), the `gcovr` line-coverage floor over
`gui/qt/src/` (excluding `main.cpp`), and a Release build of every target. It requires CMake, Ninja,
`clang-format`, Corrosion, Qt 6.12 (Quick, Test, `qmllint`), `gcovr` matching your compiler's
`gcov`, and `uniffi-bindgen-cpp` at `v0.10.0+v0.31.0`. Run both `scripts/check-all.sh` and
`scripts/check-gui.sh` before opening a pull request that touches `gui/` or Rust code.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
