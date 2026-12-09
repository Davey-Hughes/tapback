//! What tests share: a scripted stand-in for imsg and the synthetic fixtures.

pub mod fake_imsg;

pub use fake_imsg::{FakeImsg, fixture};
