//! Symphony — orchestrates GitHub Copilot coding-agent sessions to work issues
//! from a GitHub Projects v2 board.
//!
//! See the implementation plan and `docs/MAPPING.md` for how this build adapts the
//! language-agnostic Symphony specification to Rust + GitHub Copilot (ACP) + GitHub
//! Projects v2.

pub mod agent;
pub mod cli;
pub mod config;
pub mod domain;
pub mod observability;
pub mod orchestrator;
pub mod prompt;
pub mod tracker;
pub mod workflow;
pub mod workspace;
