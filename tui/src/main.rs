//! tapback, a terminal iMessage client, on the Mac or over SSH.

mod app;
mod attach_prompt;
mod clipboard;
mod compose;
mod images;
mod input;
mod state;
#[cfg(test)]
mod test_support;
mod tmux;
mod ui;
mod wrap;

use std::cell::Cell;
use std::ffi::OsStr;
use std::io::{self, BufWriter, Stdout, Write, stdout};
use std::iter;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use clap::Parser;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self as terminal_event, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture,
    EnableBracketedPaste, EnableFocusChange, EnableMouseCapture, Event as TermEvent,
};
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, enable_raw_mode,
};
use ratatui::crossterm::{execute, queue};
use ratatui_image::picker::Picker;
use ratatui_image::picker::cap_parser::QueryStdioOptions;
use tapback_core::config::{self, Mode, Overrides, Platform};
use tapback_core::dirs;
use tapback_core::log::ProtocolLog;
use tapback_core::session::{Event, Session, SessionOptions};

use crate::app::{App, ComposeTarget};
use crate::attach_prompt::{StagedAttachment, inspect_attachment};
use crate::clipboard::{
    ClipboardError, ClipboardReader, SystemClipboardReader, save_clipboard_image,
};
use crate::images::{
    DecodeQueue, DecodeResult, DecodeWorklist, ImageBackend, ImageStore, RatatuiBackend,
};
use crate::state::UI_STATE_FILE;
use crate::tmux::{CommandTmux, QUERY_TIMEOUT_MS, TmuxEnv, TmuxGuard, accepts_protocol};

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
        help = "The Mac to run imsg on over ssh (alias, user@host, or ssh://[user@]host[:port]), \
                in place of [ssh].host"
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

/// What the flags and the config decided, before the terminal is taken over.
struct Start {
    options: SessionOptions,
    app: App,
    image_backend: Option<Arc<dyn ImageBackend>>,
    tmux_guard: TmuxGuard,
}

/// What reaches the window's loop, in the order it happened.
enum Input {
    Session(Event),
    Terminal(TermEvent),
    /// The terminal can no longer be read, and why. In raw mode Ctrl-C is a key, so without a
    /// reader nothing could quit.
    TerminalEnded(String),
    ImageDecoded(DecodeResult),
    ClipboardRead {
        target: ComposeTarget,
        result: Result<StagedAttachment, ClipboardError>,
    },
}

/// Why the loop stopped.
enum Stop {
    /// The user quit, or nothing is left to send the loop anything.
    Quit,
    /// The session ended, or the terminal can no longer be read. The reason is `None` only for
    /// a session that was closed.
    Ended(Option<String>),
}

/// Outcome of handling one loop input.
enum Feed {
    /// Stop the window loop.
    Stop(Stop),
    /// The visible state may have changed and needs a frame draw.
    Redraw,
    /// State updated off-screen or input was stale; no frame draw needed.
    NoRedraw,
}

/// Shared flag that defers intermediate backend flushes while a synchronized frame is staged.
#[derive(Clone, Default)]
struct FrameGate(Rc<Cell<bool>>);

impl FrameGate {
    fn set(&self, buffering: bool) {
        self.0.set(buffering);
    }

    fn is_buffering(&self) -> bool {
        self.0.get()
    }
}

/// Buffers terminal writes through `BufWriter` and stages an entire synchronized frame so cursor
/// hide/show, clears, cell diffs, and Kitty deletes reach the terminal in one flush per frame.
struct FrameBuffer<W: Write> {
    writer: BufWriter<W>,
    staging: Vec<u8>,
    gate: FrameGate,
}

impl<W: Write> FrameBuffer<W> {
    fn pair(writer: W) -> (Self, CrosstermFrameSync) {
        let gate = FrameGate::default();
        let buffer = Self {
            writer: BufWriter::new(writer),
            staging: Vec::new(),
            gate: gate.clone(),
        };
        (buffer, CrosstermFrameSync { gate })
    }
}

impl<W: Write> Write for FrameBuffer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.gate.is_buffering() {
            self.staging.extend_from_slice(buf);
            Ok(buf.len())
        } else {
            self.writer.write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.gate.is_buffering() {
            return Ok(());
        }
        if !self.staging.is_empty() {
            let result = self.writer.write_all(&self.staging);
            self.staging.clear();
            result?;
        }
        self.writer.flush()
    }
}

/// Coordinates DEC 2026 synchronized output framing and raw Kitty delete escapes with a `Backend`.
trait FrameSync<B: Backend> {
    fn begin_frame(&mut self, backend: &mut B) -> Result<(), B::Error>;
    fn write_escape(&mut self, backend: &mut B, seq: &str) -> Result<(), B::Error>;
    fn end_frame(&mut self, backend: &mut B) -> Result<(), B::Error>;
}

struct CrosstermFrameSync {
    gate: FrameGate,
}

impl<W: Write> FrameSync<CrosstermBackend<FrameBuffer<W>>> for CrosstermFrameSync {
    fn begin_frame(&mut self, backend: &mut CrosstermBackend<FrameBuffer<W>>) -> io::Result<()> {
        self.gate.set(true);
        queue!(backend, BeginSynchronizedUpdate)
    }

    fn write_escape(
        &mut self,
        backend: &mut CrosstermBackend<FrameBuffer<W>>,
        seq: &str,
    ) -> io::Result<()> {
        backend.write_all(seq.as_bytes())
    }

    fn end_frame(&mut self, backend: &mut CrosstermBackend<FrameBuffer<W>>) -> io::Result<()> {
        let ended = queue!(backend, EndSynchronizedUpdate);
        self.gate.set(false);
        let flushed = Write::flush(backend);
        ended.and(flushed)
    }
}

type AppTerminal = Terminal<CrosstermBackend<FrameBuffer<Stdout>>>;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let path_var = std::env::var_os("PATH");
    let find = |program: &str| find_program(path_var.as_deref(), program);
    let started = dirs::config_dir()
        .map_err(|e| format!("cannot find the config directory: {e}"))
        .and_then(|dir| {
            startup(
                &cli,
                &dir.join(CONFIG_FILE),
                None,
                Platform::current(),
                &find,
                &probe_terminal,
            )
        });
    let Start {
        options,
        mut app,
        image_backend,
        tmux_guard,
    } = match started {
        Ok(start) => start,
        Err(error) => return fail(&error, 2),
    };
    let options_cache_dir = options.cache_dir.clone();
    let session = Arc::new(Session::open(options));
    let (mut terminal, mut frame_sync) =
        match open_terminal(app.mouse, app.images_enabled(), tmux_guard.restore_handle()) {
            Ok(opened) => opened,
            Err(error) => {
                close_terminal();
                drop(tmux_guard);
                session.close();
                return fail(&format!("cannot open the terminal: {error}"), 1);
            }
        };
    let (to_window, inputs) = mpsc::channel();
    spawn_forwarders(&session, &to_window);
    let image_jobs = image_backend.map(|backend| {
        let generation = app
            .images
            .as_ref()
            .expect("image backend implies ImageStore")
            .generation_counter();
        spawn_image_worker(backend, generation, &to_window)
    });
    let clipboard_jobs = ClipboardWorker::spawn(
        Arc::new(SystemClipboardReader),
        options_cache_dir,
        &to_window,
    );
    // The forwarders signal exit via `Event::Ended` or `Input::TerminalEnded`; `main` holds
    // `image_jobs` and `clipboard_jobs` until `run` returns so the workers stay alive across the
    // loop.
    drop(to_window);
    let ran = run(
        &mut terminal,
        &mut app,
        &inputs,
        &session,
        image_jobs.as_ref(),
        Some(&clipboard_jobs),
        &mut frame_sync,
    );
    drop(clipboard_jobs);
    drop(image_jobs);
    close_terminal();
    drop(tmux_guard);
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

/// Terminal probe options for inline images: enables zlib Kitty compression (`o=z`) to shrink
/// passthrough bursts while leaving shared-memory probing off so discarded decodes never leak
/// `/dev/shm` files.
fn query_stdio_options() -> QueryStdioOptions {
    QueryStdioOptions {
        timeout_ms: QUERY_TIMEOUT_MS,
        kitty_compression: true,
        ..Default::default()
    }
}

/// Queries the terminal once before entering raw mode to decide whether inline photos are
/// supported.
fn probe_terminal(inline: bool) -> (Option<Arc<dyn ImageBackend>>, TmuxGuard) {
    if !inline {
        return (None, TmuxGuard::noop());
    }
    let env = TmuxEnv::from_env();
    let (probe_result, guard) = tmux::probe_with_passthrough(Arc::new(CommandTmux), &env, || {
        Picker::from_query_stdio_with_options(query_stdio_options())
    });
    match probe_result {
        Ok(picker)
            if accepts_protocol(
                picker.protocol_type(),
                env.in_tmux || picker.tmux_detected(),
            ) =>
        {
            (Some(Arc::new(RatatuiBackend::new(picker))), guard)
        }
        _ => {
            drop(guard);
            (None, TmuxGuard::noop())
        }
    }
}

