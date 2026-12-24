//! The lifecycle of a recording session, below the commands the UI calls:
//! what a start, a stop and each transcribed segment actually do. The
//! commands keep the state machine checks and transitions, and delegate here.

pub(crate) mod power;
pub(crate) mod segment;
pub(crate) mod start;
pub(crate) mod stop;
