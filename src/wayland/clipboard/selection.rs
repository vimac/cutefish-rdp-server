//! data-control selection state: which offer is the clipboard selection, and
//! how our own published selections are told apart from local copies.
//!
//! Both trackers are free of Wayland types so their event handling can be
//! unit-tested; the worker's `Dispatch` impls only forward events to them.

use std::time::{Duration, Instant};

/// Tracks which `data_offer` is the clipboard selection.
///
/// `data_offer` introduces offers for both the clipboard and the primary
/// selection, and only the `selection` or `primary_selection` event that
/// follows says which one it is. A new offer is therefore staged until then,
/// and the clipboard state is never replaced by a primary selection (the text
/// that was merely selected with the pointer), whose offers arrive just as
/// often. Methods return an offer the caller has to destroy.
#[derive(Debug)]
pub struct SelectionTracker<Offer> {
    pending: Option<(Offer, Vec<String>)>,
    clipboard: Option<(Offer, Vec<String>)>,
}

impl<Offer> Default for SelectionTracker<Offer> {
    fn default() -> Self {
        Self {
            pending: None,
            clipboard: None,
        }
    }
}

impl<Offer: PartialEq> SelectionTracker<Offer> {
    /// `data_offer`: a new offer was created. Returns an older pending offer
    /// that was never claimed by a selection event.
    pub fn data_offer(&mut self, offer: Offer) -> Option<Offer> {
        self.pending
            .replace((offer, Vec::new()))
            .map(|(stale, _)| stale)
    }

    /// `offer`: one MIME type of the pending offer. Events of any other offer
    /// are ignored.
    pub fn offer(&mut self, from: &Offer, mime_type: String) {
        if let Some((pending, formats)) = self.pending.as_mut() {
            if pending == from {
                formats.push(mime_type);
            }
        }
    }

    /// `selection`: the pending offer is the new clipboard selection, or the
    /// clipboard is empty when `offer` is `None`. Returns the offer that was
    /// the clipboard selection before.
    pub fn selection(&mut self, offer: Option<Offer>) -> Option<Offer> {
        let formats = self
            .pending
            .take()
            .map_or_else(Vec::new, |(_, formats)| formats);
        std::mem::replace(&mut self.clipboard, offer.map(|offer| (offer, formats)))
            .map(|(previous, _)| previous)
    }

    /// `primary_selection`: the pending offer is not the clipboard. Returns it
    /// so that it is not left dangling.
    pub fn primary_selection(&mut self) -> Option<Offer> {
        self.pending.take().map(|(offer, _)| offer)
    }

    /// The clipboard selection and the MIME types it offers, if any.
    pub fn clipboard(&self) -> Option<(&Offer, &[String])> {
        self.clipboard
            .as_ref()
            .map(|(offer, formats)| (offer, formats.as_slice()))
    }

    /// The MIME types the clipboard selection offers; empty when it is empty.
    pub fn formats(&self) -> &[String] {
        self.clipboard
            .as_ref()
            .map_or(&[], |(_, formats)| formats.as_slice())
    }
}

/// How long a publish may wait for the compositor's echo. The echo is written
/// in the same round trip as the `set_selection` is processed.
pub const ECHO_TIMEOUT: Duration = Duration::from_secs(2);

/// Tells the compositor's echo of our own `set_selection` from a local copy.
///
/// The compositor reports every selection to this client as well, including the
/// ones this server sets; taken for a local copy, such an echo would be
/// advertised back to the RDP client it came from. A publish either sees its
/// echo as the next selection event or was rejected outright, which the
/// compositor does silently while the session is locked.
#[derive(Debug, Default)]
pub struct LoopbackGuard {
    awaiting_echo: bool,
    published_at: Option<Instant>,
}

impl LoopbackGuard {
    /// A selection was published at `now`.
    pub fn published(&mut self, now: Instant) {
        self.awaiting_echo = true;
        self.published_at = Some(now);
    }

    /// Whether a selection event is the echo of our publish.
    pub fn is_echo(&mut self) -> bool {
        self.published_at = None;
        std::mem::take(&mut self.awaiting_echo)
    }

    /// Forgets the pending publish: the clipboard was cleared, so whatever
    /// comes next is not its echo.
    pub fn withdraw(&mut self) {
        self.awaiting_echo = false;
        self.published_at = None;
    }

