//! Comments on diff lines that the person sends, on request, to a coding agent
//! they have installed, and the Agent Client Protocol (ACP) client that sends
//! them. `comments` is pure: no I/O, no clock, no process. `acp` owns the agent
//! subprocess, which starts only when the person presses Send.
#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod acp;
pub mod comments;
