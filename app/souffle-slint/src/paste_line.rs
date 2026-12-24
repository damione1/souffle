//! Dictations go out in the order they were stopped (SOU-389). The next one can
//! end while the previous one is still being rewritten, and a short text that
//! needs no rewrite would overtake it.

use std::sync::Mutex;

use tokio::sync::oneshot;

#[derive(Default)]
pub struct PasteLine {
    last: Mutex<Option<oneshot::Receiver<Over>>>,
}

/// The end of a turn, with the one it was itself still waiting for.
struct Over(Option<oneshot::Receiver<Over>>);

/// A place in the line, given up when dropped: a dictation that fails or has
/// nothing to paste never holds back the next one.
pub struct PasteTurn {
    previous: Option<oneshot::Receiver<Over>>,
    done: Option<oneshot::Sender<Over>>,
}

impl PasteLine {
    pub fn join(&self) -> PasteTurn {
        let (done, over) = oneshot::channel();
        let previous = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(over);
        PasteTurn {
            previous,
            done: Some(done),
        }
    }
}

impl PasteTurn {
    /// Returns once every dictation stopped before this one is out of the line.
    pub async fn wait(&mut self) {
        while let Some(previous) = self.previous.take() {
            self.previous = previous.await.ok().and_then(|Over(earlier)| earlier);
        }
    }
}

impl Drop for PasteTurn {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            // Refused when no dictation was stopped since: nobody waits.
            let _ = done.send(Over(self.previous.take()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PasteLine;
    use souffle_lib::async_runtime::{block_on, spawn};
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;

    #[test]
    fn a_short_dictation_waits_for_the_one_stopped_before_it() {
        let line = PasteLine::default();
        let (mut first, mut second) = (line.join(), line.join());
        let pasted = Arc::new(Mutex::new(Vec::new()));
        let (rewritten, rewrite) = oneshot::channel::<()>();
        let (reached, at_the_line) = oneshot::channel::<()>();

        let log = Arc::clone(&pasted);
        let short = spawn(async move {
            reached.send(()).unwrap();
            second.wait().await;
            log.lock().unwrap().push("second");
        });
        block_on(at_the_line).unwrap();
        let log = Arc::clone(&pasted);
        let long = spawn(async move {
            rewrite.await.unwrap();
            first.wait().await;
            log.lock().unwrap().push("first");
        });
        assert!(pasted.lock().unwrap().is_empty());
        rewritten.send(()).unwrap();
        block_on(async {
            long.await.unwrap();
            short.await.unwrap();
        });

        assert_eq!(*pasted.lock().unwrap(), ["first", "second"]);
    }

    /// SOU-389 AC3: an empty dictation in the middle opens no way round.
    #[test]
    fn a_dictation_that_pastes_nothing_hands_over_its_place() {
        let line = PasteLine::default();
        let (first, second, mut third) = (line.join(), line.join(), line.join());
        drop(second);
        let waiting = spawn(async move { third.wait().await });
        block_on(tokio::task::yield_now());
        assert!(!waiting.is_finished());
        drop(first);
        block_on(waiting).unwrap();
    }
}
