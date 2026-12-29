//! Dictations another program asks for over the app's local socket (SOU-433).
//!
//! JSON-RPC 2.0, one JSON object per line. The program keeps its connection
//! open for the whole dictation: it follows it there, and receives the text
//! instead of the app in front. [`server`] reads requests on threads of their
//! own, [`session`] carries one dictation between the app and its program, and
//! [`command`] is the `souffle --dictate` side.

mod clients;
pub(crate) mod command;
mod owner;
pub(crate) mod place;
mod protocol;
mod reply;
pub(crate) mod server;
mod session;

pub use clients::{Consent, DictationClients, Permit};
pub use owner::DictationOwner;
pub use protocol::{ErrorCode, Phase};
pub use reply::ClientReply;
pub use server::{DictationServer, Host};
pub use session::{ClientDictation, ClientFeed, DictationId, StillWanted};

/// For the capture thread's tests: whether a program still waits for its
/// dictation, and a function that makes it leave. The dictation lasts as long
/// as that function does.
#[cfg(test)]
pub(crate) fn asked_by_a_program() -> (StillWanted, impl Fn() + Send + 'static) {
    let (dictation, mailbox) = ClientDictation::open();
    let (wanted, leaver) = (dictation.still_wanted(), mailbox.leaver());
    (wanted, move || {
        let _asked = &dictation;
        leaver.leave();
    })
}

/// What a program asks of the interface, which alone starts and ends
/// dictations. No variant that acts can be built without a [`Permit`].
#[derive(Debug, Clone, PartialEq)]
pub enum ClientRequest {
    Start(Permit, ClientDictation),
    Stop(Permit, ClientReply),
    Cancel(Permit, ClientReply),
    /// The program that asked for this dictation is gone.
    Left(DictationId),
}
