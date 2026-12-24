//! How many times the Mac went to sleep, so that a dictation can tell whether
//! it lived through one: its text must not be typed on wake, into a locked
//! screen or whatever app is in front by then.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default)]
pub struct SystemSleep {
    count: AtomicU64,
}

/// A moment to compare with later ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepMark(u64);

impl SystemSleep {
    pub(crate) fn began(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
    }

    pub fn mark(&self) -> SleepMark {
        SleepMark(self.count.load(Ordering::Acquire))
    }

    pub fn slept_since(&self, mark: SleepMark) -> bool {
        self.mark() != mark
    }
}

#[cfg(test)]
mod tests {
    use super::SystemSleep;

    #[test]
    fn only_a_sleep_after_the_mark_counts() {
        let sleep = SystemSleep::default();
        sleep.began();
        let mark = sleep.mark();
        assert!(!sleep.slept_since(mark));
        sleep.began();
        assert!(sleep.slept_since(mark));
        assert!(!sleep.slept_since(sleep.mark()));
    }
}
