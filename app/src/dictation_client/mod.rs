//! Dictations another program asks for over the app's local socket (SOU-433).
//!
//! JSON-RPC 2.0, one JSON object per line. The program keeps its connection
//! open for the whole dictation: it follows it there, and receives the text
//! instead of the app in front. [`server`] reads requests on threads of their
//! own, [`session`] carries one dictation between the app and its program, and
//! [`command`] is the `souffle --dictate` side.

mod app_name;
mod clients;
pub(crate) mod command;
mod owner;
pub(crate) mod place;
mod protocol;
mod reply;
pub(crate) mod server;
mod session;

pub use app_name::AppName;
pub use clients::{Consent, DictationClients, Permit};
pub use owner::DictationOwner;
pub use protocol::{ErrorCode, Phase};
pub use reply::ClientReply;
pub use server::{DictationServer, Host};
pub use session::{ClientDictation, ClientFeed, DictationId, StillWanted};

/// A dictation for tests outside of any connection, and a function that makes
/// its program leave. The program waits as long as that function lasts.
#[cfg(test)]
pub(crate) fn asked_by_a_program() -> (ClientDictation, impl Fn() + Send + 'static) {
    let (dictation, mailbox) = ClientDictation::open(None);
    let (asked, leaver) = (dictation.clone(), mailbox.leaver());
    (dictation, move || {
        let _asked = &asked;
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