    /// Whether a publish has been waiting for its echo for too long, which
    /// means the compositor rejected it.
    pub fn rejected(&self, now: Instant) -> bool {
        self.published_at
            .is_some_and(|at| now.duration_since(at) >= ECHO_TIMEOUT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Offers are numbered; `data_offer`/`offer`/`selection` mirror the protocol.
    struct Harness {
        tracker: SelectionTracker<u32>,
        destroyed: Vec<u32>,
        next: u32,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                tracker: SelectionTracker::default(),
                destroyed: Vec::new(),
                next: 0,
            }
        }

        /// `data_offer` followed by its `offer` events.
        fn data_offer(&mut self, mimes: &[&str]) -> u32 {
            let id = self.next;
            self.next += 1;
            self.destroyed.extend(self.tracker.data_offer(id));
            for mime in mimes {
                self.tracker.offer(&id, mime.to_string());
            }
            id
        }

        fn selection(&mut self, offer: Option<u32>) {
            self.destroyed.extend(self.tracker.selection(offer));
        }

        fn primary_selection(&mut self) {
            self.destroyed.extend(self.tracker.primary_selection());
        }
    }

    #[test]
    fn the_clipboard_selection_and_its_formats_are_kept() {
        let mut harness = Harness::new();
        harness.data_offer(&["text/plain", "UTF8_STRING"]);
        harness.selection(Some(0));
        assert_eq!(harness.tracker.formats(), ["text/plain", "UTF8_STRING"]);
        assert_eq!(
            harness.tracker.clipboard().map(|(offer, _)| *offer),
            Some(0)
        );
        assert!(harness.destroyed.is_empty());
    }

    #[test]
    fn a_primary_selection_never_becomes_the_clipboard() {
        let mut harness = Harness::new();
        // What the compositor sends when a device is bound: the clipboard, then the primary selection.
        harness.data_offer(&["image/png"]);
        harness.selection(Some(0));
        harness.data_offer(&["text/plain;charset=utf-8", "STRING"]);
        harness.primary_selection();
        assert_eq!(harness.tracker.formats(), ["image/png"]);
        assert_eq!(harness.destroyed, [1]);

        // Selecting text with the pointer later on changes only the primary selection.
        harness.data_offer(&["UTF8_STRING"]);
        harness.primary_selection();
        harness.data_offer(&["text/plain"]);
        harness.primary_selection();
        assert_eq!(harness.tracker.formats(), ["image/png"]);
        assert_eq!(harness.destroyed, [1, 2, 3]);
    }

    #[test]
    fn a_new_clipboard_selection_replaces_the_previous_offer() {
        let mut harness = Harness::new();
        harness.data_offer(&["text/plain"]);
        harness.selection(Some(0));
        harness.data_offer(&["image/png", "text/html"]);
        harness.selection(Some(1));
        assert_eq!(harness.tracker.formats(), ["image/png", "text/html"]);
        assert_eq!(harness.destroyed, [0]);
    }

    #[test]
    fn offer_events_of_an_unrelated_offer_are_ignored() {
        let mut harness = Harness::new();
        harness.data_offer(&["text/plain"]);
        harness.tracker.offer(&42, "text/html".to_string());
        harness.selection(Some(0));
        assert_eq!(harness.tracker.formats(), ["text/plain"]);
    }

    #[test]
    fn a_cleared_clipboard_drops_its_offer() {
        let mut harness = Harness::new();
        harness.data_offer(&["text/plain"]);
        harness.selection(Some(0));
        harness.selection(None);
        assert!(harness.tracker.clipboard().is_none());
        assert!(harness.tracker.formats().is_empty());
        assert_eq!(harness.destroyed, [0]);
    }

    #[test]
    fn an_unclaimed_offer_is_destroyed_when_the_next_one_arrives() {
        let mut harness = Harness::new();
        harness.data_offer(&["text/plain"]);
        harness.data_offer(&["image/png"]);
        assert_eq!(harness.destroyed, [0]);
    }

    #[test]
    fn the_echo_of_a_publish_is_swallowed_once() {
        let mut guard = LoopbackGuard::default();
        let now = Instant::now();
        assert!(!guard.is_echo(), "nothing was published");

        guard.published(now);
        assert!(!guard.rejected(now));
        assert!(guard.is_echo(), "the next selection is our own selection");
        assert!(!guard.is_echo(), "and only that one");
        assert!(!guard.rejected(now + ECHO_TIMEOUT), "the echo arrived");
    }

    #[test]
    fn a_publish_without_echo_is_reported_as_rejected() {
        let mut guard = LoopbackGuard::default();
        let now = Instant::now();
        guard.published(now);
        assert!(!guard.rejected(now + ECHO_TIMEOUT - Duration::from_millis(1)));
        assert!(guard.rejected(now + ECHO_TIMEOUT));
    }

    #[test]
    fn a_cleared_clipboard_ends_the_wait_for_an_echo() {
        let mut guard = LoopbackGuard::default();
        let now = Instant::now();
        guard.published(now);
        guard.withdraw();
        // A local copy made after the rejected publish must not be mistaken for the echo.
        assert!(!guard.is_echo());
        assert!(!guard.rejected(now + ECHO_TIMEOUT));
    }
}
