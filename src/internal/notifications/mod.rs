use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Severity levels for notifications
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationLevel {
    Info,
    Warning,
    Error,
}

impl NotificationLevel {
    pub fn label(&self) -> &'static str {
        match self {
            NotificationLevel::Info => "INFO",
            NotificationLevel::Warning => "WARN",
            NotificationLevel::Error => "ERROR",
        }
    }
}

/// A single notification message
#[derive(Debug, Clone)]
pub struct Notification {
    /// Which notification this is, for as long as it lives: a toast is put
    /// away by it, not by its place in the stack, which changes as others
    /// come and go.
    pub id: u64,
    pub level: NotificationLevel,
    pub message: String,
    pub created_at: Instant,
    pub duration: Duration,
}

impl Notification {
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= self.duration
    }

    /// Progress from 0.0 (just appeared) to 1.0 (about to expire)
    pub fn progress(&self) -> f32 {
        let elapsed = self.created_at.elapsed().as_secs_f32();
        let total = self.duration.as_secs_f32();
        (elapsed / total).min(1.0)
    }
}

/// Non-modal notification system for displaying messages to the user
pub struct NotificationSystem {
    /// Active notifications (newest first)
    active: Vec<Notification>,
    /// History of all notifications (for log panel)
    history: Vec<Notification>,
    /// Maximum number of visible notifications
    max_visible: usize,
    /// Keys for which a one-shot notification has already been emitted.
    once_keys: HashSet<String>,
    /// The id the next notification gets.
    next_id: u64,
}

impl NotificationSystem {
    pub fn new() -> Self {
        Self {
            active: Vec::new(),
            history: Vec::new(),
            max_visible: 5,
            once_keys: HashSet::new(),
            next_id: 0,
        }
    }

    /// Push a notification, shown as long as its severity asks — longer for
    /// a message that takes longer to read (see [`reading_time`]).
    pub fn notify(&mut self, level: NotificationLevel, message: impl Into<String>) {
        let message = message.into();
        let by_level = match level {
            NotificationLevel::Info => Duration::from_secs(3),
            NotificationLevel::Warning => Duration::from_secs(5),
            NotificationLevel::Error => Duration::from_secs(8),
        };

        self.next_id += 1;
        let notification = Notification {
            id: self.next_id,
            level,
            duration: by_level.max(reading_time(&message)),
            message,
            created_at: Instant::now(),
        };

        log::log!(
            match level {
                NotificationLevel::Info => log::Level::Info,
                NotificationLevel::Warning => log::Level::Warn,
                NotificationLevel::Error => log::Level::Error,
            },
            "[Notification] {}",
            notification.message
        );

        self.history.push(notification.clone());
        if self.history.len() > 1000 {
            self.history.drain(..self.history.len() - 1000);
        }
        self.active.insert(0, notification);
    }

    pub fn info(&mut self, message: impl Into<String>) {
        self.notify(NotificationLevel::Info, message);
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.notify(NotificationLevel::Warning, message);
    }

    pub fn error(&mut self, message: impl Into<String>) {
        self.notify(NotificationLevel::Error, message);
    }

    /// A warning, unless the same words are still up: what is said again
    /// and again while it is being read — a button pressed over and over —
    /// must not fill the notices and push the others out. Returns whether
    /// it was said.
    pub fn warn_unless_up(&mut self, message: impl Into<String>) -> bool {
        let message = message.into();
        if self.active.iter().any(|n| n.message == message) {
            return false;
        }
        self.warn(message);
        true
    }

    /// Emit a notification at most once per unique `key` for the lifetime of the
    /// system. Returns true if the notification was emitted (first time for the
    /// key), false if it was deduplicated.
    pub fn notify_once(
        &mut self,
        key: impl Into<String>,
        level: NotificationLevel,
        message: impl Into<String>,
    ) -> bool {
        if self.once_keys.insert(key.into()) {
            self.notify(level, message);
            true
        } else {
            false
        }
    }

    /// Forget `notify_once` keys beginning with `prefix`, so the same condition
    /// can report again.
    ///
    /// Used when the underlying cause may have been resolved — a shader
    /// hot-reload lifts GPU quarantines, and a deck that fails again afterwards
    /// is new information the performer needs.
    pub fn clear_once_key_prefix(&mut self, prefix: &str) -> bool {
        let previous_len = self.once_keys.len();
        self.once_keys.retain(|k| !k.starts_with(prefix));
        self.once_keys.len() != previous_len
    }

    /// Remove expired notifications
    pub fn update(&mut self) {
        self.active.retain(|n| !n.is_expired());
    }

