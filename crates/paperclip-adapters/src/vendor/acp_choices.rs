//! What an agent was set to work with, told to its program over ACP, and what
//! that says it used (P91; TS `acpx-engine/execute.ts`: `buildCodexStartupConfig`,
//! `sessionConfigOptions`, `summarizeAcpxTurnUsage`).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::cli_common::{UsageFields, token_count, usage_value, validate_model};

/// What Kimi takes by itself. It need not be told, and an older one may not know
/// it by this name.
const USUAL_OF_KIMI: &str = "kimi-code/kimi-for-coding";
/// The same for Gemini.
const USUAL_OF_GEMINI: &str = "auto";
const CODEX_CONFIG: &str = "CODEX_CONFIG";

/// The settings of an agent that its program is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Choices {
    /// Which program it is, as `claude`.
    program: String,
    pub(super) model: Option<String>,
    effort: Option<String>,
    is_fast: bool,
    /// How fast it works, when its own settings say so.
    tier: Option<String>,
}

fn word(config: &Map<String, Value>, key: &str) -> Option<String> {
    let word = config.get(key)?.as_str()?.trim();
    (!word.is_empty()).then(|| word.to_owned())
}

impl Choices {
    pub(super) fn of(vendor: &str, config: &Map<String, Value>) -> Self {
        let program = vendor.strip_suffix("_local").unwrap_or(vendor);
        let usual = match program {
            "kimi" => USUAL_OF_KIMI,
            "gemini" => USUAL_OF_GEMINI,
            _ => "",
        };
        let efforts = [
            "modelReasoningEffort",
            "reasoningEffort",
            "thinkingEffort",
            "effort",
        ];
        Self {
            program: program.to_owned(),
            model: word(config, "model").filter(|model| model != usual),
            effort: efforts.iter().find_map(|key| word(config, key)),
            is_fast: program == "codex" && config.get("fastMode") == Some(&json!(true)),
            tier: None,
        }
    }

    /// Take in what its variables say, which goes before the settings.
    pub(super) fn learn(&mut self, env: &BTreeMap<String, String>) {
        let set = |key: &str| env.get(key).map(|value| value.trim());
        let set = |key: &str| set(key).filter(|value| !value.is_empty());
        match self.program.as_str() {
            "claude" => {
                if let Some(model) = set("ANTHROPIC_MODEL") {
                    self.model = Some(model.to_owned());
                }
            }
            "codex" => {
                let own = set(CODEX_CONFIG);
                let own = own.and_then(|own| serde_json::from_str::<Value>(own).ok());
                self.tier = own.and_then(|own| Some(own["service_tier"].as_str()?.to_owned()));
            }
            _ => {}
        }
    }

