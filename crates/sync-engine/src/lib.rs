//! Durable, platform-independent Google Drive sync for imported recordings.
mod drive;
mod engine;
mod model;
mod queue;

pub use drive::{Coordinator, DriveAuth, DriveClient};
pub use engine::{DeletionProof, Engine, Report};
pub use model::{Layout, Recording};
pub use queue::Queue;

/// Extension point for transcription of a verified upload.
pub trait TranscriptionProvider {
    fn transcribe(&self, recording: &Recording, drive_file_id: &str) -> anyhow::Result<()>;
}

pub(crate) type Result<T> = anyhow::Result<T>;

#[cfg(test)]
mod integration_tests;
