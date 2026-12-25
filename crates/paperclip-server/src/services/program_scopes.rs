//! What a program may do (P53; TS `clientScopesSchema` and the patterns in
//! `services/headless-common.ts`): actions such as `agents.connect` or
//! `issues.*`, and channels such as `team/*`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// None of a kind is no limit, an empty list allows nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Scopes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) channels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) actions: Option<Vec<String>>,
}

impl fmt::Display for Scopes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::json!(self).to_string())
    }
}

impl Scopes {
    /// From the settings of a new key. What is not known here is refused, as
    /// it would look like a limit and be none.
    pub(crate) fn said(said: &Map<String, Value>) -> Result<Self, String> {
        if let Some(name) = said
            .keys()
            .find(|name| !["channels", "actions"].contains(&name.as_str()))
        {
            return Err(format!("unknown board key scope {name:?}"));
        }
        // Else a limit that got lost on the way would be none.
        if let Some((name, _)) = said.iter().find(|(_, value)| value.is_null()) {
            return Err(format!("scopes.{name} must be a list of names"));
        }
        Self::read(&Value::Object(said.clone()))
            .ok_or_else(|| "scopes.channels and scopes.actions must be lists of names".to_owned())
    }

    fn read(value: &Value) -> Option<Self> {
        let scopes: Self = value
            .is_object()
            .then(|| serde_json::from_value(value.clone()).ok())
            .flatten()?;
        let all = [&scopes.channels, &scopes.actions];
        let is_named = all
            .into_iter()
            .flatten()
            .flatten()
            .all(|one| !one.is_empty());
        is_named.then_some(scopes)
    }

    /// As a key has them. `Ok(None)` is the plain list of other keys, and what
    /// cannot be read allows nothing.
    pub(crate) fn stored(text: &str) -> Result<Option<Self>, ()> {
        if !text.trim_start().starts_with('{') {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(text).map_err(|_| ())?;
        Self::read(&value).map(Some).ok_or(())
    }

    /// From the header of a request.
    pub(crate) fn sent(text: &str) -> Result<Self, &'static str> {
        let value: Value = serde_json::from_str(text)
            .map_err(|_| "Malformed X-Paperclip-Actor-Scopes header JSON")?;
        Self::read(&value).ok_or("Invalid X-Paperclip-Actor-Scopes header")
    }

    /// Whether it allows less than everything.
    pub(crate) fn is_narrow(&self) -> bool {
        self.channels.is_some()
            || self
                .actions
                .as_ref()
                .is_some_and(|all| !all.iter().any(|one| one.trim() == "*"))
    }

    pub(crate) fn allows(&self, action: &str) -> bool {
        self.actions
            .as_ref()
            .is_none_or(|all| all.iter().any(|one| is_action_in(action, one)))
    }

    pub(crate) fn allows_channel(&self, path: &str) -> bool {
        self.channels
            .as_ref()
            .is_none_or(|all| all.iter().any(|one| covers_channels(one, path)))
    }
}

/// What both allow: a request can ask for less than its key has, never for
/// more.
pub(crate) fn both(key: Option<Scopes>, sent: Option<Scopes>) -> Option<Scopes> {
    let (key, sent) = match (key, sent) {
        (Some(key), Some(sent)) => (key, sent),
        (one, other) => return one.or(other),
    };
    let less =
        |key: Option<Vec<String>>, sent: Option<Vec<String>>, covers: Covers| match (key, sent) {
            (Some(key), Some(sent)) => Some(
                sent.into_iter()
                    .filter(|one| key.iter().any(|allowed| covers(allowed, one)))
                    .collect(),
            ),
            (one, other) => one.or(other),
        };
    Some(Scopes {
        channels: less(key.channels, sent.channels, covers_channels),
        actions: less(key.actions, sent.actions, covers_actions),
    })
}

type Covers = fn(&str, &str) -> bool;

fn is_action_in(action: &str, pattern: &str) -> bool {
    let (action, pattern) = (action.to_lowercase(), pattern.trim().to_lowercase());
    match pattern.strip_suffix('*') {
        Some(begins) => action.starts_with(begins),
        None => action == pattern,
    }
}

