//! tapback, a terminal iMessage client, on the Mac or over SSH.
//!
//! For now it draws a placeholder screen and quits on `q` or Ctrl-C.

mod app;

use std::io;

fn main() -> io::Result<()> {
    ratatui::run(|terminal| app::App::default().run(terminal))
}
