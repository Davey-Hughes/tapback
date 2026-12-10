//! tapback, a terminal iMessage client, on the Mac or over SSH.

mod app;
mod compose;
mod input;
#[cfg(test)]
mod test_support;
mod ui;
mod wrap;

use std::ffi::OsStr;
use std::io::{self, stdout};
use std::iter;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use clap::Parser;
use ratatui::backend::Backend;
use ratatui::crossterm::event::{
    self as terminal_event, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste,
    EnableMouseCapture, Event as TermEvent,
};
use ratatui::crossterm::execute;
use ratatui::{DefaultTerminal, Terminal};
use tapback_core::config::{self, Mode, Overrides, Platform};
use tapback_core::dirs;
use tapback_core::log::ProtocolLog;
use tapback_core::session::{Event, Session, SessionOptions};

use crate::app::App;

/// The config file's name in the config directory.
const CONFIG_FILE: &str = "config.toml";
/// How long quitting waits for the session's last event. Closing has joined the session's
/// thread by then, so the event is on its way; the bound keeps a forwarder that died from
/// holding up the exit.
const CLOSE_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Parser)]
#[command(version, about)]
// The help text is given as `help` rather than doc comments, which rustdoc would read
// `[ssh]` in as a link.
struct Cli {
    #[arg(
        long,
        value_name = "HOST",
        help = "The Mac to run imsg on over ssh, in place of [ssh].host"
    )]
    host: Option<String>,
    #[arg(
        long,
        conflicts_with = "host",
        help = "Run imsg on this machine, setting [ssh] aside"
    )]
    local: bool,
    #[arg(long, help = "Turn the compose line off, so that nothing can be sent")]
    read_only: bool,
    #[arg(
        long,
        value_name = "FILE",
        help = "Append protocol events to FILE: methods, ids, error codes and timings, never \
                what a message says or who sent it"
    )]
    log: Option<PathBuf>,
}

/// What the flags and the config decided, before the terminal is touched.
struct Start {
    options: SessionOptions,
    app: App,
}

/// What reaches the window's loop, in the order it happened.
enum Input {
    Session(Event),
    Terminal(TermEvent),
    /// The terminal can no longer be read, and why. In raw mode Ctrl-C is a key, so without a
    /// reader nothing could quit.
    TerminalEnded(String),
}

/// Why the loop stopped.
enum Stop {
    /// The user quit, or nothing is left to send the loop anything.
    Quit,
    /// The session ended, or the terminal can no longer be read. The reason is `None` only for
    /// a session that was closed.
    Ended(Option<String>),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let path_var = std::env::var_os("PATH");
    let find = |program: &str| find_program(path_var.as_deref(), program);
    let started = dirs::config_dir()
        .map_err(|e| format!("cannot find the config directory: {e}"))
        .and_then(|dir| startup(&cli, &dir.join(CONFIG_FILE), Platform::current(), &find));
    let Start { options, mut app } = match started {
        Ok(start) => start,
        Err(error) => return fail(&error, 2),
    };
    let session = Arc::new(Session::open(options));
    let mut terminal = match open_terminal(app.mouse) {
        Ok(terminal) => terminal,
        Err(error) => {
            close_terminal();
            session.close();
            return fail(&format!("cannot open the terminal: {error}"), 1);
        }
    };
    let (to_window, inputs) = mpsc::channel();
    spawn_forwarders(&session, &to_window);
    // The forwarders hold the only senders, so the loop hears when both have gone.
    drop(to_window);
    let ran = run(&mut terminal, &mut app, &inputs, &session);
    close_terminal();
    match ran {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(reason)) => fail(&reason, 1),
        Err(error) => fail(&format!("cannot draw: {error}"), 1),
    }
}

fn fail(message: &str, code: u8) -> ExitCode {
    eprintln!("tapback: {message}");
    ExitCode::from(code)
}