    /// The variables that say it to programs which read it when they start. The
    /// second is what is wrong with those that are there.
    pub(super) fn env(
        &self,
        env: &BTreeMap<String, String>,
    ) -> (Option<(&'static str, String)>, Option<&'static str>) {
        let is_unset = |key: &str| env.get(key).is_none_or(|value| value.trim().is_empty());
        let model = self.model.clone();
        match self.program.as_str() {
            // What stands there otherwise was set on purpose.
            "claude" if is_unset("ANTHROPIC_MODEL") => {
                (model.map(|model| ("ANTHROPIC_MODEL", model)), None)
            }
            "gemini" => (model.map(|model| ("GEMINI_MODEL", model)), None),
            // As the variables that Kimi reads on the command line.
            "kimi" if is_unset("KIMI_MODEL_THINKING_EFFORT") => {
                let effort = self.effort.clone();
                let effort = effort.map(|effort| ("KIMI_MODEL_THINKING_EFFORT", effort));
                (effort, None)
            }
            "codex" => self.codex_config(env.get(CODEX_CONFIG)),
            _ => (None, None),
        }
    }

    fn codex_config(
        &self,
        there: Option<&String>,
    ) -> (Option<(&'static str, String)>, Option<&'static str>) {
        if self.model.is_none() && self.effort.is_none() && !self.is_fast {
            return (None, None);
        }
        let there = there.filter(|there| !there.trim().is_empty());
        let read = there.map(|there| serde_json::from_str::<Map<String, Value>>(there));
        let (mut config, wrong) = match read {
            None => (Map::new(), None),
            Some(Ok(config)) => (config, None),
            Some(Err(_)) => (
                Map::new(),
                Some("CODEX_CONFIG is no JSON object, so it was left out"),
            ),
        };
        if let Some(model) = &self.model {
            config.insert("model".to_owned(), json!(model));
        }
        if let Some(effort) = &self.effort {
            config.insert("model_reasoning_effort".to_owned(), json!(effort));
        }
        if self.is_fast {
            config.insert("service_tier".to_owned(), json!("fast"));
            let features = config.entry("features").or_insert_with(|| json!({}));
            if !features.is_object() {
                *features = json!({});
            }
            features["fast_mode"] = json!(true);
        }
        let config = Value::Object(config).to_string();
        (Some((CODEX_CONFIG, config)), wrong)
    }

    /// What is told in the session, as its key and value. A run goes on when the
    /// program does not take how hard it should think: not every model has that.
    pub(super) fn options(&self) -> Vec<(&'static str, String)> {
        let model = self.model.clone().filter(|_| self.program == "kimi");
        let effort = self.effort.clone().filter(|_| self.program == "claude");
        let model = model.map(|model| ("model", model));
        let effort = effort.map(|effort| ("effort", effort));
        model.into_iter().chain(effort).collect()
    }

    /// Whose models it works with, as the same program says on the command line.
    fn provider(&self) -> &str {
        match self.program.as_str() {
            "claude" => "anthropic",
            "codex" => "openai",
            "gemini" => "google",
            "kimi" => "moonshot",
            other => other,
        }
    }

    /// The model a session begins with, if it says so. Codex adds how hard it
    /// thinks, as in `gpt-6-sol[high]`.
    pub(super) fn model_of(&self, session: &Value) -> Option<String> {
        let said = self.said_by(session);
        // Claude takes another when it does not know the one it was told. It can
        // also say a name of its list, as `opus`.
        let is_sure = self.program == "claude"
            && said
                .as_ref()
                .is_some_and(|said| said.starts_with("claude-"));
        if is_sure {
            return said;
        }
        self.model.clone().or(said)
    }

    fn said_by(&self, session: &Value) -> Option<String> {
        let options = session["configOptions"].as_array();
        let option = options.and_then(|all| all.iter().find(|one| one["id"] == "model"));
        let said = session["models"]["currentModelId"].as_str();
        let said = said.or_else(|| option?["currentValue"].as_str())?.trim();
        let said = match self.program.as_str() {
            "codex" => said.split('[').next()?,
            _ => said,
        };
        validate_model(said).is_ok().then(|| said.to_owned())
    }

    /// What a run used so far. `left` is what was told last of the session.
    pub(super) fn usage(
        &self,
        model: Option<&str>,
        (tokens, cost): (Option<Tokens>, Option<f64>),
        left: &Value,
        complete: bool,
    ) -> Value {
        let is_told = tokens.is_some();
        let tokens = tokens.unwrap_or_default();
        let input = tokens.input.map(|input| {
            // As the command line counts it, too.
            input.saturating_add(tokens.written.unwrap_or(0))
        });
        let mut usage = usage_value(&UsageFields {
            provider: self.provider().to_owned(),
            model: model.map(str::to_owned),
            input_tokens: input,
            output_tokens: tokens.output,
            cached_input_tokens: tokens.cached,
            cache_creation_input_tokens: tokens.written,
            reasoning_tokens: tokens.thought,
            cost_usd: cost,
            complete,
            ..UsageFields::default()
        });
        for key in ["used", "size"] {
            if !left[key].is_null() {
                usage[key] = left[key].clone();
            }
        }
        if self.is_fast {
            usage["serviceTier"] = json!("fast");
        } else if let Some(tier) = &self.tier {
            usage["serviceTier"] = json!(tier);
        }
        // It tells what the last request to its model used, not all of the turn
        // (`codex-acp` 1.6).
        if self.program == "codex" && is_told {
            usage["usageBasis"] = json!("last_request");
        }
        usage
    }
}

/// Tokens of one turn. What came from the cache is not part of the input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tokens {
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    written: Option<u64>,
    thought: Option<u64>,
}

impl Tokens {
    /// From the answer to a prompt, or from what Claude adds to its notices.
    pub(super) fn read(said: &Value) -> Option<Self> {
        let count = |keys: [&str; 2]| keys.iter().find_map(|key| token_count(&said[*key]));
        let tokens = Self {
            input: count(["inputTokens", "input_tokens"]),
            output: count(["outputTokens", "output_tokens"]),
            cached: count(["cachedReadTokens", "cache_read_input_tokens"]),
            written: count(["cachedWriteTokens", "cache_creation_input_tokens"]),
            thought: count(["thoughtTokens", "thought_tokens"]),
        };
        (tokens.input.is_some() || tokens.output.is_some()).then_some(tokens)
    }
}

/// Dollars that a session cost since its program started.
pub(super) fn cost_of(said: &Value) -> Option<f64> {
    let cost = &said["cost"];
    let is_dollars = match cost["currency"].as_str() {
        Some(currency) => currency.trim().eq_ignore_ascii_case("usd"),
        None => cost["currency"].is_null(),
    };
    let amount = cost["amount"].as_f64().filter(|_| is_dollars)?;
    (amount.is_finite() && amount >= 0.0).then_some(amount)
}

/// What a turn cost, when the session had cost so much `before` it. It has less
/// when the program began to count anew.
pub(super) fn cost_since(before: Option<f64>, now: f64) -> f64 {
    match before {
        Some(before) if before <= now => now - before,
        _ => now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(vendor: &str, config: Value) -> Choices {
        Choices::of(vendor, config.as_object().unwrap())
    }

    fn env(all: &[(&str, &str)]) -> BTreeMap<String, String> {
        let all = all.iter();
        all.map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn each_program_is_told_its_model_in_its_own_way() {
        let opus = of(
            "claude_local",
            json!({ "model": "claude-opus-5-5", "effort": "high" }),
        );
        let said = (
            Some(("ANTHROPIC_MODEL", "claude-opus-5-5".to_owned())),
            None,
        );
        assert_eq!(opus.env(&env(&[("ANTHROPIC_MODEL", " ")])), said);
        assert_eq!(opus.env(&env(&[("ANTHROPIC_MODEL", "mine")])), (None, None));
        assert_eq!(opus.options(), [("effort", "high".to_owned())]);

        let flash = of("gemini_local", json!({ "model": "gemini-3-flash" }));
        let said = (Some(("GEMINI_MODEL", "gemini-3-flash".to_owned())), None);
        assert_eq!(flash.env(&env(&[])), said);
        assert_eq!(
            of("gemini_local", json!({ "model": "auto" })).env(&env(&[])),
            (None, None)
        );

        let kimi = of("kimi_local", json!({ "model": "k3", "effort": "low" }));
        assert_eq!(kimi.options(), [("model", "k3".to_owned())]);
        let said = Some(("KIMI_MODEL_THINKING_EFFORT", "low".to_owned()));
        assert_eq!(kimi.env(&env(&[])), (said, None));
        let usual = of("kimi_local", json!({ "model": USUAL_OF_KIMI }));
        assert!(usual.options().is_empty());
        // This one takes nothing.
        let grok = of("grok_local", json!({ "model": "grok-5", "effort": "low" }));
        assert!(grok.options().is_empty() && grok.env(&env(&[])).0.is_none());
    }

    #[test]
    fn codex_keeps_what_was_configured() {
        let codex = of(
            "codex_local",
            json!({ "model": "gpt-6-sol", "modelReasoningEffort": "high", "fastMode": true }),
        );
        let there = env(&[(CODEX_CONFIG, r#"{"features":{"a":1},"model":"x","b":2}"#)]);
        let (Some((_, said)), None) = codex.env(&there) else {
            panic!("it should be told");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&said).unwrap(),
            json!({
                "b": 2, "model": "gpt-6-sol", "model_reasoning_effort": "high",
                "service_tier": "fast", "features": { "a": 1, "fast_mode": true },
            })
        );
        let (said, wrong) = codex.env(&env(&[(CODEX_CONFIG, "[]")]));
        assert!(said.is_some() && wrong.is_some());
        let bare = of("codex_local", json!({}));
        assert_eq!(bare.env(&there), (None, None));
    }

    #[test]
    fn what_its_variables_say_goes_before_its_settings() {
        let mut opus = of("claude_local", json!({ "model": "claude-opus-5-5" }));
        opus.learn(&env(&[("ANTHROPIC_MODEL", "claude-haiku-5-5")]));
        assert_eq!(opus.model.as_deref(), Some("claude-haiku-5-5"));
        let took = json!({ "models": { "currentModelId": "claude-sonnet-5-5" } });
        assert_eq!(opus.model_of(&took).as_deref(), Some("claude-sonnet-5-5"));
        let listed = json!({ "models": { "currentModelId": "default" } });
        assert_eq!(opus.model_of(&listed).as_deref(), Some("claude-haiku-5-5"));
        let mut codex = of("codex_local", json!({}));
        codex.learn(&env(&[(CODEX_CONFIG, r#"{"service_tier":"priority"}"#)]));
        let told = codex.usage(None, (None, None), &Value::Null, true);
        assert_eq!(told["serviceTier"], "priority");
    }

    #[test]
    fn the_model_of_a_session_is_known() {
        let bare = of("codex_local", json!({}));
        let session = json!({ "models": { "currentModelId": "gpt-6-sol[high]" } });
        assert_eq!(bare.model_of(&session).as_deref(), Some("gpt-6-sol"));
        let session = json!({ "configOptions": [
            { "id": "mode", "currentValue": "x" }, { "id": "model", "currentValue": "gpt-6-luna" },
        ] });
        assert_eq!(bare.model_of(&session).as_deref(), Some("gpt-6-luna"));
        assert_eq!(bare.model_of(&json!({})), None);
        let set = of("codex_local", json!({ "model": "gpt-6-astra" }));
        assert_eq!(set.model_of(&session).as_deref(), Some("gpt-6-astra"));
    }

    #[test]
    fn a_turn_is_told_as_on_the_command_line() {
        let claude = of("claude_local", json!({ "model": "claude-opus-5-5" }));
        let tokens = Tokens::read(&json!({
            "inputTokens": 10, "outputTokens": 5, "cachedReadTokens": 3, "cachedWriteTokens": 4,
        }));
        let told = claude.usage(
            Some("claude-opus-5-5"),
            (tokens, Some(0.25)),
            &Value::Null,
            true,
        );
        assert_eq!(
            told,
            json!({
                "provider": "anthropic", "model": "claude-opus-5-5", "inputTokens": 14,
                "outputTokens": 5, "cachedInputTokens": 3, "cacheCreationInputTokens": 4,
                "costUsd": 0.25, "amountSubCents": 250_000_000, "complete": true,
            })
        );
        assert_eq!(Tokens::read(&json!({ "cachedReadTokens": 3 })), None);
        let codex = of("codex_local", json!({}));
        let told = |tokens| codex.usage(None, (tokens, None), &Value::Null, true);
        assert_eq!(told(tokens)["usageBasis"], "last_request");
        assert!(told(None).get("usageBasis").is_none());
    }

    #[test]
    fn only_dollars_are_costs() {
        for (said, is) in [
            (json!({ "amount": 0.5, "currency": "usd" }), Some(0.5)),
            (json!({ "amount": 0.5 }), Some(0.5)),
            (json!({ "amount": 0.5, "currency": "EUR" }), None),
            (json!({ "amount": -1 }), None),
            (json!(0.5), None),
        ] {
            assert_eq!(cost_of(&json!({ "cost": said })), is, "{said}");
        }
        assert_eq!(cost_since(None, 0.5), 0.5);
        assert_eq!(cost_since(Some(0.25), 0.5), 0.25);
        // It counts anew.
        assert_eq!(cost_since(Some(0.75), 0.5), 0.5);
    }
}
