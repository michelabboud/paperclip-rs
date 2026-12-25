//! The models that a shared connection offers for short texts (W4-23; TS
//! `services/fast-response-models.ts`, the lists of the local adapters at
//! d3d362864e).

use serde_json::{Value, json};

use super::text_provider::Route;

const ANTHROPIC: &[(&str, &str)] = &[
    ("claude-fable-5-2", "Claude Fable 5.2"),
    ("claude-mythos-5", "Claude Mythos 5"),
    ("claude-opus-5-5", "Claude Opus 5.5"),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
    ("claude-haiku-5-5", "Claude Haiku 5.5"),
    ("claude-fable-5-1", "Claude Fable 5.1"),
    ("claude-fable-5", "Claude Fable 5"),
    ("claude-opus-5", "Claude Opus 5"),
    ("claude-opus-4-8", "Claude Opus 4.8"),
    ("claude-opus-4-7", "Claude Opus 4.7"),
    ("claude-opus-4-6", "Claude Opus 4.6"),
    ("claude-opus-4-5", "Claude Opus 4.5"),
    ("claude-sonnet-5", "Claude Sonnet 5"),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
    ("claude-sonnet-4-5", "Claude Sonnet 4.5"),
    ("claude-haiku-4-5", "Claude Haiku 4.5"),
];

const OPENAI: &[(&str, &str)] = &[
    ("gpt-6.2-sol", "gpt-6.2-sol"),
    ("gpt-6.2-astra", "gpt-6.2-astra"),
    ("gpt-6.1-sol", "gpt-6.1-sol"),
    ("gpt-6-astra", "gpt-6-astra"),
    ("gpt-6-sol", "gpt-6-sol"),
    ("gpt-6-luna", "gpt-6-luna"),
    ("gpt-5.6-sol", "gpt-5.6-sol"),
    ("gpt-5.6-terra", "gpt-5.6-terra"),
    ("gpt-5.6-luna", "gpt-5.6-luna"),
    ("gpt-5.5", "gpt-5.5"),
    ("gpt-5.4", "gpt-5.4"),
    ("gpt-5.4-mini", "gpt-5.4-mini"),
    ("gpt-5", "gpt-5"),
    ("gpt-5-mini", "gpt-5-mini"),
    ("gpt-5-nano", "gpt-5-nano"),
    ("o3", "o3"),
    ("o4-mini", "o4-mini"),
    ("o3-mini", "o3-mini"),
    ("codex-mini-latest", "Codex Mini"),
];

const GOOGLE: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("gemini-3.1-pro-preview", "Gemini 3.1 Pro Preview"),
    (
        "gemini-3.1-pro-preview-customtools",
        "Gemini 3.1 Pro Preview (Custom Tools)",
    ),
    ("gemini-3.8-flash", "Gemini 3.8 Flash"),
    ("gemini-3.7-flash", "Gemini 3.7 Flash"),
    ("gemini-3.6-flash", "Gemini 3.6 Flash"),
    ("gemini-3.5-flash", "Gemini 3.5 Flash"),
    ("gemini-3.5-flash-lite", "Gemini 3.5 Flash Lite"),
    ("gemini-3.1-flash-lite", "Gemini 3.1 Flash Lite"),
    ("gemini-3-flash-preview", "Gemini 3 Flash Preview"),
    ("gemini-2.5-pro", "Gemini 2.5 Pro"),
    ("gemini-2.5-flash", "Gemini 2.5 Flash"),
    ("gemini-2.5-flash-lite", "Gemini 2.5 Flash Lite"),
];

const XAI: &[(&str, &str)] = &[
    ("grok-build", "grok-build"),
    ("grok-4.7", "Grok 4.7"),
    ("grok-4.6", "Grok 4.6"),
    ("grok-4.5", "Grok 4.5"),
];

/// `None` when OpenRouter has to be asked for its list.
pub fn models_of(route: &Route) -> Option<Vec<Value>> {
    if let Some(routing) = &route.routing {
        if routing["kind"] == "openrouter" {
            return None;
        }
        return Some(routing["models"].as_array().cloned().unwrap_or_default());
    }
    let known = match route.provider.as_str() {
        "openrouter" => return None,
        "anthropic" => ANTHROPIC,
        "openai" => OPENAI,
        "google" => GOOGLE,
        "xai" => XAI,
        _ => &[],
    };
    let one = |(id, label): &(&str, &str)| json!({ "id": id, "label": label });
    Some(known.iter().map(one).collect())
}
