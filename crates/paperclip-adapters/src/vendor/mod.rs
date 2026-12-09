//! Typed vendor CLI adapters (Phase 2).
//!
//! Module ownership and the exact layout are fixed by
//! `docs/plans/2026-12-09-phase2-vendor-adapter-contract.md` section 3:
//! `claude`, `codex`, `gemini`, and `opencode` are owned by their vendor
//! lanes; `cli_common` (shared child runner, line reader, config
//! helpers, usage/meta builders) and this file are owned by the core
//! lane.

pub mod claude;
mod cli_common;
pub mod codex;
pub mod gemini;
pub mod opencode;
mod runtime_config;

pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub use gemini::GeminiAdapter;
pub use opencode::OpenCodeAdapter;