    /// Get active notifications (up to `max_visible`)
    pub fn visible(&self) -> &[Notification] {
        let end = self.active.len().min(self.max_visible);
        &self.active[..end]
    }

    /// Every notification given, oldest first — the last thousand.
    pub fn history(&self) -> &[Notification] {
        &self.history
    }

    /// Put away the notification `id`, if it is still up.
    pub fn dismiss(&mut self, id: u64) {
        self.active.retain(|n| n.id != id);
    }
}

impl Default for NotificationSystem {
    fn default() -> Self {
        Self::new()
    }
}

/// Characters a second a toast is read at, glanced at from the show.
const READ_CHARS_PER_SEC: f32 = 20.0;

/// The longest a toast stays up on its length alone.
const LONGEST: Duration = Duration::from_secs(20);

/// How long `message` takes to read. A notice of what happened and what to
/// do about it runs to a few lines, which three seconds never gave anyone
/// time for.
fn reading_time(message: &str) -> Duration {
    #[allow(clippy::cast_precision_loss)]
    let secs = message.chars().count() as f32 / READ_CHARS_PER_SEC;
    Duration::from_secs_f32(secs).min(LONGEST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_system_new_empty() {
        let ns = NotificationSystem::new();
        assert!(ns.visible().is_empty());
    }

    #[test]
    fn notification_system_notify_adds() {
        let mut ns = NotificationSystem::new();
        ns.notify(NotificationLevel::Info, "Test");
        assert_eq!(ns.visible().len(), 1);
        assert_eq!(ns.visible()[0].message, "Test");
    }

    #[test]
    fn notification_system_info_warn_error() {
        let mut ns = NotificationSystem::new();
        ns.info("Info");
        ns.warn("Warning");
        ns.error("Error");
        assert_eq!(ns.visible().len(), 3);
    }

    /// The same warning is not said again while it is still up — and is,
    /// once it has gone; other words are their own.
    #[test]
    fn a_warning_still_up_is_not_said_again() {
        let mut ns = NotificationSystem::new();
        assert!(ns.warn_unless_up("kept"));
        for _ in 0..6 {
            assert!(!ns.warn_unless_up("kept"));
        }
        assert_eq!(ns.visible().len(), 1);
        assert!(ns.warn_unless_up("another"));
        assert_eq!(ns.visible().len(), 2);
        let ids: Vec<u64> = ns.visible().iter().map(|n| n.id).collect();
        for id in ids {
            ns.dismiss(id);
        }
        assert!(ns.warn_unless_up("kept"), "gone, it is said again");
    }

    #[test]
    fn notify_once_dedups_by_key() {
        let mut ns = NotificationSystem::new();
        assert!(ns.notify_once("k1", NotificationLevel::Warning, "first"));
        assert!(!ns.notify_once("k1", NotificationLevel::Warning, "second"));
        // Only the first emission is recorded.
        assert_eq!(ns.visible().len(), 1);
        assert_eq!(ns.visible()[0].message, "first");
        // A different key still emits.
        assert!(ns.notify_once("k2", NotificationLevel::Warning, "other"));
        assert_eq!(ns.visible().len(), 2);
    }

    #[test]
    fn clearing_a_fallback_lifecycle_allows_a_recovery_to_rearm_it() {
        let mut ns = NotificationSystem::new();
        assert!(ns.notify_once(
            "presentation_fallback:out:reason",
            NotificationLevel::Warning,
            "fallback"
        ));
        assert!(ns.clear_once_key_prefix("presentation_fallback:out:"));
        assert!(!ns.clear_once_key_prefix("presentation_fallback:out:"));
        assert!(ns.notify_once(
            "presentation_fallback:out:reason",
            NotificationLevel::Warning,
            "fallback again"
        ));
    }

    #[test]
    fn notification_system_dismiss() {
        let mut ns = NotificationSystem::new();
        ns.info("A");
        ns.info("B");
        ns.info("C");
        assert_eq!(ns.visible().len(), 3);
        let b = ns.visible()[1].id;
        ns.dismiss(b);
        let left: Vec<&str> = ns.visible().iter().map(|n| n.message.as_str()).collect();
        assert_eq!(left, ["C", "A"], "B, by its id");
        ns.info("D");
        ns.dismiss(b);
        assert_eq!(ns.visible().len(), 3, "an id put away once is gone, not reused");
    }

    #[test]
    fn notification_system_dismiss_out_of_bounds() {
        let mut ns = NotificationSystem::new();
        ns.info("A");
        ns.dismiss(10);
        assert_eq!(ns.visible().len(), 1, "no such id: nothing put away");
    }

    #[test]
    fn notification_system_max_visible() {
        let mut ns = NotificationSystem::new();
        for i in 0..10 {
            ns.info(format!("Msg {i}"));
        }
        assert!(ns.visible().len() <= 5);
    }

    #[test]
    fn notification_newest_first() {
        let mut ns = NotificationSystem::new();
        ns.info("First");
        ns.info("Second");
        assert_eq!(ns.visible()[0].message, "Second");
    }

    #[test]
    fn notification_progress() {
        let n = Notification {
            id: 1,
            level: NotificationLevel::Info,
            message: "Test".into(),
            created_at: Instant::now(),
            duration: Duration::from_secs(10),
        };
        let p = n.progress();
        assert!((0.0..=1.0).contains(&p));
        assert!(p < 0.1);
    }

    #[test]
    fn notification_is_expired() {
        let n = Notification {
            id: 1,
            level: NotificationLevel::Info,
            message: "Test".into(),
            created_at: Instant::now()
                .checked_sub(Duration::from_secs(100))
                .unwrap(),
            duration: Duration::from_secs(3),
        };
        assert!(n.is_expired());
    }

    #[test]
    fn notification_not_expired() {
        let n = Notification {
            id: 1,
            level: NotificationLevel::Info,
            message: "Test".into(),
            created_at: Instant::now(),
            duration: Duration::from_secs(100),
        };
        assert!(!n.is_expired());
    }

    #[test]
    fn notification_update_removes_expired() {
        let mut ns = NotificationSystem::new();
        ns.notify(NotificationLevel::Info, "Fresh");
        let _expired = Notification {
            id: 1,
            level: NotificationLevel::Error,
            message: "Old".into(),
            created_at: Instant::now()
                .checked_sub(Duration::from_secs(100))
                .unwrap(),
            duration: Duration::from_secs(1),
        };
        ns.update();
        assert_eq!(ns.visible().len(), 1);
        assert_eq!(ns.visible()[0].message, "Fresh");
    }

    #[test]
    fn notification_level_label() {
        assert_eq!(NotificationLevel::Info.label(), "INFO");
        assert_eq!(NotificationLevel::Warning.label(), "WARN");
        assert_eq!(NotificationLevel::Error.label(), "ERROR");
    }

    #[test]
    fn notification_system_default() {
        let ns = NotificationSystem::default();
        assert!(ns.visible().is_empty());
    }

    #[test]
    fn notification_durations_by_level() {
        let mut ns = NotificationSystem::new();
        ns.info("i");
        assert_eq!(ns.visible()[0].duration, Duration::from_secs(3));

        let mut ns2 = NotificationSystem::new();
        ns2.warn("w");
        assert_eq!(ns2.visible()[0].duration, Duration::from_secs(5));

        let mut ns3 = NotificationSystem::new();
        ns3.error("e");
        assert_eq!(ns3.visible()[0].duration, Duration::from_secs(8));
    }

    /// A long notice stays up long enough to read, but not for ever.
    #[test]
    fn a_long_notice_stays_up_long_enough_to_read() {
        let mut ns = NotificationSystem::new();
        ns.info("x".repeat(300));
        assert_eq!(ns.visible()[0].duration, Duration::from_secs(15));
        ns.error("x".repeat(1000));
        assert_eq!(ns.visible()[0].duration, Duration::from_secs(20), "at most");
        ns.warn("x".repeat(40));
        assert_eq!(ns.visible()[0].duration, Duration::from_secs(5), "short: by severity");
    }

    // ── Offensive: history must be capped at 1000 ────────────────────

    #[test]
    fn notification_history_capped_at_1000() {
        let mut ns = NotificationSystem::new();
        for i in 0..1100 {
            ns.info(format!("msg {i}"));
        }
        assert!(
            ns.history.len() <= 1000,
            "history should be capped at 1000, got {}",
            ns.history.len()
        );
        // Oldest messages should have been evicted
        assert!(
            ns.history[0].message != "msg 0",
            "oldest message should have been evicted"
        );
    }

    #[test]
    fn notification_history_at_boundary() {
        let mut ns = NotificationSystem::new();
        for i in 0..1000 {
            ns.info(format!("msg {i}"));
        }
        assert_eq!(ns.history.len(), 1000);
        // Adding one more should still cap at 1000
        ns.info("overflow");
        assert_eq!(ns.history.len(), 1000);
        assert_eq!(ns.history.last().unwrap().message, "overflow");
    }
}
