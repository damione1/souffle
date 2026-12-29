//! Dictations another program asks for over the app's local socket (SOU-433).
//!
//! JSON-RPC 2.0, one JSON object per line. The program keeps its connection
//! open for the whole dictation: it follows it there, and receives the text
//! instead of the app in front. [`server`] reads requests on threads of their
//! own, [`session`] carries one dictation between the app and its program, and
//! [`command`] is the `souffle --dictate` side.

pub(crate) mod command;
mod owner;
mod permit;
pub(crate) mod place;
mod protocol;
pub(crate) mod server;
mod session;

pub use owner::DictationOwner;
pub use permit::Permit;
pub use protocol::{ErrorCode, Phase};
pub use server::{ClientReply, DictationServer, Host};
pub use session::{ClientDictation, ClientFeed, DictationId};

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
