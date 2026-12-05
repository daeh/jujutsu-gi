//! The system clipboard, behind a trait so tests never touch the host's.

use anyhow::{Context, Result};

pub(crate) trait Clipboard {
    fn copy(&mut self, text: &str) -> Result<()>;
}

/// The macOS pasteboard, in process through `arboard`. A handle is opened per
/// copy: copies are rare, and nothing has to stay alive between them.
pub(crate) struct ArboardClipboard;

impl Clipboard for ArboardClipboard {
    fn copy(&mut self, text: &str) -> Result<()> {
        arboard::Clipboard::new()
            .context("could not open the clipboard")?
            .set_text(text)
            .context("could not write to the clipboard")
    }
}

/// Records every copy; the record is shared, so a test keeps reading it after
/// the App that owns the clipboard has been wrapped.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecordingClipboard {
    copied: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(test)]
impl RecordingClipboard {
    pub(crate) fn copied(&self) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        self.copied.clone()
    }
}

#[cfg(test)]
impl Clipboard for RecordingClipboard {
    fn copy(&mut self, text: &str) -> Result<()> {
        self.copied.lock().unwrap().push(text.to_string());
        Ok(())
    }
}

/// Refuses every copy, as a pasteboard that cannot be opened does.
#[cfg(test)]
pub(crate) struct FailingClipboard;

#[cfg(test)]
impl Clipboard for FailingClipboard {
    fn copy(&mut self, _text: &str) -> Result<()> {
        Err(anyhow::anyhow!("pasteboard unavailable")).context("could not open the clipboard")
    }
}
