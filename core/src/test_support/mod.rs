//! What tests share: a scripted stand-in for imsg, openers that start no viewer, and the synthetic
//! fixtures.

pub mod converter;
pub mod fake_imsg;
pub mod opener;
pub mod stager;

pub use converter::FakeConverter;
pub use fake_imsg::{FakeImsg, fixture};
pub use opener::{NoOpener, RecordingOpener};
pub use stager::FakeFileStager;