/// Reads the config, settles where imsg runs, and builds what the session and the window start
/// with. Every error is one for the user to fix, so main reports it before the terminal changes.
fn startup(
    cli: &Cli,
    config_path: &Path,
    platform: Platform,
    find: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<Start, String> {
    let config = config::load(config_path).map_err(|e| e.to_string())?;
    let overrides = Overrides {
        host: cli.host.clone(),
        local: cli.local,
    };
    let mode = config::resolve_mode(&config, config_path, &overrides, platform, find)
        .map_err(|e| e.to_string())?;
    let log = cli
        .log
        .as_deref()
        .map(|path| {
            ProtocolLog::open(path)
                .map_err(|e| format!("cannot open the log file {}: {e}", path.display()))
        })
        .transpose()?;
    let options = SessionOptions::for_mode(&mode, &config, platform, cli.read_only, log, false)
        .map_err(|e| format!("cannot find the state and cache directories: {e}"))?;
    let mut app = App::new(cli.read_only, config.ui.mouse);
    app.imsg_location = Some(imsg_location(&mode));
    Ok(Start { options, app })
}

/// Where imsg is run from, as "imsg not found" names it.
fn imsg_location(mode: &Mode) -> String {
    match mode {
        Mode::Local { imsg } => imsg.display().to_string(),
        Mode::Ssh { host, imsg_path } => format!("{imsg_path} on {host}"),
    }
}

/// Finds `program` as a shell would: an absolute path where it is, a bare name in the
/// directories of `path_var`, a `PATH` value. Relative directories in it are skipped: they
/// name wherever tapback was started, and would run whatever `imsg` sits there.
fn find_program(path_var: Option<&OsStr>, program: &str) -> Option<PathBuf> {
    let program = Path::new(program);
    if program.is_absolute() {
        return runnable(program).then(|| program.to_owned());
    }
    std::env::split_paths(path_var?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| runnable(candidate))
}

/// A file the user may run: on unix, one with an execute bit set.
fn runnable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

/// Takes the terminal over: raw mode and the alternate screen, then bracketed paste always, and
/// mouse reports when the config asks for them. Without bracketed paste a pasted line break
/// arrives as Enter, which sends.
fn open_terminal(mouse: bool) -> io::Result<DefaultTerminal> {
    let terminal = ratatui::try_init()?;
    hook_panics();
    execute!(stdout(), EnableBracketedPaste)?;
    if mouse {
        execute!(stdout(), EnableMouseCapture)?;
    }
    Ok(terminal)
}

/// Gives the terminal back. Mouse reports and bracketed paste are turned off first: a shell left
/// with them on prints escape codes for every click and paste.
fn close_terminal() {
    release_input();
    ratatui::restore();
}

fn release_input() {
    // Turning off what was never turned on does no harm. A failure means the terminal is gone,
    // and there is nothing better to do on the way out.
    let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
}

/// For a panic on the window's thread, which ends tapback, the hook releases mouse and paste and
/// then runs the one `try_init` installed, which restores the screen and prints the panic. A
/// panic on any other thread prints nothing, since that would draw over the window. Of those, the
/// session's thread and the attachment copier catch their panics and report them, as the end of
/// the session and a failed attachment, and the terminal's reader reports its own end to the
/// loop; any other thread's panic shows only through the channels it leaves behind.
fn hook_panics() {
    let restore = panic::take_hook();
    let window = thread::current().id();
    panic::set_hook(Box::new(move |info| {
        on_window_thread(window, || {
            release_input();
            restore(info);
        });
    }));
}

/// Runs `give_back` only on the thread `window`.
fn on_window_thread(window: ThreadId, give_back: impl FnOnce()) {
    if thread::current().id() == window {
        give_back();
    }
}

/// Starts the threads that feed the loop. Neither is joined: the terminal's can be blocked in a
/// read when tapback exits.
fn spawn_forwarders(session: &Arc<Session>, to_window: &Sender<Input>) {
    let (session, to_loop) = (Arc::clone(session), to_window.clone());
    thread::spawn(move || forward_session(&session, &to_loop));
    let to_loop = to_window.clone();
    thread::spawn(move || forward_terminal(terminal_event::read, &to_loop));
}

/// Hands the session's events to the loop, up to the last one.
fn forward_session(session: &Session, to_window: &Sender<Input>) {
    while let Some(event) = session.next_event() {
        if to_window.send(Input::Session(event)).is_err() {
            return;
        }
    }
}

/// Hands what the terminal reports to the loop. When reading stops, by an error or a panic, the
/// last thing sent says so, and the loop ends: with no reader, no key could quit.
fn forward_terminal(mut read: impl FnMut() -> io::Result<TermEvent>, to_window: &Sender<Input>) {
    let ended = panic::catch_unwind(AssertUnwindSafe(|| {
        loop {
            match read() {
                Ok(event) if !input::acts_on(&event) => {}
                Ok(event) => {
                    if to_window.send(Input::Terminal(event)).is_err() {
                        return None;
                    }
                }
                Err(error) => return Some(format!("cannot read the terminal: {error}")),
            }
        }
    }));
    let why = match ended {
        Ok(Some(why)) => why,
        // The loop has gone, so nobody is left to tell.
        Ok(None) => return,
        Err(_) => "the terminal reader panicked".to_owned(),
    };
    // Fails only once the loop has gone.
    let _ = to_window.send(Input::TerminalEnded(why));
}

/// Runs the window until the user quits, the session ends or the terminal can no longer be read,
/// then closes the session. Returns why tapback ends with an error: the reason the session gave
/// when it ended on its own, or why the terminal cannot be read.
///
/// # Errors
/// A frame that could not be drawn. The session is closed by then too.
fn run<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    inputs: &Receiver<Input>,
    session: &Session,
) -> Result<Option<String>, B::Error> {
    let stopped = window(terminal, app, inputs, session);
    session.close();
    Ok(match stopped? {
        Stop::Ended(fatal) => fatal,
        Stop::Quit => wait_for_end(inputs),
    })
}

