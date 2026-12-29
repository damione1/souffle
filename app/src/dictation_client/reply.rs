use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};

use super::ErrorCode;

type Answer = Result<bool, ErrorCode>;

/// Answers a stop or a cancel: whether there was a dictation to end.
#[derive(Debug, Clone)]
pub struct ClientReply {
    /// Set by whichever comes first: the interface acting, or the program being
    /// told that it did not.
    settled: Arc<AtomicBool>,
    answer: Sender<Answer>,
}

/// The connection's side.
pub(super) struct Awaited {
    settled: Arc<AtomicBool>,
    answer: Receiver<Answer>,
}

impl ClientReply {
    pub(super) fn open() -> (Self, Awaited) {
        let settled = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = bounded(1);
        (
            Self {
                settled: Arc::clone(&settled),
                answer: sender,
            },
            Awaited {
                settled,
                answer: receiver,
            },
        )
    }

    /// Runs `act`, unless the program was already told that its request failed:
    /// by now another dictation may be in progress.
    pub fn answer(&self, act: impl FnOnce() -> Result<bool, ErrorCode>) {
        if !self.settled.swap(true, Ordering::AcqRel) {
            let _ = self.answer.try_send(act());
        }
    }
}

impl PartialEq for ClientReply {
    fn eq(&self, other: &Self) -> bool {
        self.answer.same_channel(&other.answer)
    }
}

impl Awaited {
    /// Past `budget`, the request can no longer do anything.
    pub fn wait(self, budget: Duration) -> Answer {
        self.answer.recv_timeout(budget).unwrap_or_else(|_| {
            if self.settled.swap(true, Ordering::AcqRel) {
                // The interface is acting on it right now.
                let late = self.answer.recv_timeout(budget);
                return late.unwrap_or(Err(ErrorCode::Failed));
            }
            Err(ErrorCode::Failed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_that_was_given_up_does_nothing() {
        let (reply, awaited) = ClientReply::open();
        assert_eq!(awaited.wait(Duration::ZERO), Err(ErrorCode::Failed));
        reply.answer(|| panic!("it acted"));
    }

    #[test]
    fn a_request_acted_on_at_the_last_moment_is_not_said_to_have_failed() {
        let (reply, awaited) = ClientReply::open();
        let (begun, has_begun) = bounded(1);
        std::thread::spawn(move || {
            reply.answer(|| {
                begun.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(600));
                Ok(true)
            });
        });
        has_begun.recv().unwrap();
        assert_eq!(awaited.wait(Duration::from_millis(500)), Ok(true));
    }
}
