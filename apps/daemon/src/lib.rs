//! Daemon-side Agent Adapter seam and safe read-only file/Git service implementations.

#[cfg(unix)]
pub mod acp;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
pub mod adapter;
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
pub mod chat;
#[cfg(target_os = "linux")]
pub mod checks;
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
#[cfg(any(unix, all(windows, target_arch = "x86_64")))]
pub mod opencode;
pub mod targets;
