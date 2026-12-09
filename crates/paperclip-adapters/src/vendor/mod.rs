//! Typed vendor CLI adapters (Phases 2-3).
//!
//! Module ownership and the exact layout are fixed by
//! `docs/plans/2026-12-09-phase2-vendor-adapter-contract.md` section 3
//! and `docs/plans/2026-12-09-phase3-contract.md` section 3:
//! `claude`, `codex`, `gemini`, and `opencode` are owned by their
//! Phase-2 vendor lanes; `cursor`, `grok`, `kimi`, `pi`, and
//! `hermes_gateway` are owned by their Phase-3 vendor lanes;
//! `cli_common` (shared child runner, line reader, config helpers,
//! usage/meta builders) and this file are owned by the core lane.

pub mod claude;
mod cli_common;
pub mod codex;
pub mod cursor;
pub mod gemini;
pub mod grok;
pub mod hermes_gateway;
pub mod kimi;
pub mod opencode;
pub mod pi;
mod runtime_config;

pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub use cursor::CursorAdapter;
pub use gemini::GeminiAdapter;
pub use grok::GrokAdapter;
pub use hermes_gateway::HermesGatewayAdapter;
pub use kimi::KimiAdapter;
pub use opencode::OpenCodeAdapter;
pub use pi::PiAdapter;