/// Reads the config, settles where imsg runs, probes inline photo support when enabled, and builds
/// what the session and the window start with. Every error is one for the user to fix, so main
/// reports it before the terminal changes.
fn startup(
    cli: &Cli,
    config_path: &Path,
    state_dir: Option<&Path>,
    platform: Platform,
    find: &dyn Fn(&str) -> Option<PathBuf>,
    probe_images: &dyn Fn(bool) -> (Option<Arc<dyn ImageBackend>>, TmuxGuard),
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
    let (image_backend, tmux_guard) = if config.photos.inline {
        probe_images(true)
    } else {
        (None, TmuxGuard::noop())
    };
    let mut options = SessionOptions::for_mode(
        &mode,
        &config,
        platform,
        cli.read_only,
        log,
        image_backend.is_some(),
    )
    .map_err(|e| format!("cannot find the state and cache directories: {e}"))?;
    if let Some(dir) = state_dir {
        options.state_dir = dir.to_path_buf();
    }
    let images = image_backend.clone().map(ImageStore::new);
    let mut app = App::with_images(cli.read_only, config.ui.mouse, images);
    app.message_style = config.ui.message_style;
    app.vim = config.ui.vim;
    app.imsg_location = Some(imsg_location(&mode));
    app.set_ui_state_path(options.state_dir.join(UI_STATE_FILE));
    Ok(Start {
        options,
        app,
        image_backend,
        tmux_guard,
    })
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
    find_program_with(path_var, program, cfg!(windows))
}

fn find_program_with(path_var: Option<&OsStr>, program: &str, is_windows: bool) -> Option<PathBuf> {
    let program = Path::new(program);
    if program.is_absolute() {
        return program_candidates(program, is_windows)
            .into_iter()
            .find(|candidate| runnable(candidate));
    }
    let names = program_candidates(program, is_windows);
    std::env::split_paths(path_var?)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| runnable(candidate))
}

