//! The application: what it draws and which keys it answers.

use std::io;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout};
use ratatui::widgets::{Block, Paragraph};
use ratatui::{DefaultTerminal, Frame};

/// The program's state. For now it only knows whether to quit.
#[derive(Debug, Default)]
pub struct App {
    quit: bool,
}

impl App {
    /// Draws, then waits for an event, until a quit key arrives.
    ///
    /// # Errors
    ///
    /// Returns the terminal's error when drawing or reading an event fails.
    pub fn run(mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.should_quit() {
            terminal.draw(|frame| self.render(frame))?;
            self.handle_event(&event::read()?);
        }
        Ok(())
    }

    /// Quits on a press of `q`, or of Ctrl-C, which raw mode delivers as a key rather than as
    /// SIGINT. Only presses count: crossterm also reports releases and repeats, on Windows always
    /// and elsewhere once a program turns on the kitty keyboard protocol's event types.
    pub fn handle_event(&mut self, event: &Event) {
        let Event::Key(key) = event else { return };
        if key.kind != KeyEventKind::Press {
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            _ => {}
        }
    }

    #[must_use]
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    /// Draws a bordered screen titled with the program's name, with the quit hint in the middle.
    #[expect(
        clippy::unused_self,
        reason = "the screen draws nothing from the state yet"
    )]
    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let block = Block::bordered().title(" tapback ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [middle] = Layout::vertical([Constraint::Length(1)])
            .flex(Flex::Center)
            .areas(inner);
        frame.render_widget(Paragraph::new("q to quit").centered(), middle);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    use super::App;

    fn key(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    }

    fn press(code: KeyCode) -> Event {
        key(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn text(buffer: &Buffer) -> String {
        buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect()
    }

    #[test]
    fn q_quits() {
        let mut app = App::default();
        app.handle_event(&press(KeyCode::Char('q')));
        assert!(app.should_quit());
    }

    #[test]
    fn ctrl_c_quits() {
        let mut app = App::default();
        app.handle_event(&key(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        ));
        assert!(app.should_quit());
    }

    #[test]
    fn other_keys_do_not_quit() {
        for code in [
            KeyCode::Char('x'),
            KeyCode::Char('Q'),
            KeyCode::Char('c'),
            KeyCode::Esc,
        ] {
            let mut app = App::default();
            app.handle_event(&press(code));
            assert!(!app.should_quit(), "{code:?} quit");
        }
    }

    #[test]
    fn key_release_does_not_quit() {
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            let mut app = App::default();
            app.handle_event(&key(KeyCode::Char('q'), KeyModifiers::NONE, kind));
            assert!(!app.should_quit(), "{kind:?} quit");
        }
    }

    #[test]
    fn renders_name_and_quit_hint() {
        let mut terminal = Terminal::new(TestBackend::new(40, 5)).unwrap();
        terminal.draw(|frame| App::default().render(frame)).unwrap();
        let screen = text(terminal.backend().buffer());
        assert!(screen.contains("tapback"), "{screen:?}");
        assert!(screen.contains("q to quit"), "{screen:?}");
    }

    #[test]
    fn renders_in_a_1x1_terminal() {
        let mut terminal = Terminal::new(TestBackend::new(1, 1)).unwrap();
        terminal.draw(|frame| App::default().render(frame)).unwrap();
    }
}
