//! The agent loop, its hooks, sessions and config. Policy lives elsewhere
//! and plugs in through [`hooks::Hooks`].

pub mod agent;
pub mod budget;
pub mod ccswitch;
pub mod compact;
pub mod config;
pub mod hooks;
pub mod inbox;
pub mod index;
pub mod jobs;
pub mod lifecycle;
pub mod magpie;
pub mod loop_guard;
pub mod memory;
pub mod opencode;
pub mod opencode_accounts;
pub mod prompt;
pub mod session;
pub mod snapshot;
pub mod testkit;
pub mod tool;

#[cfg(test)]
mod agent_tests;

pub use agent::{Agent, AgentSetup, Handle, RetryPolicy, Sent, SentSlot, TurnOutcome};
pub use config::Config;
pub use inbox::PendingInput;
pub use tool::{Tool, ToolCtx, ToolOutput, ToolRegistry};
