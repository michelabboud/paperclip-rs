//! The models that a shared connection offers for short texts (W4-23; TS
//! `services/fast-response-models.ts`).

use serde_json::{Value, json};

use super::known_models::{ANTHROPIC, GOOGLE, OPENAI, XAI};
use super::text_provider::Route;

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