/// Draws, and takes in what came meanwhile, until the loop should stop.
fn window<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    inputs: &Receiver<Input>,
    session: &Session,
) -> Result<Stop, B::Error> {
    loop {
        terminal.draw(|frame| ui::render(app, frame))?;
        // `Seen` and `LoadOlder` depend on what the frame showed, so they follow every draw.
        for action in app.after_draw() {
            session.send(action);
        }
        let Ok(first) = inputs.recv() else {
            return Ok(Stop::Quit);
        };
        // Whatever else is queued goes in before the next frame, so a burst draws once.
        for input in iter::once(first).chain(inputs.try_iter()) {
            if let Some(stop) = feed(app, input, session) {
                return Ok(stop);
            }
        }
    }
}

/// Hands one input to the window, and what it asks for to the session. Says why to stop, once
/// the loop should.
fn feed(app: &mut App, input: Input, session: &Session) -> Option<Stop> {
    match input {
        Input::Session(Event::Ended { fatal }) => return Some(Stop::Ended(fatal)),
        Input::Session(event) => app.on_session(event),
        Input::Terminal(event) => {
            for action in app.on_input(&event) {
                session.send(action);
            }
        }
        Input::TerminalEnded(why) => return Some(Stop::Ended(Some(why))),
    }
    app.should_quit().then_some(Stop::Quit)
}

