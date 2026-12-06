//! The toast queue: short notices in the top-right corner of the main area
//! for new mail to the human and for urgent mail. `App::on_event` pushes a
//! toast for each such message, `tui::run` expires them once per loop with
//! the instant it read, `layout` places the ones still shown and `view` draws
//! them. A click on a toast selects its message. Nothing here reads the
//! clock, so tests pass fixed instants.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long a toast stays on screen.
pub const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// The most toasts shown at once. A new toast past this pushes out the
/// oldest.
pub const MAX_TOASTS: usize = 3;

/// One notice about a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// The channel the message is in.
    pub channel: String,
    /// The message a click on the toast selects.
    pub message_id: i64,
    /// The text after the glyph: the sender's short name and the subject.
    pub text: String,
    /// Whether the message is urgent: a red border and the urgent glyph.
    pub urgent: bool,
    /// When the toast goes away.
    expires: Instant,
}

/// The toasts on screen, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Toasts {
    /// The toasts, newest first, at most `MAX_TOASTS`.
    items: VecDeque<Toast>,
}

impl Toasts {
    /// Shows a toast for message `message_id` in `channel` from `now` for
    /// `TOAST_LIFETIME`, on top of the others. The oldest goes when there are
    /// more than `MAX_TOASTS`.
    pub fn push(
        &mut self,
        channel: &str,
        message_id: i64,
        text: String,
        urgent: bool,
        now: Instant,
    ) {
        self.items.push_front(Toast {
            channel: channel.to_string(),
            message_id,
            text,
            urgent,
            expires: now + TOAST_LIFETIME,
        });
        self.items.truncate(MAX_TOASTS);
    }

    /// Removes the toasts whose time is up at `now`.
    pub fn expire(&mut self, now: Instant) {
        self.items.retain(|t| t.expires > now);
    }

    /// The toasts, newest first.
    pub fn iter(&self) -> impl Iterator<Item = &Toast> {
        self.items.iter()
    }

    /// The toast at `idx`, newest first.
    pub fn get(&self, idx: usize) -> Option<&Toast> {
        self.items.get(idx)
    }

    /// How many toasts are shown.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether no toast is shown.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Tests for toast expiry and the stack limit, with fixed instants.
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{MAX_TOASTS, Toasts};

    /// Case: a toast is shown just before four seconds and gone at four.
    /// Fixture: one toast pushed at a fixed instant.
    #[test]
    fn toast_should_expire_after_four_seconds() {
        let start = Instant::now();
        let mut toasts = Toasts::default();
        toasts.push("repo", 1, "a: hi".into(), false, start);

        toasts.expire(start + Duration::from_millis(3999));
        assert_eq!(toasts.len(), 1);

        toasts.expire(start + Duration::from_secs(4));
        assert!(toasts.is_empty());
    }

    /// Case: a fourth toast pushes out the oldest and the newest is first.
    /// Fixture: four toasts for messages 1 to 4.
    #[test]
    fn queue_should_keep_three_newest_first() {
        let now = Instant::now();
        let mut toasts = Toasts::default();
        for id in 1..=4 {
            toasts.push("repo", id, format!("#{id}"), false, now);
        }
        let ids: Vec<i64> = toasts.iter().map(|t| t.message_id).collect();
        assert_eq!(ids, [4, 3, 2]);
        assert_eq!(toasts.len(), MAX_TOASTS);
    }

    /// Case: an urgent toast keeps its flag and the others do not get it.
    /// Fixture: one urgent and one normal toast.
    #[test]
    fn urgent_toast_should_keep_its_flag() {
        let now = Instant::now();
        let mut toasts = Toasts::default();
        toasts.push("repo", 1, "a".into(), true, now);
        toasts.push("repo", 2, "b".into(), false, now);
        let flags: Vec<bool> = toasts.iter().map(|t| t.urgent).collect();
        assert_eq!(flags, [false, true]);
    }
}