fn program_candidates(program: &Path, is_windows: bool) -> Vec<PathBuf> {
    let mut candidates = vec![program.to_path_buf()];
    if is_windows && program.extension().is_none() && program.file_name().is_some() {
        candidates.push(program.with_extension("exe"));
    }
    candidates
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

/// Takes the terminal over: raw mode and the alternate screen, then bracketed paste always,
/// mouse reports when the config asks for them, and focus events when inline photos need
/// retransmission on focus gain. Without bracketed paste a pasted line break arrives as Enter,
/// which sends.
fn open_terminal(
    mouse: bool,
    focus_events: bool,
    restore_tmux: Arc<dyn Fn() + Send + Sync>,
) -> io::Result<(AppTerminal, CrosstermFrameSync)> {
    hook_panics(restore_tmux);
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    if mouse {
        execute!(stdout(), EnableMouseCapture)?;
    }
    if focus_events {
        execute!(stdout(), EnableFocusChange)?;
    }
    let (frame_buf, sync) = FrameBuffer::pair(stdout());
    let terminal = Terminal::new(CrosstermBackend::new(frame_buf))?;
    Ok((terminal, sync))
}

/// Gives the terminal back. Synchronized output, cursor visibility, focus, mouse reports and
/// bracketed paste are restored first: a shell left with them on prints escape codes for every
/// focus change, click and paste.
fn close_terminal() {
    release_input();
    ratatui::restore();
}

fn release_input() {
    // Turning off what was never turned on does no harm. A failure means the terminal is gone,
    // and there is nothing better to do on the way out.
    let _ = execute!(
        stdout(),
        EndSynchronizedUpdate,
        Show,
        DisableFocusChange,
        DisableMouseCapture,
        DisableBracketedPaste
    );
}

/// For a panic on the window's thread, which ends tapback, the hook restores the terminal and
/// input modes, restores tmux `allow-passthrough` if modified, and then runs the previous panic
/// hook to print the panic. A panic on any other thread prints nothing, since that would draw
/// over the window. Of those, the session's thread, attachment copier, preview converter, and
/// image decoder catch their panics and report them, and the terminal's reader reports its own
/// end to the loop; any other thread's panic shows only through the channels it leaves behind.
fn hook_panics(restore_tmux: Arc<dyn Fn() + Send + Sync>) {
    let restore = panic::take_hook();
    let window = thread::current().id();
    panic::set_hook(Box::new(move |info| {
        on_window_thread(window, || {
            close_terminal();
            restore_tmux();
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

/// Starts the background thread that decodes inline photo previews into terminal protocols.
fn spawn_image_worker(
    backend: Arc<dyn ImageBackend>,
    current_generation: Arc<AtomicU64>,
    to_window: &Sender<Input>,
) -> DecodeWorklist {
    let (worklist, queue) = DecodeQueue::pair();
    let to_loop = to_window.clone();
    thread::spawn(move || image_worker(backend.as_ref(), &current_generation, &queue, &to_loop));
    worklist
}

fn image_worker(
    backend: &dyn ImageBackend,
    current_generation: &AtomicU64,
    jobs: &DecodeQueue,
    to_window: &Sender<Input>,
) {
    while let Some(job) = jobs.pop(current_generation) {
        let prepared =
            panic::catch_unwind(AssertUnwindSafe(|| backend.prepare(&job.path, job.target)))
                .unwrap_or_else(|_| Err(io::Error::other("image decoder panicked")));
        let outcome = DecodeResult {
            generation: job.generation,
            key: job.key,
            result: prepared,
        };
        let delivered = to_window.send(Input::ImageDecoded(outcome)).is_ok();
        jobs.finish_in_flight();
        if !delivered {
            return;
        }
    }
}

/// Background worker that reads clipboard images off the UI thread, saves them privately under
/// `<cache_dir>/clipboard/`, and posts `Input::ClipboardRead` back to the window loop.
struct ClipboardWorker {
    tx: Sender<ComposeTarget>,
    in_flight: Arc<AtomicBool>,
}

impl ClipboardWorker {
    fn spawn(
        reader: Arc<dyn ClipboardReader>,
        cache_dir: PathBuf,
        to_window: &Sender<Input>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<ComposeTarget>();
        let in_flight = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&in_flight);
        let to_loop = to_window.clone();
        thread::spawn(move || {
            while let Ok(target) = rx.recv() {
                let result = panic::catch_unwind(AssertUnwindSafe(|| {
                    let image = reader.read_image()?;
                    let saved = save_clipboard_image(&cache_dir, &image)
                        .map_err(|e| ClipboardError::Failed(e.to_string()))?;
                    inspect_attachment(&saved).map_err(ClipboardError::Failed)
                }))
                .unwrap_or_else(|_| {
                    Err(ClipboardError::Failed("clipboard reader panicked".into()))
                });
                worker_flag.store(false, Ordering::Release);
                if to_loop
                    .send(Input::ClipboardRead { target, result })
                    .is_err()
                {
                    return;
                }
            }
        });
        Self { tx, in_flight }
    }

    fn request(&self, target: ComposeTarget) {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && self.tx.send(target).is_err()
        {
            self.in_flight.store(false, Ordering::Release);
        }
    }
}

/// Runs the window until the user quits, the session ends or the terminal can no longer be read,
/// then closes the session and flushes final Kitty image deletions. Returns why tapback ends with
/// an error: the reason the session gave when it ended on its own, or why the terminal cannot be
/// read.
///
/// # Errors
/// A frame that could not be drawn. The session is closed by then too.
fn run<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    inputs: &Receiver<Input>,
    session: &Session,
    image_jobs: Option<&DecodeWorklist>,
    clipboard_jobs: Option<&ClipboardWorker>,
    frame_sync: &mut impl FrameSync<B>,
) -> Result<Option<String>, B::Error> {
    let stopped = window(
        terminal,
        app,
        inputs,
        session,
        image_jobs,
        clipboard_jobs,
        frame_sync,
    );
    session.close();
    app.close_images();
    let _ = write_kitty_deletes(terminal.backend_mut(), app, frame_sync);
    let _ = terminal.backend_mut().flush();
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
    image_jobs: Option<&DecodeWorklist>,
    clipboard_jobs: Option<&ClipboardWorker>,
    frame_sync: &mut impl FrameSync<B>,
) -> Result<Stop, B::Error> {
    loop {
        draw_frame(terminal, app, frame_sync)?;
        if let Some(worker) = image_jobs {
            worker.replace(app.visible_decode_jobs());
        }
        // `Seen` and `LoadOlder` depend on what the frame showed, so they follow every draw.
        for action in app.after_draw() {
            session.send(action);
        }
        if let Some(action) = app.take_prefetch_action() {
            session.send(action);
        }
        loop {
            let first = match app.next_timeout() {
                Some(wait) => match inputs.recv_timeout(wait) {
                    Ok(input) => Some(input),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return Ok(Stop::Quit),
                },
                None => match inputs.recv() {
                    Ok(input) => Some(input),
                    Err(_) => return Ok(Stop::Quit),
                },
            };
            let Some(first) = first else {
                for action in app.on_tick() {
                    session.send(action);
                }
                break;
            };
            // Whatever else is queued goes in before the next frame, so a burst draws once.
            let mut redraw = false;
            for input in iter::once(first).chain(inputs.try_iter()) {
                match feed(app, input, session) {
                    Feed::Stop(stop) => return Ok(stop),
                    Feed::Redraw => redraw = true,
                    Feed::NoRedraw => {}
                }
                if let Some(target) = app.take_clipboard_request()
                    && let Some(worker) = clipboard_jobs
                {
                    worker.request(target);
                }
            }
            let tick_actions = app.on_tick();
            if !tick_actions.is_empty() {
                for action in tick_actions {
                    session.send(action);
                }
                redraw = true;
            }
            if redraw {
                break;
            }
        }
    }
}

/// Draws one synchronized frame: hides the cursor so repaints never flash it sweeping from
/// `(0, 0)`, emits pending Kitty deletes, optionally clears, draws the UI, emits any deletes
/// queued during layout (such as width narrowing), and flushes once after `EndSynchronizedUpdate`.
fn draw_frame<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    frame_sync: &mut impl FrameSync<B>,
) -> Result<(), B::Error> {
    frame_sync.begin_frame(terminal.backend_mut())?;
    let outcome = (|| -> Result<(), B::Error> {
        terminal.hide_cursor()?;
        write_kitty_deletes(terminal.backend_mut(), app, frame_sync)?;
        if app.take_clear_screen() {
            terminal.clear()?;
        }
        terminal.draw(|frame| ui::render(app, frame))?;
        write_kitty_deletes(terminal.backend_mut(), app, frame_sync)?;
        Ok(())
    })();
    let ended = frame_sync.end_frame(terminal.backend_mut());
    outcome.and(ended)
}

fn write_kitty_deletes<B: Backend>(
    backend: &mut B,
    app: &mut App,
    frame_sync: &mut impl FrameSync<B>,
) -> Result<(), B::Error> {
    if let Some(seq) = app.take_kitty_deletes() {
        frame_sync.write_escape(backend, &seq)?;
    }
    Ok(())
}

/// Hands one input to the window, and what it asks for to the session.
fn feed(app: &mut App, input: Input, session: &Session) -> Feed {
    let redraw = match input {
        Input::Session(Event::Ended { fatal }) => return Feed::Stop(Stop::Ended(fatal)),
        Input::Session(event) => {
            app.on_session(event);
            true
        }
        Input::Terminal(event) => {
            for action in app.on_input(&event) {
                session.send(action);
            }
            true
        }
        Input::TerminalEnded(why) => return Feed::Stop(Stop::Ended(Some(why))),
        Input::ImageDecoded(result) => app.on_image_decoded(result),
        Input::ClipboardRead { target, result } => {
            app.on_clipboard_read(target, result);
            true
        }
    };
    if app.should_quit() {
        Feed::Stop(Stop::Quit)
    } else if redraw {
        Feed::Redraw
    } else {
        Feed::NoRedraw
    }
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
    use std::convert::Infallible;
    use std::fs;
    use std::io::Write;
    use std::iter;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use clap::CommandFactory;
    use clap::error::ErrorKind;
    use ratatui::backend::{ClearType, TestBackend, WindowSize};
    use ratatui::buffer::Cell;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::{Position, Size};
    use serde_json::json;
    use tapback_core::config::CacheConfig;
    use tapback_core::imsg::child::{ChildIo, Spawner};
    use tapback_core::session::{MessageKey, PreviewOptions, Timing};
    use tapback_core::stage::LocalFileStager;
    use tapback_core::test_support::{FakeConverter, FakeImsg, NoOpener, fixture};

    use super::*;
    use crate::images::{DecodeJob, PreparedImage, kitty_delete_sequence};
    use crate::test_support::{FakeImageBackend, app, screen, text_in};

    /// How long a test waits for the session to end before it fails. Far past what any step
    /// takes, so only a session or a window that is stuck reaches it.
    const WAIT: Duration = Duration::from_secs(10);

    fn options(spawner: Arc<dyn Spawner>, dir: &Path) -> SessionOptions {
        SessionOptions {
            spawner,
            fetcher: None,
            opener: Arc::new(NoOpener),
            stager: Arc::new(LocalFileStager),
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
    struct WriterFrameSync<'a, W: Write>(&'a mut W);

    impl<B: Backend, W: Write> FrameSync<B> for WriterFrameSync<'_, W> {
        fn begin_frame(&mut self, _backend: &mut B) -> Result<(), B::Error> {
            Ok(())
        }

        fn write_escape(&mut self, _backend: &mut B, seq: &str) -> Result<(), B::Error> {
            let _ = self.0.write_all(seq.as_bytes());
            let _ = self.0.flush();
            Ok(())
        }

        fn end_frame(&mut self, _backend: &mut B) -> Result<(), B::Error> {
            Ok(())
        }
    }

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
        let mut sink = io::sink();
        let fatal = run(
            &mut terminal,
            app,
            &inputs,
            session,
            None,
            None,
            &mut WriterFrameSync(&mut sink),
        )
        .unwrap();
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
        assert!(rows.iter().any(|row| row.trim() == "│ hi │"), "{rows:#?}");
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
        let mut sink = io::sink();
        let fatal = run(
            &mut terminal,
            &mut app(),
            &inputs,
            &session,
            None,
            None,
            &mut WriterFrameSync(&mut sink),
        )
        .unwrap();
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
        let mut sink = io::sink();
        let fatal = run(
            &mut terminal,
            &mut app(),
            &inputs,
            &session,
            None,
            None,
            &mut WriterFrameSync(&mut sink),
        )
        .unwrap();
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
        start_with_probe(dir, args, config, platform, find, &|_| {
            (None, TmuxGuard::noop())
        })
    }

    fn start_with_probe(
        dir: &Path,
        args: &[&str],
        config: Option<&str>,
        platform: Platform,
        find: &dyn Fn(&str) -> Option<PathBuf>,
        probe_images: &dyn Fn(bool) -> (Option<Arc<dyn ImageBackend>>, TmuxGuard),
    ) -> Result<Start, String> {
        let path = dir.join("config.toml");
        if let Some(text) = config {
            fs::write(&path, text).unwrap();
        }
        let cli = Cli::try_parse_from(iter::once("tapback").chain(args.iter().copied())).unwrap();
        startup(&cli, &path, None, platform, find, probe_images)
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
        let Start { options, app, .. } =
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
    fn startup_accepts_ssh_uri_and_rejects_bad_uri() {
        let dir = tempfile::tempdir().unwrap();
        let Start { options, app, .. } = start(
            dir.path(),
            &["--host", "ssh://user@mac.example.com:2222"],
            None,
            Platform::Other,
            &nowhere,
        )
        .unwrap();
        assert_eq!(
            app.imsg_location.as_deref(),
            Some("/opt/homebrew/bin/imsg on ssh://user@mac.example.com:2222")
        );
        assert!(options.fetcher.is_some());

        let err = start(
            dir.path(),
            &["--host", "tcp://mac.example.com"],
            None,
            Platform::Other,
            &nowhere,
        )
        .err()
        .unwrap();
        assert!(err.contains("--host") && err.contains("ssh://"), "{err}");

        let err = start(
            dir.path(),
            &[],
            Some("[ssh]\nhost = \"ssh://mac.example.com/path\"\n"),
            Platform::Other,
            &nowhere,
        )
        .err()
        .unwrap();
        assert!(
            err.contains("[ssh].host in") && err.contains("path"),
            "{err}"
        );
    }

    #[test]
    fn cli_help_documents_ssh_uri() {
        let help = Cli::command().render_long_help().to_string();
        assert!(
            help.contains("ssh://[user@]host[:port]"),
            "long help missing ssh://[user@]host[:port]:\n{help}"
        );
    }

    #[test]
    fn local_mode_names_the_imsg_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));
        let Start { options, app, .. } =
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

    #[test]
    fn find_program_windows_falls_back_to_exe_when_extension_missing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let ssh_exe = bin.join("ssh.exe");
        fs::write(&ssh_exe, b"synthetic").unwrap();
        let cmd_exe = bin.join("tool.cmd.exe");
        fs::write(&cmd_exe, b"synthetic").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in [&ssh_exe, &cmd_exe] {
                fs::set_permissions(f, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        let path = std::env::join_paths([&bin]).unwrap();
        assert_eq!(
            find_program_with(Some(&path), "ssh", true),
            Some(ssh_exe.clone())
        );
        assert_eq!(find_program_with(Some(&path), "ssh", false), None);

        let abs_without_ext = bin.join("ssh");
        assert_eq!(
            find_program_with(None, abs_without_ext.to_str().unwrap(), true),
            Some(ssh_exe.clone())
        );
        assert_eq!(
            find_program_with(None, abs_without_ext.to_str().unwrap(), false),
            None
        );

        // Explicit extension is not rewritten to .exe.
        assert_eq!(find_program_with(Some(&path), "tool.cmd", true), None);
        assert_eq!(
            find_program_with(Some(&path), "ssh.exe", true),
            Some(ssh_exe)
        );
    }

    #[derive(Clone, Default)]
    struct SharedWriter {
        state: Arc<Mutex<WriterState>>,
    }

    #[derive(Default)]
    struct WriterState {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl SharedWriter {
        fn snapshot(&self) -> (String, usize) {
            let state = self.state.lock().unwrap();
            (
                String::from_utf8_lossy(&state.bytes).into_owned(),
                state.flushes,
            )
        }
    }

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.state.lock().unwrap().bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.state.lock().unwrap().flushes += 1;
            Ok(())
        }
    }

    struct ObservedBackend {
        inner: TestBackend,
        clears: usize,
        on_flush: Sender<(Vec<String>, usize)>,
        target_size: Option<Arc<Mutex<Size>>>,
    }

    impl ObservedBackend {
        fn snapshot(&self) -> Vec<String> {
            let area = *self.inner.buffer().area();
            (area.top()..area.bottom())
                .map(|y| {
                    (area.left()..area.right())
                        .map(|x| self.inner.buffer()[(x, y)].symbol())
                        .collect()
                })
                .collect()
        }
    }

    impl Backend for ObservedBackend {
        type Error = Infallible;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.inner.draw(content)
        }

        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.hide_cursor()
        }

        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.inner.show_cursor()
        }

        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            self.inner.get_cursor_position()
        }

        fn set_cursor_position<P: Into<Position>>(
            &mut self,
            position: P,
        ) -> Result<(), Self::Error> {
            self.inner.set_cursor_position(position)
        }

        fn clear(&mut self) -> Result<(), Self::Error> {
            if let Some(target_size) = &self.target_size {
                let target = *target_size.lock().unwrap();
                if self.inner.size()? != target {
                    self.inner.resize(target.width, target.height);
                }
            }
            self.inner.clear()
        }

        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
            if clear_type == ClearType::All {
                self.clears += 1;
            }
            self.inner.clear_region(clear_type)
        }

        fn append_lines(&mut self, line_count: u16) -> Result<(), Self::Error> {
            self.inner.append_lines(line_count)
        }

        fn size(&self) -> Result<Size, Self::Error> {
            self.target_size
                .as_ref()
                .map_or_else(|| self.inner.size(), |target| Ok(*target.lock().unwrap()))
        }

        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            self.inner.window_size()
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.inner.flush()?;
            let _ = self.on_flush.send((self.snapshot(), self.clears));
            Ok(())
        }
    }

    struct PanickingImageBackend {
        inner: FakeImageBackend,
        panic_path: PathBuf,
    }

    impl ImageBackend for PanickingImageBackend {
        fn font_size(&self) -> (u16, u16) {
            self.inner.font_size()
        }

        fn dimensions(&self, path: &Path) -> io::Result<(u32, u32)> {
            self.inner.dimensions(path)
        }

        fn prepare(&self, path: &Path, target: Size) -> io::Result<Box<dyn PreparedImage>> {
            assert!(path != self.panic_path, "synthetic image decode panic");
            self.inner.prepare(path, target)
        }
    }

    fn wait_draw(
        draws: &Receiver<(Vec<String>, usize)>,
        what: &str,
        mut check: impl FnMut(&[String], usize) -> bool,
    ) -> (Vec<String>, usize) {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match draws.recv_timeout(left) {
                Ok((lines, clears)) => {
                    if check(&lines, clears) {
                        return (lines, clears);
                    }
                }
                Err(err) => panic!("{what}: did not observe draw within {WAIT:?}: {err}"),
            }
        }
    }

    fn drive_photo_scenario(
        draw_rx: &Receiver<(Vec<String>, usize)>,
        to_window: &Sender<Input>,
        observed_backend: &FakeImageBackend,
        observed_deletes: &SharedWriter,
    ) {
        wait_draw(draw_rx, "chat list drawn", |lines, _| {
            lines.iter().any(|row| row.contains("Alex Example"))
        });
        to_window
            .send(Input::Terminal(TermEvent::Key(press(KeyCode::Enter))))
            .unwrap();

        let (initial_screen, _) = wait_draw(draw_rx, "initial photo drawn", |lines, _| {
            lines.iter().any(|row| row.contains('▓')) && observed_backend.prepare_calls().len() == 1
        });
        let joined = initial_screen.join("\n");
        assert!(joined.contains("[photo IMG_0001.heic"), "{joined}");
        assert!(
            joined.contains("[photo IMG_0002.heic · 14.7 MB · click to load]"),
            "{joined}"
        );
        assert!(joined.contains("[attachment missing]"), "{joined}");
        assert!(joined.contains("Here is the menu"), "{joined}");
        assert_eq!(observed_deletes.snapshot().0, "");

        // Ordinary focus lost -> focus gained with no new transmissions does 0 deletes and 0
        // re-decodes.
        to_window
            .send(Input::Terminal(TermEvent::FocusLost))
            .unwrap();
        wait_draw(draw_rx, "focus lost draw", |lines, _| {
            lines.iter().any(|row| row.contains('▓'))
        });
        to_window
            .send(Input::Terminal(TermEvent::FocusGained))
            .unwrap();
        wait_draw(
            draw_rx,
            "focus gained without unfocused transmits",
            |lines, _| lines.iter().any(|row| row.contains('▓')),
        );
        assert_eq!(observed_backend.prepare_calls().len(), 1);
        assert_eq!(observed_deletes.snapshot().0, "");

        // Resize without width change also does 0 deletes and 0 re-decodes.
        to_window
            .send(Input::Terminal(TermEvent::Resize(100, 30)))
            .unwrap();
        wait_draw(draw_rx, "same-width resize draw", |lines, _| {
            lines.iter().any(|row| row.contains('▓'))
        });
        assert_eq!(observed_backend.prepare_calls().len(), 1);
        assert_eq!(observed_deletes.snapshot().0, "");

        // Ctrl-L forces a full clear and retransmit.
        let ctrl_l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
        to_window
            .send(Input::Terminal(TermEvent::Key(ctrl_l)))
            .unwrap();
        wait_draw(draw_rx, "ctrl-l retransmit and clear", |lines, clears| {
            clears == 1
                && lines.iter().any(|row| row.contains('▓'))
                && observed_backend.prepare_calls().len() == 2
        });
        let (after_ctrl_l, ctrl_l_flushes) = observed_deletes.snapshot();
        assert_eq!(after_ctrl_l, kitty_delete_sequence(&[1], false).unwrap());
        assert!(ctrl_l_flushes >= 1);

        to_window
            .send(Input::Terminal(TermEvent::Key(ctrl_c())))
            .unwrap();
    }

    #[test]
    fn end_to_end_inline_photo_loads_draws_retransmits_and_cleans_up() {
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply("messages.history", fixture("history-photos.json"));
        let dir = tempfile::tempdir().unwrap();
        let mut opts = options(Arc::new(fake), dir.path());
        opts.previews = Some(PreviewOptions {
            converter: Arc::new(FakeConverter::new().bytes(b"synthetic preview jpeg".to_vec())),
            prefetch_max_bytes: 10 * 1024 * 1024,
        });
        let session = Arc::new(Session::open(opts));

        let backend = Arc::new(FakeImageBackend::new());
        let store = ImageStore::new(backend.clone());
        let generation = store.generation_counter();
        let mut app = App::with_images(false, true, Some(store));
        app.tz = jiff::tz::TimeZone::UTC;
        app.clock = crate::test_support::now;

        let (to_window, inputs) = mpsc::channel();
        let forwarder = {
            let session = Arc::clone(&session);
            let to_window = to_window.clone();
            thread::spawn(move || forward_session(&session, &to_window))
        };
        let image_jobs = spawn_image_worker(backend.clone(), generation, &to_window);

        let (draw_tx, draw_rx) = mpsc::channel();
        let mut delete_sink = SharedWriter::default();
        let observed_deletes = delete_sink.clone();
        let observed_backend = backend.clone();
        let driver = {
            let to_window = to_window.clone();
            thread::spawn(move || {
                drive_photo_scenario(&draw_rx, &to_window, &observed_backend, &observed_deletes);
            })
        };
        drop(to_window);

        let mut terminal = Terminal::new(ObservedBackend {
            inner: TestBackend::new(100, 30),
            clears: 0,
            on_flush: draw_tx,
            target_size: None,
        })
        .unwrap();
        let fatal = run(
            &mut terminal,
            &mut app,
            &inputs,
            &session,
            Some(&image_jobs),
            None,
            &mut WriterFrameSync(&mut delete_sink),
        )
        .unwrap();
        drop(image_jobs);
        driver.join().unwrap();
        forwarder.join().unwrap();

        assert_eq!(fatal, None);
        let (final_deletes, final_flushes) = delete_sink.snapshot();
        assert_eq!(
            final_deletes,
            kitty_delete_sequence(&[1, 2], false).unwrap()
        );
        assert!(!final_deletes.contains("d=a") && !final_deletes.contains("d=A"));
        assert!(final_flushes >= 2);
    }

    #[test]
    fn startup_wires_ui_vim_setting() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));

        let default_started = start_with_probe(
            dir.path(),
            &["--local"],
            None,
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert!(!default_started.app.vim);

        let vim_started = start_with_probe(
            dir.path(),
            &["--local"],
            Some("[ui]\nvim = true\n"),
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert!(vim_started.app.vim);
    }

    #[test]
    fn startup_with_inline_false_skips_image_probe() {
        let dir = tempfile::tempdir().unwrap();
        let probed = AtomicBool::new(false);
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));
        let started = start_with_probe(
            dir.path(),
            &["--local"],
            Some("[photos]\ninline = false\n"),
            Platform::Other,
            &find,
            &|_| {
                probed.store(true, Ordering::SeqCst);
                (Some(Arc::new(FakeImageBackend::new())), TmuxGuard::noop())
            },
        )
        .unwrap();
        assert!(!probed.load(Ordering::SeqCst));
        assert!(!started.app.images_enabled());
        assert!(started.options.previews.is_none());
    }

    #[test]
    fn startup_with_inline_true_invokes_probe_and_configures_images() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));

        let seen_inline = Mutex::new(None);
        let enabled = start_with_probe(
            dir.path(),
            &["--local"],
            None,
            Platform::Other,
            &find,
            &|inline| {
                *seen_inline.lock().unwrap() = Some(inline);
                (Some(Arc::new(FakeImageBackend::new())), TmuxGuard::noop())
            },
        )
        .unwrap();
        assert_eq!(*seen_inline.lock().unwrap(), Some(true));
        assert!(enabled.app.images_enabled());
        assert!(enabled.options.previews.is_some());

        let unsupported = start_with_probe(
            dir.path(),
            &["--local"],
            None,
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert!(!unsupported.app.images_enabled());
        assert!(unsupported.options.previews.is_none());
    }

    #[test]
    fn startup_wires_message_style_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));

        let default_start = start_with_probe(
            dir.path(),
            &["--local"],
            None,
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert_eq!(
            default_start.app.message_style,
            tapback_core::config::MessageStyle::Box
        );

        let rail_start = start_with_probe(
            dir.path(),
            &["--local"],
            Some("[ui]\nmessage_style = \"rail\"\n"),
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert_eq!(
            rail_start.app.message_style,
            tapback_core::config::MessageStyle::Rail
        );
    }

    #[test]
    fn startup_wires_ui_state_path_and_loads_persisted_state() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| (program == "imsg").then(|| PathBuf::from("/x/bin/imsg"));

        // Default startup points ui_state_path at options.state_dir/ui.toml.
        let default_start = start_with_probe(
            dir.path(),
            &["--local"],
            None,
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert_eq!(
            default_start.app.ui_state_path,
            Some(default_start.options.state_dir.join(UI_STATE_FILE))
        );

        // Pre-existing ui.toml in state_dir is loaded at startup.
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        let cli = Cli::try_parse_from(["tapback", "--local"]).unwrap();

        let empty_start = startup(
            &cli,
            &config_path,
            Some(&state_dir),
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert_eq!(
            empty_start.app.ui_state_path,
            Some(state_dir.join(UI_STATE_FILE))
        );
        assert!(!empty_start.app.known_only);

        fs::write(state_dir.join(UI_STATE_FILE), "known_only = true\n").unwrap();
        let loaded_start = startup(
            &cli,
            &config_path,
            Some(&state_dir),
            Platform::Other,
            &find,
            &|_| (None, TmuxGuard::noop()),
        )
        .unwrap();
        assert_eq!(
            loaded_start.app.ui_state_path,
            Some(loaded_start.options.state_dir.join(UI_STATE_FILE))
        );
        assert!(loaded_start.app.known_only);
    }

    #[test]
    fn probe_terminal_with_inline_false_returns_noop() {
        let (backend, guard) = probe_terminal(false);
        assert!(backend.is_none());
        drop(guard);
    }

    #[test]
    fn query_stdio_options_enables_kitty_compression_without_shm() {
        let opts = query_stdio_options();
        assert_eq!(opts.timeout_ms, QUERY_TIMEOUT_MS);
        assert!(opts.kitty_compression);
        assert!(opts.kitty_shared_memory_object.is_none());
    }

    #[test]
    fn image_worker_skips_stale_generations_and_catches_panics() {
        let panic_path = PathBuf::from("/tmp/panic.jpg");
        let ok_path = PathBuf::from("/tmp/ok.jpg");
        let backend = PanickingImageBackend {
            inner: FakeImageBackend::new(),
            panic_path: panic_path.clone(),
        };
        let generation = AtomicU64::new(2);
        let (worklist, queue) = DecodeQueue::pair();
        let (to_window, results) = mpsc::channel();

        worklist.replace(vec![
            DecodeJob {
                generation: 1,
                key: (10, 0),
                path: ok_path.clone(),
                target: Size::new(10, 5),
            },
            DecodeJob {
                generation: 2,
                key: (11, 0),
                path: panic_path,
                target: Size::new(10, 5),
            },
            DecodeJob {
                generation: 2,
                key: (12, 0),
                path: ok_path,
                target: Size::new(10, 5),
            },
        ]);
        drop(worklist);

        image_worker(&backend, &generation, &queue, &to_window);
        drop(to_window);

        let delivered: Vec<_> = results.iter().collect();
        assert_eq!(delivered.len(), 2);
        assert!(matches!(
            &delivered[0],
            Input::ImageDecoded(DecodeResult {
                generation: 2,
                key: (11, 0),
                result: Err(err),
            }) if err.to_string() == "image decoder panicked"
        ));
        assert!(matches!(
            &delivered[1],
            Input::ImageDecoded(DecodeResult {
                generation: 2,
                key: (12, 0),
                result: Ok(_),
            })
        ));
        assert_eq!(backend.inner.prepare_calls().len(), 1);

        // Exits cleanly when the receiver is already gone.
        let (worklist, queue) = DecodeQueue::pair();
        let (to_window, results) = mpsc::channel();
        drop(results);
        worklist.replace(vec![DecodeJob {
            generation: 2,
            key: (13, 0),
            path: PathBuf::from("/tmp/gone.jpg"),
            target: Size::new(4, 2),
        }]);
        drop(worklist);
        image_worker(&backend, &generation, &queue, &to_window);
    }

    struct BlockingImageBackend {
        inner: FakeImageBackend,
        block_path: PathBuf,
        entered: Mutex<Option<Sender<()>>>,
        release: Mutex<Option<Receiver<()>>>,
    }

    impl ImageBackend for BlockingImageBackend {
        fn font_size(&self) -> (u16, u16) {
            self.inner.font_size()
        }

        fn dimensions(&self, path: &Path) -> io::Result<(u32, u32)> {
            self.inner.dimensions(path)
        }

        fn prepare(&self, path: &Path, target: Size) -> io::Result<Box<dyn PreparedImage>> {
            if path == self.block_path {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(WAIT);
                }
            }
            self.inner.prepare(path, target)
        }
    }

    #[test]
    fn image_worker_prioritizes_visible_worklist_over_scrolled_past_jobs() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let backend = Arc::new(BlockingImageBackend {
            inner: FakeImageBackend::new(),
            block_path: PathBuf::from("/tmp/p6.jpg"),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let generation = Arc::new(AtomicU64::new(1));
        let (to_window, results) = mpsc::channel();
        let worklist = spawn_image_worker(backend.clone(), generation, &to_window);
        drop(to_window);

        let job = |id: i64| DecodeJob {
            generation: 1,
            key: (id, 0),
            path: PathBuf::from(format!("/tmp/p{id}.jpg")),
            target: Size::new(10, 5),
        };
        // Frame 1 queues photos 6, 5, 4; worker begins decoding 6 and blocks mid-decode.
        worklist.replace(vec![job(6), job(5), job(4)]);
        entered_rx.recv_timeout(WAIT).expect("worker started p6");

        // User scrolls quickly to photo 1 while p6 is still decoding: 5 and 4 are dropped.
        worklist.replace(vec![job(1)]);
        release_tx.send(()).unwrap();

        let first = results.recv_timeout(WAIT).expect("in-flight p6 finished");
        let second = results.recv_timeout(WAIT).expect("visible p1 decoded next");
        drop(worklist);
        assert!(matches!(
            first,
            Input::ImageDecoded(DecodeResult { key: (6, 0), .. })
        ));
        assert!(matches!(
            second,
            Input::ImageDecoded(DecodeResult { key: (1, 0), .. })
        ));
        // Dropped off-screen jobs 5 and 4 were never decoded and the worker exited cleanly.
        assert!(matches!(
            results.recv_timeout(WAIT),
            Err(RecvTimeoutError::Disconnected)
        ));
        let decoded_paths: Vec<PathBuf> = backend
            .inner
            .prepare_calls()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(
            decoded_paths,
            [PathBuf::from("/tmp/p6.jpg"), PathBuf::from("/tmp/p1.jpg")]
        );
    }

    #[test]
    fn narrowing_resize_flushes_kitty_deletes_on_same_frame() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::open(options(Arc::new(FakeImsg::new()), dir.path()));

        let backend = Arc::new(FakeImageBackend::new());
        let mut app = App::with_images(false, true, Some(ImageStore::new(backend.clone())));
        app.tz = jiff::tz::TimeZone::UTC;
        app.clock = crate::test_support::now;

        let (to_window, inputs) = mpsc::channel();
        let (worklist, job_queue) = DecodeQueue::pair();
        let (draw_tx, draw_rx) = mpsc::channel();
        let size = Arc::new(Mutex::new(Size::new(100, 30)));
        let mut delete_sink = SharedWriter::default();
        let observed_deletes = delete_sink.clone();

        let driver = {
            let size = Arc::clone(&size);
            let backend = Arc::clone(&backend);
            thread::spawn(move || {
                wait_draw(&draw_rx, "initial empty frame", |_, _| true);

                let mut att = crate::test_support::photo("resize.jpg");
                att.preview = tapback_core::session::PreviewState::Ready(PathBuf::from(
                    "/tmp/resize-photo.jpg",
                ));
                let mut msg = crate::test_support::message(10, "hi");
                msg.attachments.push(att);
                let conv = crate::test_support::conversation(1, vec![msg]);
                to_window
                    .send(Input::Session(Event::Conversation(Some(conv))))
                    .unwrap();

                let job1 = job_queue.pop_timeout(WAIT).expect("initial decode job");
                let prepared = backend.prepare(&job1.path, job1.target).unwrap();
                to_window
                    .send(Input::ImageDecoded(DecodeResult {
                        generation: job1.generation,
                        key: job1.key,
                        result: Ok(prepared),
                    }))
                    .unwrap();
                job_queue.finish_in_flight();

                wait_draw(&draw_rx, "decoded photo rendered", |lines, _| {
                    lines.iter().any(|row| row.contains('▓'))
                });
                assert_eq!(observed_deletes.snapshot().0, "");

                // Narrow without TermEvent::Resize so retransmit_images does not pre-queue deletes:
                // ensure_max_cols during draw must flush the Kitty delete on that same frame.
                *size.lock().unwrap() = Size::new(40, 30);
                to_window
                    .send(Input::Terminal(TermEvent::FocusLost))
                    .unwrap();

                let job2 = job_queue.pop_timeout(WAIT).expect("resize decode job");
                job_queue.finish_in_flight();
                assert!(job2.target.width < job1.target.width);
                assert_eq!(
                    observed_deletes.snapshot().0,
                    kitty_delete_sequence(&[1], false).unwrap()
                );

                to_window
                    .send(Input::Session(Event::Ended { fatal: None }))
                    .unwrap();
            })
        };

        let mut terminal = Terminal::new(ObservedBackend {
            inner: TestBackend::new(100, 30),
            clears: 0,
            on_flush: draw_tx,
            target_size: Some(size),
        })
        .unwrap();
        let fatal = run(
            &mut terminal,
            &mut app,
            &inputs,
            &session,
            Some(&worklist),
            None,
            &mut WriterFrameSync(&mut delete_sink),
        )
        .unwrap();
        driver.join().unwrap();
        assert_eq!(fatal, None);
    }

    /// Test-only `CrosstermBackend` wrapper with a fixed size so fullscreen `Terminal::new` and
    /// `Terminal::clear` run against `FrameBuffer` without touching a real TTY.
    struct FixedSizeCrossterm<W: Write> {
        inner: CrosstermBackend<FrameBuffer<W>>,
        size: Size,
    }

    impl<W: Write> Backend for FixedSizeCrossterm<W> {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.inner.draw(content)
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            self.inner.hide_cursor()
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            self.inner.show_cursor()
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Ok(Position::ORIGIN)
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
            self.inner.set_cursor_position(position)
        }

        fn clear(&mut self) -> io::Result<()> {
            self.inner.clear()
        }

        fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
            self.inner.clear_region(clear_type)
        }

        fn append_lines(&mut self, line_count: u16) -> io::Result<()> {
            self.inner.append_lines(line_count)
        }

        fn size(&self) -> io::Result<Size> {
            Ok(self.size)
        }

        fn window_size(&mut self) -> io::Result<WindowSize> {
            Ok(WindowSize {
                columns_rows: self.size,
                pixels: Size::new(0, 0),
            })
        }

        fn flush(&mut self) -> io::Result<()> {
            Backend::flush(&mut self.inner)
        }
    }

    impl<W: Write> FrameSync<FixedSizeCrossterm<W>> for CrosstermFrameSync {
        fn begin_frame(&mut self, backend: &mut FixedSizeCrossterm<W>) -> io::Result<()> {
            FrameSync::begin_frame(self, &mut backend.inner)
        }

        fn write_escape(
            &mut self,
            backend: &mut FixedSizeCrossterm<W>,
            seq: &str,
        ) -> io::Result<()> {
            FrameSync::write_escape(self, &mut backend.inner, seq)
        }

        fn end_frame(&mut self, backend: &mut FixedSizeCrossterm<W>) -> io::Result<()> {
            FrameSync::end_frame(self, &mut backend.inner)
        }
    }

    #[test]
    fn synchronized_frame_buffers_output_hides_cursor_and_flushes_once() {
        let (mut app, backend) = crate::test_support::app_with_images();
        app.on_session(Event::Link(tapback_core::session::LinkState::Connected));
        app.on_session(Event::Chats(vec![crate::test_support::chat(
            1,
            "Alex Example",
        )]));
        let mut att = crate::test_support::photo("sync.jpg");
        att.preview =
            tapback_core::session::PreviewState::Ready(PathBuf::from("/tmp/sync-photo.jpg"));
        let mut msg = crate::test_support::message(10, "hello");
        msg.attachments.push(att);
        app.on_session(Event::Conversation(Some(
            crate::test_support::conversation(1, vec![msg]),
        )));
        app.focus = crate::app::Focus::Compose;

        let writer = SharedWriter::default();
        let (frame_buf, mut sync) = FrameBuffer::pair(writer.clone());
        let mut terminal = Terminal::new(FixedSizeCrossterm {
            inner: CrosstermBackend::new(frame_buf),
            size: Size::new(80, 24),
        })
        .unwrap();

        // First frame draws with Compose focused: cursor is hidden before drawing, restored before
        // EndSynchronizedUpdate, and flushed exactly once.
        draw_frame(&mut terminal, &mut app, &mut sync).unwrap();
        let (first_bytes, first_flushes) = writer.snapshot();
        assert_eq!(first_flushes, 1);
        assert!(
            first_bytes.starts_with("\x1b[?2026h"),
            "missing BeginSynchronizedUpdate: {first_bytes:?}"
        );
        assert!(
            first_bytes.ends_with("\x1b[?2026l"),
            "missing EndSynchronizedUpdate: {first_bytes:?}"
        );
        let hide_pos = first_bytes.find("\x1b[?25l").expect("cursor hide");
        let show_pos = first_bytes.rfind("\x1b[?25h").expect("cursor show");
        let begin_pos = first_bytes.find("\x1b[?2026h").unwrap();
        let end_pos = first_bytes.rfind("\x1b[?2026l").unwrap();
        assert!(begin_pos < hide_pos && hide_pos < show_pos && show_pos < end_pos);

        // Decode, render so the image gets a Kitty ID, then force clear + retransmit:
        // Kitty delete + clear + diff all land inside a single `?2026h`..`?2026l` flush.
        crate::test_support::finish_decodes(&mut app, &backend);
        draw_frame(&mut terminal, &mut app, &mut sync).unwrap();
        assert_eq!(writer.snapshot().1, 2);

        app.retransmit_images();
        app.clear_screen = true;
        let offset = writer.snapshot().0.len();
        draw_frame(&mut terminal, &mut app, &mut sync).unwrap();
        let (all_bytes, flushes) = writer.snapshot();
        assert_eq!(flushes, 3);
        let frame3 = &all_bytes[offset..];
        let delete_seq = kitty_delete_sequence(&[1], false).unwrap();
        let begin3 = frame3.find("\x1b[?2026h").expect("frame3 begin");
        let hide3 = frame3.find("\x1b[?25l").expect("frame3 hide");
        let del3 = frame3.find(&delete_seq).expect("frame3 kitty delete");
        let clear3 = frame3.find("\x1b[2J").expect("frame3 clear");
        let end3 = frame3.rfind("\x1b[?2026l").expect("frame3 end");
        assert!(begin3 < hide3 && hide3 < del3 && del3 < clear3 && clear3 < end3);

        // Outside a frame (shutdown path), direct writes pass through BufWriter and flush cleanly.
        app.close_images();
        write_kitty_deletes(terminal.backend_mut(), &mut app, &mut sync).unwrap();
        Backend::flush(terminal.backend_mut()).unwrap();
        assert_eq!(writer.snapshot().1, 4);
    }

    fn drive_offscreen_decode_scenario(
        draw_rx: &Receiver<(Vec<String>, usize)>,
        job_queue: &DecodeQueue,
        to_window: &Sender<Input>,
        backend: &FakeImageBackend,
    ) {
        wait_draw(draw_rx, "initial empty frame", |_, _| true);

        // Build a chat with 6 photo messages; at height 20 only the newest message(s) fit.
        let messages: Vec<_> = (1..=6)
            .map(|id| {
                let mut att = crate::test_support::photo(&format!("p{id}.jpg"));
                att.preview = tapback_core::session::PreviewState::Ready(PathBuf::from(format!(
                    "/tmp/p{id}.jpg"
                )));
                let mut m = crate::test_support::message(id, &format!("msg {id}"));
                m.attachments.push(att);
                m
            })
            .collect();
        to_window
            .send(Input::Session(Event::Conversation(Some(
                crate::test_support::conversation(1, messages),
            ))))
            .unwrap();
        wait_draw(draw_rx, "conversation drawn", |lines, _| {
            lines.iter().any(|row| row.contains("msg 6"))
        });

        // Only visible photos are queued, ordered newest-first.
        let first_job = job_queue.pop_timeout(WAIT).expect("newest visible job");
        job_queue.finish_in_flight();
        assert_eq!(first_job.key, (6, 0));
        let mut initial_jobs = vec![first_job];
        while let Some(job) = job_queue.pop_timeout(Duration::from_millis(5)) {
            job_queue.finish_in_flight();
            initial_jobs.push(job);
        }
        assert!(
            initial_jobs.iter().all(|j| j.key.0 >= 4),
            "off-screen older photos must not be queued on open: {initial_jobs:?}"
        );
        let keys: Vec<_> = initial_jobs.iter().map(|j| j.key.0).collect();
        assert!(keys.windows(2).all(|w| w[0] >= w[1]), "{keys:?}");

        // Scroll up to the oldest messages so message 6 moves off-screen.
        for _ in 0..8 {
            to_window
                .send(Input::Terminal(TermEvent::Key(press(KeyCode::PageUp))))
                .unwrap();
        }
        wait_draw(draw_rx, "scrolled to oldest", |lines, _| {
            lines.iter().any(|row| row.contains("msg 1"))
        });
        while draw_rx.try_recv().is_ok() {}
        // Intermediate frames during the PageUp burst may queue mid-scroll photos; pick msg 1,
        // which the frame check above confirmed is on screen.
        let scrolled_job = loop {
            let job = job_queue.pop_timeout(WAIT).expect("scrolled visible job");
            job_queue.finish_in_flight();
            if job.key == (1, 0) {
                break job;
            }
        };

        // Deliver a stale-generation decode AND the now-off-screen message 6 decode:
        // neither should trigger a redraw.
        let stale = backend
            .prepare(&initial_jobs[0].path, initial_jobs[0].target)
            .unwrap();
        to_window
            .send(Input::ImageDecoded(DecodeResult {
                generation: initial_jobs[0].generation + 99,
                key: initial_jobs[0].key,
                result: Ok(stale),
            }))
            .unwrap();
        let offscreen = backend
            .prepare(&initial_jobs[0].path, initial_jobs[0].target)
            .unwrap();
        to_window
            .send(Input::ImageDecoded(DecodeResult {
                generation: initial_jobs[0].generation,
                key: initial_jobs[0].key,
                result: Ok(offscreen),
            }))
            .unwrap();
        assert_eq!(
            draw_rx.recv_timeout(Duration::from_millis(80)),
            Err(RecvTimeoutError::Timeout),
            "off-screen and stale decodes must not trigger a redraw"
        );

        // Delivering a currently visible photo DOES trigger a redraw with rendered cells.
        let visible = backend
            .prepare(&scrolled_job.path, scrolled_job.target)
            .unwrap();
        to_window
            .send(Input::ImageDecoded(DecodeResult {
                generation: scrolled_job.generation,
                key: scrolled_job.key,
                result: Ok(visible),
            }))
            .unwrap();
        wait_draw(draw_rx, "visible decoded photo drawn", |lines, _| {
            lines.iter().any(|row| row.contains('▓'))
        });

        to_window
            .send(Input::Session(Event::Ended { fatal: None }))
            .unwrap();
    }

    #[test]
    fn offscreen_and_stale_image_decodes_skip_redraw_and_visible_decodes_first() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::open(options(Arc::new(FakeImsg::new()), dir.path()));

        let backend = Arc::new(FakeImageBackend::new());
        let mut app = App::with_images(false, true, Some(ImageStore::new(backend.clone())));
        app.tz = jiff::tz::TimeZone::UTC;
        app.clock = crate::test_support::now;

        let (to_window, inputs) = mpsc::channel();
        let (worklist, job_queue) = DecodeQueue::pair();
        let (draw_tx, draw_rx) = mpsc::channel();
        let mut delete_sink = SharedWriter::default();

        let driver = {
            let backend = Arc::clone(&backend);
            thread::spawn(move || {
                drive_offscreen_decode_scenario(&draw_rx, &job_queue, &to_window, &backend);
            })
        };

        let mut terminal = Terminal::new(ObservedBackend {
            inner: TestBackend::new(100, 20),
            clears: 0,
            on_flush: draw_tx,
            target_size: None,
        })
        .unwrap();
        let fatal = run(
            &mut terminal,
            &mut app,
            &inputs,
            &session,
            Some(&worklist),
            None,
            &mut WriterFrameSync(&mut delete_sink),
        )
        .unwrap();
        driver.join().unwrap();
        assert_eq!(fatal, None);
    }

    fn drive_unfocused_retransmit_scenario(
        draw_rx: &Receiver<(Vec<String>, usize)>,
        to_window: &Sender<Input>,
        observed_backend: &FakeImageBackend,
        observed_deletes: &SharedWriter,
    ) {
        wait_draw(draw_rx, "initial empty frame", |_, _| true);

        let make_msg = |id: i64, name: &str| {
            let mut att = crate::test_support::photo(name);
            att.preview =
                tapback_core::session::PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
            let mut msg = crate::test_support::message(id, name);
            msg.attachments.push(att);
            msg
        };
        let msg1 = make_msg(10, "first.jpg");
        to_window
            .send(Input::Session(Event::Conversation(Some(
                crate::test_support::conversation(1, vec![msg1.clone()]),
            ))))
            .unwrap();
        wait_draw(draw_rx, "first photo rendered while focused", |lines, _| {
            lines.iter().any(|row| row.contains('▓')) && observed_backend.prepare_calls().len() == 1
        });
        assert_eq!(observed_deletes.snapshot().0, "");

        // Lose focus, then a second photo arrives and transmits while unfocused.
        to_window
            .send(Input::Terminal(TermEvent::FocusLost))
            .unwrap();
        wait_draw(draw_rx, "focus lost", |_, _| true);

        let msg2 = make_msg(11, "second.jpg");
        to_window
            .send(Input::Session(Event::Conversation(Some(
                crate::test_support::conversation(1, vec![msg1, msg2]),
            ))))
            .unwrap();
        wait_draw(
            draw_rx,
            "second photo rendered while unfocused",
            |lines, _| {
                lines.iter().filter(|row| row.contains('▓')).count() == 12
                    && observed_backend.prepare_calls().len() == 2
            },
        );
        assert_eq!(observed_deletes.snapshot().0, "");

        // Regaining focus retransmits ONLY photo 2 (id 2), leaving photo 1 (id 1) untouched.
        to_window
            .send(Input::Terminal(TermEvent::FocusGained))
            .unwrap();
        wait_draw(draw_rx, "only unfocused photo retransmitted", |lines, _| {
            lines.iter().filter(|row| row.contains('▓')).count() == 12
                && observed_backend.prepare_calls().len() == 3
        });
        assert_eq!(
            observed_deletes.snapshot().0,
            kitty_delete_sequence(&[2], false).unwrap()
        );
        assert_eq!(
            observed_backend.prepare_calls()[2].0,
            PathBuf::from("/tmp/second.jpg")
        );

        to_window
            .send(Input::Session(Event::Ended { fatal: None }))
            .unwrap();
    }

    #[test]
    fn end_to_end_focus_gain_retransmits_only_unfocused_photo() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::open(options(Arc::new(FakeImsg::new()), dir.path()));

        let backend = Arc::new(FakeImageBackend::new());
        let store = ImageStore::new(backend.clone());
        let generation = store.generation_counter();
        let mut app = App::with_images(false, true, Some(store));
        app.tz = jiff::tz::TimeZone::UTC;
        app.clock = crate::test_support::now;

        let (to_window, inputs) = mpsc::channel();
        let image_jobs = spawn_image_worker(backend.clone(), generation, &to_window);
        let (draw_tx, draw_rx) = mpsc::channel();
        let mut delete_sink = SharedWriter::default();
        let observed_deletes = delete_sink.clone();
        let observed_backend = backend.clone();

        let driver = {
            let to_window = to_window.clone();
            thread::spawn(move || {
                drive_unfocused_retransmit_scenario(
                    &draw_rx,
                    &to_window,
                    &observed_backend,
                    &observed_deletes,
                );
            })
        };
        drop(to_window);

        let mut terminal = Terminal::new(ObservedBackend {
            inner: TestBackend::new(100, 30),
            clears: 0,
            on_flush: draw_tx,
            target_size: None,
        })
        .unwrap();
        let fatal = run(
            &mut terminal,
            &mut app,
            &inputs,
            &session,
            Some(&image_jobs),
            None,
            &mut WriterFrameSync(&mut delete_sink),
        )
        .unwrap();
        drop(image_jobs);
        driver.join().unwrap();
        assert_eq!(fatal, None);
    }

    #[test]
    fn unified_search_debounce_fires_in_window_loop_and_renders_results() {
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply("messages.history", fixture("history-direct.json"))
            .reply("messages.search", fixture("search-messages.json"));
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(Session::open(options(Arc::new(fake), dir.path())));
        let mut app = app();
        let mut step = 0;
        let (fatal, mut terminal) = drive(&session, &mut app, move |event| match (step, event) {
            (0, Event::Chats(_)) => {
                step = 1;
                vec![
                    press(KeyCode::Char('/')),
                    press(KeyCode::Char('d')),
                    press(KeyCode::Char('i')),
                    press(KeyCode::Char('n')),
                    press(KeyCode::Char('n')),
                    press(KeyCode::Char('e')),
                    press(KeyCode::Char('r')),
                ]
            }
            (1, Event::SearchResults { results, .. }) if !results.is_empty() => {
                step = 2;
                vec![ctrl_c()]
            }
            _ => Vec::new(),
        });
        assert_eq!(fatal, None);
        terminal.draw(|frame| ui::render(&mut app, frame)).unwrap();
        let text = screen(&terminal).join("\n");
        assert!(text.contains(" Search "), "{text}");
        assert!(text.contains("MESSAGES"), "{text}");
        assert_ne!(app.search.results.len(), 0);
    }

    #[test]
    fn window_prefetches_visible_neighbor_after_startup_open_for_instant_switch() {
        let fake = FakeImsg::new()
            .reply("status", fixture("status-ready.json"))
            .reply("watch.subscribe", json!({"subscription": 1}))
            .reply("chats.list", fixture("chats.json"))
            .reply_once("messages.history", fixture("history-direct.json"))
            .reply("messages.history", fixture("history-group.json"));
        let dir = tempfile::tempdir().unwrap();
        let session = Arc::new(Session::open(options(Arc::new(fake.clone()), dir.path())));
        let mut app = app();
        let mut step = 0;
        let observer = fake.clone();
        let (fatal, mut terminal) =
            drive(&session, &mut app, move |event| match (step, event) {
                (0, Event::Conversation(Some(view)))
                    if view.chat_id == 1 && !view.messages.is_empty() =>
                {
                    let deadline = Instant::now() + WAIT;
                    while !observer.requests().iter().any(|req| {
                        req["method"] == "messages.history" && req["params"]["chat_id"] == 2
                    }) {
                        assert!(
                            Instant::now() < deadline,
                            "background prefetch for chat 2 did not start within {WAIT:?}"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    step = 1;
                    vec![press(KeyCode::Down)]
                }
                (1, Event::Conversation(Some(view)))
                    if view.chat_id == 2 && !view.messages.is_empty() =>
                {
                    step = 2;
                    vec![ctrl_c()]
                }
                _ => Vec::new(),
            });
        assert_eq!(fatal, None);
        assert_eq!(app.conversation.as_ref().map(|c| c.chat_id), Some(2));

        terminal.draw(|frame| ui::render(&mut app, frame)).unwrap();
        let whole = screen(&terminal).join("\n");
        assert!(whole.contains("Weekend plans"), "{whole}");
        assert!(whole.contains("Bringing snacks"), "{whole}");

        let history_chat_ids: Vec<i64> = fake
            .requests()
            .into_iter()
            .filter(|req| req["method"] == "messages.history")
            .filter_map(|req| req["params"]["chat_id"].as_i64())
            .collect();
        assert_eq!(history_chat_ids.first(), Some(&1), "{history_chat_ids:?}");
        assert_eq!(
            history_chat_ids.iter().filter(|&&id| id == 1).count(),
            1,
            "{history_chat_ids:?}"
        );
        assert_eq!(
            history_chat_ids.iter().filter(|&&id| id == 2).count(),
            1,
            "{history_chat_ids:?}"
        );
    }

    #[test]
    fn clipboard_worker_reads_and_stages_off_ui_thread() {
        use std::collections::VecDeque;

        use crate::clipboard::ClipboardImage;

        struct FakeClipboard {
            results: Mutex<VecDeque<Result<ClipboardImage, ClipboardError>>>,
        }

        impl ClipboardReader for FakeClipboard {
            fn read_image(&self) -> Result<ClipboardImage, ClipboardError> {
                self.results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Err(ClipboardError::Empty))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let expected_clipboard_dir = std::fs::canonicalize(dir.path()).unwrap().join("clipboard");
        let reader = Arc::new(FakeClipboard {
            results: Mutex::new(VecDeque::from([
                Ok(ClipboardImage {
                    bytes: b"\x89PNG\r\n\x1a\nsynthetic".to_vec(),
                    ext: "png",
                }),
                Err(ClipboardError::Empty),
            ])),
        });
        let (tx, rx) = mpsc::channel();
        let worker = ClipboardWorker::spawn(reader, dir.path().to_path_buf(), &tx);

        worker.request(ComposeTarget::Chat(1));
        match rx.recv_timeout(WAIT).unwrap() {
            Input::ClipboardRead {
                target: ComposeTarget::Chat(1),
                result: Ok(staged),
            } => {
                assert!(staged.path.starts_with(&expected_clipboard_dir));
                assert_eq!(staged.bytes, 17);
            }
            _ => panic!("expected Ok clipboard read for chat 1"),
        }

        let direct_target = ComposeTarget::Direct("+15555550199".to_owned());
        worker.request(direct_target.clone());
        match rx.recv_timeout(WAIT).unwrap() {
            Input::ClipboardRead {
                target,
                result: Err(ClipboardError::Empty),
            } if target == direct_target => {}
            _ => panic!("expected Empty clipboard read for direct chat"),
        }
    }
}