/// Waits for the `Ended` that closing the session sent, and returns its reason: the session can
/// have ended on its own just as the user quit.
fn wait_for_end(inputs: &Receiver<Input>) -> Option<String> {
    let deadline = Instant::now() + CLOSE_WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match inputs.recv_timeout(left) {
            Ok(Input::Session(Event::Ended { fatal })) => return fatal,
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::iter;
    use std::sync::mpsc::RecvTimeoutError;

    use clap::CommandFactory;
    use clap::error::ErrorKind;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use serde_json::json;
    use tapback_core::config::CacheConfig;
    use tapback_core::imsg::child::{ChildIo, Spawner};
    use tapback_core::session::{MessageKey, Timing};
    use tapback_core::test_support::{FakeImsg, NoOpener, fixture};

    use super::*;
    use crate::test_support::{app, screen, text_in};

    /// How long a test waits for the session to end before it fails. Far past what any step
    /// takes, so only a session or a window that is stuck reaches it.
    const WAIT: Duration = Duration::from_secs(10);

    fn options(spawner: Arc<dyn Spawner>, dir: &Path) -> SessionOptions {
        SessionOptions {
            spawner,
            fetcher: None,
            opener: Arc::new(NoOpener),
            state_dir: dir.to_owned(),
            cache_dir: dir.join("cache"),
            read_only: false,
            log: None,
            timing: Timing {
                tick: Duration::from_millis(5),
                ..Timing::default()
            },
            previews: None,
            cache: CacheConfig::default(),
        }
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    /// Runs the real loop over `session` on an 80×24 test terminal until the session has ended.
    /// Its events come through `forward_session` and then `user`, who plays the person at the
    /// keyboard: `user` sees each event before the window does and returns the keys pressed in
    /// answer, which reach the window right behind that event. When the session has not ended
    /// within `WAIT`, the window's inputs end and the test fails instead of hanging.
    fn drive(
        session: &Arc<Session>,
        app: &mut App,
        mut user: impl FnMut(&Event) -> Vec<KeyEvent> + Send + 'static,
    ) -> (Option<String>, Terminal<TestBackend>) {
        let (to_user, from_session) = mpsc::channel();
        let forwarder = {
            let session = Arc::clone(session);
            thread::spawn(move || forward_session(&session, &to_user))
        };
        let (to_window, inputs) = mpsc::channel();
        let relay = thread::spawn(move || {
            let deadline = Instant::now() + WAIT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let input = match from_session.recv_timeout(left) {
                    Ok(input) => input,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => panic!("the session ran past {WAIT:?}"),
                };
                let keys = if let Input::Session(event) = &input {
                    user(event)
                } else {
                    Vec::new()
                };
                // The window has gone only once the loop has returned, and then nobody reads.
                let _ = to_window.send(input);
                for key in keys {
                    let _ = to_window.send(Input::Terminal(TermEvent::Key(key)));
                }
            }
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let fatal = run(&mut terminal, app, &inputs, session).unwrap();
        relay.join().expect("the session ended in time");
        forwarder.join().unwrap();
        (fatal, terminal)
    }

    #[test]
    fn end_to_end_with_fake() {
        let mut echo = fixture("notify-new.json");
        let row = echo["params"]["message"].as_object_mut().unwrap();
        row.remove("sender_name");
        for (key, value) in [
            ("id", json!(900)),
            ("guid", json!("MSG-0900")),
            ("sender", json!("+15555550100")),
            ("is_from_me", json!(true)),
            ("is_read", json!(true)),
            ("text", json!("hi")),
        ] {
            row.insert(key.to_owned(), value);
        }
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply("messages.history", fixture("history-direct.json"))
            .reply("send", json!({"ok": true, "id": 900, "guid": "MSG-0900"}))
            .notify_after("send", echo);
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(Session::open(options(Arc::new(fake.clone()), dir.path())));
        let mut app = app();
        let mut step = 0;
        let (fatal, mut terminal) = drive(&session, &mut app, move |event| {
            let keys = match (step, event) {
                // Chat 1 is the newest, so the list's cursor starts on it.
                (0, Event::Chats(_)) => vec![press(KeyCode::Enter)],
                (1, Event::Conversation(Some(view)))
                    if view.chat_id == 1 && !view.messages.is_empty() && view.can_send =>
                {
                    "hi".chars()
                        .map(|c| press(KeyCode::Char(c)))
                        .chain([press(KeyCode::Enter)])
                        .collect()
                }
                (2, Event::Conversation(Some(view)))
                    if view.messages.iter().any(|m| m.key == MessageKey::Row(900)) =>
                {
                    vec![ctrl_c()]
                }
                _ => return Vec::new(),
            };
            step += 1;
            keys
        });
        assert_eq!(fatal, None);

        let sends: Vec<_> = fake
            .requests()
            .into_iter()
            .filter(|request| request["method"] == "send")
            .collect();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0]["params"]["text"], "hi");

        // The window as it stood when the user quit: the echo in place of the sending row.
        terminal.draw(|frame| ui::render(&mut app, frame)).unwrap();
        let whole = screen(&terminal).join("\n");
        assert!(!whole.contains("sending"), "{whole}");
        let &(sent, index) = app.areas.message_rows.last().unwrap();
        assert_eq!(index, 3, "{whole}");
        let rows = text_in(&terminal, sent);
        assert!(rows.iter().any(|row| row.trim() == "hi"), "{rows:#?}");
        // The chat was drawn with its newest message on screen, and the loop told the session.
        assert!(dir.path().join("seen.toml").exists());
    }

    /// Panics where the session starts imsg, which ends the session on its own.
    struct PanickingSpawner;

    impl Spawner for PanickingSpawner {
        fn spawn(&self) -> io::Result<ChildIo> {
            panic!("synthetic spawner panic")
        }
    }

    #[test]
    fn a_session_that_ends_on_its_own_ends_the_window_with_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(Session::open(options(
            Arc::new(PanickingSpawner),
            dir.path(),
        )));
        let (fatal, _) = drive(&session, &mut app(), |_| Vec::new());
        assert_eq!(fatal.as_deref(), Some("synthetic spawner panic"));
    }

    #[test]
    fn the_window_stops_when_nothing_is_left_to_hear_from() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::open(options(Arc::new(FakeImsg::new()), dir.path()));
        let (to_window, inputs) = mpsc::channel();
        drop(to_window);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let fatal = run(&mut terminal, &mut app(), &inputs, &session).unwrap();
        assert_eq!(fatal, None);
        // The loop closed the session on its way out, so its events have come to their end.
        let last = iter::from_fn(|| session.next_event()).last();
        assert_eq!(last, Some(Event::Ended { fatal: None }));
    }

    #[test]
    fn the_session_is_forwarded_until_the_window_has_gone() {
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(Session::open(options(
            Arc::new(FakeImsg::new()),
            dir.path(),
        )));
        let (to_window, inputs) = mpsc::channel();
        drop(inputs);
        let (done, finished) = mpsc::channel();
        let forwarder = Arc::clone(&session);
        thread::spawn(move || {
            forward_session(&forwarder, &to_window);
            let _ = done.send(());
        });
        // The session is still open, so only the window's absence can have stopped it.
        let stopped = finished.recv_timeout(WAIT);
        session.close();
        assert_eq!(stopped, Ok(()));
    }

    #[test]
    fn quitting_reports_an_end_that_came_meanwhile() {
        let (to_window, inputs) = mpsc::channel();
        to_window
            .send(Input::Terminal(TermEvent::FocusGained))
            .unwrap();
        to_window
            .send(Input::Session(Event::Ended {
                fatal: Some("synthetic failure".to_owned()),
            }))
            .unwrap();
        assert_eq!(wait_for_end(&inputs).as_deref(), Some("synthetic failure"));
        to_window
            .send(Input::Session(Event::Ended { fatal: None }))
            .unwrap();
        assert_eq!(wait_for_end(&inputs), None);
        // Nothing left to say it ended: the wait gives up rather than hold the exit.
        drop(to_window);
        assert_eq!(wait_for_end(&inputs), None);
    }

    #[test]
    fn the_terminal_is_read_until_reading_fails_or_the_window_has_gone() {
        let (to_window, inputs) = mpsc::channel();
        let mut reads = vec![
            Ok(TermEvent::FocusGained),
            Err(io::Error::other("synthetic read failure")),
            Ok(TermEvent::FocusLost),
        ]
        .into_iter();
        forward_terminal(|| reads.next().unwrap(), &to_window);
        drop(to_window);
        let forwarded: Vec<_> = inputs.iter().collect();
        assert!(
            matches!(
                &forwarded[..],
                [Input::Terminal(TermEvent::FocusGained), Input::TerminalEnded(why)]
                    if why == "cannot read the terminal: synthetic read failure"
            ),
            "{} forwarded",
            forwarded.len()
        );

        let (to_window, inputs) = mpsc::channel();
        drop(inputs);
        let mut read = 0;
        forward_terminal(
            || {
                read += 1;
                Ok(TermEvent::FocusGained)
            },
            &to_window,
        );
        assert_eq!(read, 1);
    }

    #[test]
    fn mouse_reports_the_window_ignores_never_reach_the_loop() {
        let mouse = |kind| {
            Ok(TermEvent::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }))
        };
        let (to_window, inputs) = mpsc::channel();
        let mut reads = vec![
            mouse(MouseEventKind::Moved),
            mouse(MouseEventKind::Drag(MouseButton::Left)),
            mouse(MouseEventKind::ScrollUp),
            Err(io::Error::other("synthetic read failure")),
        ]
        .into_iter();
        forward_terminal(|| reads.next().unwrap(), &to_window);
        drop(to_window);
        let forwarded: Vec<_> = inputs.iter().collect();
        assert!(
            matches!(
                &forwarded[..],
                [
                    Input::Terminal(TermEvent::Mouse(MouseEvent {
                        kind: MouseEventKind::ScrollUp,
                        ..
                    })),
                    Input::TerminalEnded(_)
                ]
            ),
            "{} forwarded",
            forwarded.len()
        );
    }

    #[test]
    fn a_reader_that_panics_still_says_the_terminal_has_ended() {
        let (to_window, inputs) = mpsc::channel();
        forward_terminal(|| panic!("synthetic reader panic"), &to_window);
        drop(to_window);
        let forwarded: Vec<_> = inputs.iter().collect();
        assert!(
            matches!(
                &forwarded[..],
                [Input::TerminalEnded(why)] if why == "the terminal reader panicked"
            ),
            "{} forwarded",
            forwarded.len()
        );
    }

    #[test]
    fn a_terminal_that_cannot_be_read_ends_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::open(options(Arc::new(FakeImsg::new()), dir.path()));
        let (to_window, inputs) = mpsc::channel();
        forward_terminal(
            || Err(io::Error::other("synthetic read failure")),
            &to_window,
        );
        // With no sender left, a loop that missed the end would stop on the disconnect and fail
        // below rather than hang.
        drop(to_window);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let fatal = run(&mut terminal, &mut app(), &inputs, &session).unwrap();
        assert_eq!(
            fatal.as_deref(),
            Some("cannot read the terminal: synthetic read failure")
        );
    }

    #[test]
    fn only_a_panic_on_the_windows_thread_gives_the_terminal_back() {
        let window = thread::current().id();
        let mut given_back = false;
        on_window_thread(window, || given_back = true);
        assert!(given_back);
        let elsewhere = thread::spawn(move || {
            let mut given_back = false;
            on_window_thread(window, || given_back = true);
            given_back
        })
        .join()
        .unwrap();
        assert!(!elsewhere);
    }

    #[test]
    fn cli_rejects_host_with_local() {
        let error =
            Cli::try_parse_from(["tapback", "--host", "mac.example.com", "--local"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn cli_takes_every_flag() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "tapback",
            "--host",
            "mac.example.com",
            "--read-only",
            "--log",
            "/x/protocol.log",
        ])
        .unwrap();
        assert_eq!(cli.host.as_deref(), Some("mac.example.com"));
        assert!(cli.read_only && !cli.local);
        assert_eq!(cli.log, Some(PathBuf::from("/x/protocol.log")));
    }

    fn nowhere(_: &str) -> Option<PathBuf> {
        None
    }

    /// `startup` for the flags `args`, with `config` as the text of the config file in `dir`
    /// (`None`: no file).
    fn start(
        dir: &Path,
        args: &[&str],
        config: Option<&str>,
        platform: Platform,
        find: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> Result<Start, String> {
        let path = dir.join("config.toml");
        if let Some(text) = config {
            fs::write(&path, text).unwrap();
        }
        let cli = Cli::try_parse_from(iter::once("tapback").chain(args.iter().copied())).unwrap();
        startup(&cli, &path, platform, find)
    }

    #[test]
    fn with_no_config_linux_names_the_file_to_set_a_host_in() {
        let dir = tempfile::tempdir().unwrap();
        let error = start(dir.path(), &[], None, Platform::Other, &nowhere)
            .err()
            .unwrap();
        let file = dir.path().join("config.toml");
        assert!(
            error.contains(&format!("[ssh].host in {}", file.display())),
            "{error}"
        );
    }

    #[test]
    fn local_without_imsg_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let config = Some("[ssh]\nhost = \"mac.example.com\"\n");
        let error = start(dir.path(), &["--local"], config, Platform::Other, &nowhere)
            .err()
            .unwrap();
        assert_eq!(
            error,
            "imsg was not found on PATH or at /opt/homebrew/bin/imsg. Install it, or leave out \
             --local to run it over ssh"
        );
    }

    #[test]
    fn a_config_file_that_does_not_parse_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let config = Some("[ui]\nmosue = true\n");
        let error = start(dir.path(), &["--local"], config, Platform::Other, &nowhere)
            .err()
            .unwrap();
        let file = dir.path().join("config.toml");
        assert!(
            error.starts_with(&format!("the config file {} is not valid", file.display())),
            "{error}"
        );
    }

    #[test]
    fn a_log_that_cannot_be_opened_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("missing").join("protocol.log");
        let args = ["--host", "mac.example.com", "--log", log.to_str().unwrap()];
        let error = start(dir.path(), &args, None, Platform::Other, &nowhere)
            .err()
            .unwrap();
        assert!(
            error.starts_with(&format!("cannot open the log file {}: ", log.display())),
            "{error}"
        );
    }

    #[test]
    fn ssh_mode_takes_the_flags_and_the_ui_config() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("protocol.log");
        let args = [
            "--host",
            "mac.example.com",
            "--read-only",
            "--log",
            log.to_str().unwrap(),
        ];
        let config = Some("[ui]\nmouse = false\n");
        let Start { options, app } =
            start(dir.path(), &args, config, Platform::Other, &nowhere).unwrap();
        assert_eq!(
            app.imsg_location.as_deref(),
            Some("/opt/homebrew/bin/imsg on mac.example.com")
        );
        assert!(app.read_only && options.read_only);
        assert!(!app.mouse);
        assert!(options.fetcher.is_some(), "ssh mode copies attachments");
        assert!(options.log.is_some() && log.exists());
    }

    #[test]
    fn local_mode_names_the_imsg_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));
        let Start { options, app } =
            start(dir.path(), &["--local"], None, Platform::Other, &find).unwrap();
        assert_eq!(app.imsg_location.as_deref(), Some("/x/bin/imsg"));
        assert!(!app.read_only && !options.read_only);
        assert!(app.mouse);
        assert!(options.fetcher.is_none() && options.log.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_program_is_found_only_where_it_can_run() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let [unrunnable, folder, bin] = ["unrunnable", "folder", "bin"].map(|d| dir.path().join(d));
        for d in [&unrunnable, &folder, &bin] {
            fs::create_dir(d).unwrap();
        }
        fs::write(unrunnable.join("imsg"), "").unwrap();
        fs::create_dir(folder.join("imsg")).unwrap();
        let imsg = bin.join("imsg");
        fs::write(&imsg, "").unwrap();
        fs::set_permissions(&imsg, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&unrunnable, &folder, &bin]).unwrap();

        assert_eq!(find_program(Some(&path), "imsg"), Some(imsg.clone()));
        assert_eq!(find_program(Some(&path), "other"), None);
        assert_eq!(find_program(None, "imsg"), None);
        // A path is taken as it is, whatever PATH says.
        assert_eq!(
            find_program(None, imsg.to_str().unwrap()),
            Some(imsg.clone())
        );
        let not_runnable = unrunnable.join("imsg");
        assert_eq!(
            find_program(Some(&path), not_runnable.to_str().unwrap()),
            None
        );
    }
}
