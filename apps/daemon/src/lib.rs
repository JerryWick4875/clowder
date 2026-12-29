//! Daemon-side Agent Adapter seam and safe read-only file/Git service implementations.

#[cfg(unix)]
pub mod acp;
#[cfg(unix)]
pub mod adapter;
#[cfg(unix)]
pub mod chat;
#[cfg(unix)]
pub mod codex;
#[cfg(unix)]
pub mod delegation;
#[cfg(unix)]
pub mod files;
#[cfg(unix)]
pub mod git;
#[cfg(unix)]
pub mod mcp_bridge;
#[cfg(unix)]
pub mod opencode;
pub mod targets;
