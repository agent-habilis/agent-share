//! When to write the card again after the engine refused a write.
//!
//! The engine lets 1 write a second through per author, with a burst of 5. A
//! card write past that is refused and nothing sends it again, so a peer whose
//! card changed faster than that stays on an old state until the next change.
//! One slot holds the time of the retry: each write carries the card as it is
//! then, so the last state wins and a queue would add nothing.

use std::ops::Add;
use std::time::Duration;

/// A little more than the refill of 1 token a second, so that the retry meets
/// a token and not the edge of the refill.
pub const CARD_RETRY: Duration = Duration::from_millis(1_200);

/// The time of the next write of the card, if the last one was refused.
///
/// Generic over the clock, because the CLI runs on tokio and the browser on
/// another clock, and both pass their own `Instant`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardRetry<T> {
    at: Option<T>,
    warned: [bool; 2],
}

impl<T> Default for CardRetry<T> {
    fn default() -> Self {
        Self {
            at: None,
            warned: [false; 2],
        }
    }
}

/// A refusal of the card write that a new write cannot change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardRefusal {
    /// The store of the engine holds the most authors it can, and ours is new.
    TooManyAuthors,
    /// Our key said goodbye. The engine refuses every write of that key.
    GoneKey,
}

impl<T: Copy + Ord + Add<Duration, Output = T>> CardRetry<T> {
    /// The engine refused a write at `now`: write again after [`CARD_RETRY`].
    pub fn refused(&mut self, now: T) {
        self.at = Some(now + CARD_RETRY);
    }

    /// The engine refused a write for a reason that a retry cannot change.
    /// Drop the retry. The next change of the card tries again. Returns
    /// `true` the first time for each refusal: that one is for the log.
    pub fn unrecoverable(&mut self, refusal: CardRefusal) -> bool {
        self.at = None;
        let seen = &mut self.warned[refusal as usize];
        !std::mem::replace(seen, true)
    }

    /// The engine took a write: nothing is left to send.
    pub fn accepted(&mut self) {
        self.at = None;
    }

    /// The time for the timer of the event loop, or `None` when idle.
    pub fn deadline(&self) -> Option<T> {
        self.at
    }

    /// Whether the retry is due at `now`. It stays set until the write is
    /// accepted, so a retry that could not be sent comes again.
    pub fn due(&mut self, now: T) -> bool {
        match self.at {
            Some(at) if at <= now => {
                self.at = Some(now + CARD_RETRY);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clock for the test: seconds as a plain number with the 2 operations
    /// that [`CardRetry`] needs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    struct Ms(u64);

    impl Add<Duration> for Ms {
        type Output = Ms;
        fn add(self, rhs: Duration) -> Ms {
            Ms(self.0 + u64::try_from(rhs.as_millis()).expect("small"))
        }
    }

    #[test]
    fn idle_until_a_write_is_refused() {
        let mut retry = CardRetry::<Ms>::default();
        assert_eq!(retry.deadline(), None);
        assert!(!retry.due(Ms(10_000)));
    }

    #[test]
    fn a_refusal_sets_one_slot_and_a_later_refusal_moves_it() {
        let mut retry = CardRetry::default();
        retry.refused(Ms(1_000));
        assert_eq!(retry.deadline(), Some(Ms(2_200)));
        retry.refused(Ms(1_500));
        assert_eq!(retry.deadline(), Some(Ms(2_700)), "1 slot, not a queue");
    }

    #[test]
    fn it_is_due_only_from_its_time_on() {
        let mut retry = CardRetry::default();
        retry.refused(Ms(0));
        assert!(!retry.due(Ms(1_199)));
        assert!(retry.due(Ms(1_200)));
    }

    #[test]
    fn it_stays_set_until_a_write_is_accepted() {
        let mut retry = CardRetry::default();
        retry.refused(Ms(0));
        assert!(retry.due(Ms(1_200)));
        assert_eq!(
            retry.deadline(),
            Some(Ms(2_400)),
            "a retry that is lost comes again"
        );
        retry.accepted();
        assert_eq!(retry.deadline(), None);
        assert!(!retry.due(Ms(9_999)));
    }

    #[test]
    fn a_full_author_store_drops_the_retry_and_is_logged_once() {
        let mut retry = CardRetry::default();
        retry.refused(Ms(0));
        assert!(retry.unrecoverable(CardRefusal::TooManyAuthors));
        assert_eq!(retry.deadline(), None, "a retry cannot help");
        assert!(!retry.unrecoverable(CardRefusal::TooManyAuthors), "once");
    }

    #[test]
    fn a_gone_key_drops_the_retry_and_is_logged_once() {
        let mut retry = CardRetry::default();
        retry.refused(Ms(0));
        assert!(retry.unrecoverable(CardRefusal::GoneKey));
        assert_eq!(retry.deadline(), None, "a retry cannot help");
        assert!(!retry.unrecoverable(CardRefusal::GoneKey), "once");
    }

    #[test]
    fn each_refusal_has_its_own_first_time() {
        let mut retry = CardRetry::<Ms>::default();
        assert!(retry.unrecoverable(CardRefusal::GoneKey));
        assert!(retry.unrecoverable(CardRefusal::TooManyAuthors));
    }
}
