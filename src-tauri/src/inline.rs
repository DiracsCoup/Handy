//! Per-recording inline output. Only the field worker touches UI Automation.
//! The engine never waits for a slow editor. Stop is a barrier, not a preview.
use crate::settings::AppSettings;
use std::sync::mpsc::{self, Sender};

#[cfg(windows)]
mod field;

enum Message {
    Draft(String),
    Finish(String, Sender<Result<bool, String>>),
    Cancel,
}

#[derive(Clone)]
pub(crate) struct Preview(Sender<Message>);

impl Preview {
    pub fn update(&self, text: &str) {
        if !text.is_empty() {
            let _ = self.0.send(Message::Draft(text.to_owned()));
        }
    }
}

pub(crate) struct Session(Preview);

impl Session {
    #[cfg(not(windows))]
    pub fn start(_: &AppSettings) -> Option<Self> {
        None
    }

    #[cfg(windows)]
    pub fn start(settings: &AppSettings) -> Option<Self> {
        use crate::settings::{OverlayStyle, PasteMethod};
        if settings.overlay_style != OverlayStyle::Inline
            || matches!(
                settings.paste_method,
                PasteMethod::None | PasteMethod::ExternalScript
            )
        {
            return None;
        }
        let window = field::foreground();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("inline-text".into())
            .spawn(move || {
                field::run(window, rx);
            })
            .ok()?;
        Some(Self(Preview(tx)))
    }

    pub fn preview(&self) -> Preview {
        self.0.clone()
    }

    /// False means no draft was inserted and ordinary paste should run.
    pub fn finish(self, text: &str) -> Result<bool, String> {
        let (tx, rx) = mpsc::channel();
        let _ = self.0 .0.send(Message::Finish(text.to_owned(), tx));
        rx.recv()
            .map_err(|_| "Inline field worker stopped".to_owned())?
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Also handles empty transcripts, explicit cancellation and failed starts.
        let _ = self.0 .0.send(Message::Cancel);
    }
}

/// Replace only the changed suffix. Byte offsets must be character boundaries.
fn change<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str) {
    let shared: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    (&old[shared..], &new[shared..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_revises_the_draft_and_keeps_the_last_word() {
        assert_eq!(change("I like tea", "I like trains."), ("ea", "rains."));
        assert_eq!(change("hello", "hello there."), ("", " there."));
        assert_eq!(change("hello", "hello"), ("", ""));
        assert_eq!(change("café ☕", "café!"), (" ☕", "!"));
        assert_eq!(change("extra", ""), ("extra", ""));
    }

    #[test]
    fn finish_waits_for_the_worker_and_late_callbacks_are_isolated() {
        let (tx, rx) = mpsc::channel();
        let session = Session(Preview(tx));
        let preview = session.preview();
        preview.update("first");
        let worker = std::thread::spawn(move || {
            assert!(matches!(rx.recv(), Ok(Message::Draft(s)) if s == "first"));
            let Message::Finish(s, reply) = rx.recv().unwrap() else {
                panic!()
            };
            assert_eq!(s, "first and last");
            reply.send(Ok(true)).unwrap();
        });
        assert!(session.finish("first and last").unwrap());
        worker.join().unwrap();
        preview.update("stale");
    }
}