fn covers_actions(allowed: &str, asked: &str) -> bool {
    let (allowed, asked) = (allowed.trim().to_lowercase(), asked.trim().to_lowercase());
    match (allowed.strip_suffix('*'), asked.strip_suffix('*')) {
        (Some(allowed), Some(asked)) => asked.starts_with(allowed),
        (None, Some(_)) => false,
        (_, None) => is_action_in(&asked, &allowed),
    }
}

enum Channels {
    All,
    One(String),
    /// One and all below it.
    From(String),
}

fn channels(pattern: &str) -> Channels {
    let name = pattern.trim().to_lowercase();
    let name = name.strip_prefix('#').unwrap_or(&name);
    if ["*", "**"].contains(&name) {
        return Channels::All;
    }
    match name.strip_suffix("/*").or_else(|| name.strip_suffix('/')) {
        Some(above) => Channels::From(above.to_owned()),
        None => Channels::One(name.to_owned()),
    }
}

fn covers_channels(allowed: &str, asked: &str) -> bool {
    match (channels(allowed), channels(asked)) {
        (Channels::All, _) => true,
        (_, Channels::All) | (Channels::One(_), Channels::From(_)) => false,
        (Channels::One(allowed), Channels::One(asked)) => allowed == asked,
        (Channels::From(allowed), Channels::One(asked) | Channels::From(asked)) => {
            let below = asked.strip_prefix(&allowed);
            below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn scopes(value: Value) -> Scopes {
        Scopes::read(&value).unwrap()
    }

    #[test]
    fn patterns_say_which_actions() {
        let some = scopes(json!({ "actions": ["issues.*", "Agents.Connect"] }));
        assert!(some.allows("issues.create") && some.allows("agents.connect"));
        assert!(!some.allows("agents.create") && !some.allows("issue"));
        assert!(some.is_narrow());
        assert!(scopes(json!({})).allows("anything"));
        assert!(!scopes(json!({ "actions": [] })).allows("anything"));
        assert!(!scopes(json!({ "actions": ["a", "*"] })).is_narrow());
        assert!(scopes(json!({ "channels": ["*"] })).is_narrow());
        let team = scopes(json!({ "channels": ["#team/*"] }));
        assert!(team.allows_channel("team") && team.allows_channel("team/build"));
        assert!(!team.allows_channel("teams") && !team.allows_channel("ops"));
        assert!(!scopes(json!({ "channels": [] })).allows_channel("team"));
    }

    #[test]
    fn a_request_gets_no_more_than_its_key_has() {
        let key = scopes(json!({ "actions": ["issues.*"], "channels": ["team/*", "#ops"] }));
        let asked = scopes(json!({
            "actions": ["issues.read", "issues.c*", "agents.connect", "*", "iss*"],
            "channels": ["team", "team/a/*", "teams", "ops", "ops/*", "*"],
        }));
        let got = both(Some(key.clone()), Some(asked)).unwrap();
        assert_eq!(got.actions.unwrap(), ["issues.read", "issues.c*"]);
        assert_eq!(got.channels.unwrap(), ["team", "team/a/*", "ops"]);
        assert_eq!(both(Some(key.clone()), None), Some(key.clone()));
        let nothing = Some(Scopes::default());
        assert_eq!(both(Some(key.clone()), nothing), Some(key));
        assert_eq!(both(None, None), None);
        assert!(!covers_channels("/*", "team"), "nothing is below no name");
        let all = scopes(json!({ "channels": ["*"], "actions": ["*"] }));
        let same = both(Some(all.clone()), Some(all.clone()));
        assert_eq!(same, Some(all));
    }

    #[test]
    fn what_cannot_be_read_is_no_scope() {
        assert_eq!(Scopes::stored(r#"["write"]"#), Ok(None));
        assert_eq!(Scopes::stored(r#"{"actions":"x"}"#), Err(()));
        assert_eq!(Scopes::stored("{"), Err(()));
        assert!(Scopes::sent("[]").is_err());
        assert!(Scopes::sent(r#"{"actions":[""]}"#).is_err());
        let unknown = json!({ "projects": ["x"] });
        assert!(Scopes::said(unknown.as_object().unwrap()).is_err());
        let lost = json!({ "actions": null });
        assert!(Scopes::said(lost.as_object().unwrap()).is_err());
        let known = json!({ "actions": ["x"] });
        let known = Scopes::said(known.as_object().unwrap()).unwrap();
        assert_eq!(Scopes::stored(&known.to_string()), Ok(Some(known)));
    }
}
