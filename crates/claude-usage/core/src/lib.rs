//! Shared library for the usage tracker: data models, the providers it polls
//! (Claude, z.ai's GLM plan, ChatGPT), the SQLite store, and the bincode socket
//! protocol used by the daemon's clients (the CLI and the GUI).
//!
//! The daemon is the only process that touches the database or the tokens; the
//! CLI and GUI talk to it over a unix socket using the [`proto`] messages.

pub mod claude;
pub mod client;
pub mod creds;
pub mod db;
pub mod models;
pub mod paths;
pub mod pi;
pub mod poll;
pub mod proto;
pub mod status;
