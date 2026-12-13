//! Everything in tapback except drawing: the config, the imsg link, the session and the model.
//! It holds no terminal types, so another front end can use it; the terminal one is the
//! `tapback` crate.

pub mod attach;
pub mod cache;
pub mod config;
pub mod dirs;
pub mod imsg;
pub mod log;
pub mod preview;
pub mod session;
pub mod stage;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
