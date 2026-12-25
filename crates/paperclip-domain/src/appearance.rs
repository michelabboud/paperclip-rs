//! How an agent looks (P31; TS `packages/shared/src/agent-appearance.ts`):
//! a drawn character in one of several palettes, or a picture of its own.

use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const CHARACTER_VERSION: &str = "cap-v1";
/// Those an agent can have. Their order chooses for agents that never had one.
pub const PALETTES: [&str; 17] = [
    "bubblegum-sky",
    "pink-lemonade",
    "orchid-peach",
    "coral-mint",
    "lime-lagoon",
    "arctic-blue",
    "solar-flare",
    "violet-ember",
    "deep-tide",
    "coral-current",
    "golden-hour",
    "tangerine-cobalt",
    "electric-grove",
    "flamingo-jade",
    "cherry-pop",
    "turquoise-cherry",
    "ultraviolet-tide",
];
const SCHEMA_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Appearance {
    schema_version: u8,
    character_version: &'static str,
    palette_id: &'static str,
    /// An uploaded picture, which is shown instead of the character.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_avatar_asset_id: Option<Uuid>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self::with_palette(PALETTES[0])
    }
}

impl<'de> Deserialize<'de> for Appearance {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let said = Value::deserialize(from)?;
        Self::parse(&said).ok_or_else(|| D::Error::custom("no appearance of an agent"))
    }
}

impl Appearance {
    const fn with_palette(palette_id: &'static str) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            character_version: CHARACTER_VERSION,
            palette_id,
            custom_avatar_asset_id: None,
        }
    }

    /// What somebody says, if it is exactly an appearance.
    pub fn parse(said: &Value) -> Option<Self> {
        let said = said.as_object()?;
        let known = [
            "schemaVersion",
            "characterVersion",
            "paletteId",
            "customAvatarAssetId",
        ];
        let is_known = said.keys().all(|key| known.contains(&key.as_str()));
        let is_version = said.get("schemaVersion")?.as_u64() == Some(SCHEMA_VERSION.into())
            && said.get("characterVersion")? == CHARACTER_VERSION;
        if !is_known || !is_version {
            return None;
        }
        let palette = said.get("paletteId")?.as_str()?;
        let palette = PALETTES.into_iter().find(|known| *known == palette)?;
        let custom = match said.get("customAvatarAssetId") {
            None => None,
            Some(id) => Some(Uuid::parse_str(id.as_str()?).ok()?),
        };
        Some(Self::with_palette(palette).with_picture(custom))
    }

    /// Of an agent, by what is saved of it. One that has none looks as its id
    /// says, always the same.
    pub fn of(saved: Option<&str>, agent: Uuid) -> Self {
        let saved = saved.and_then(|saved| serde_json::from_str(saved).ok());
        saved.unwrap_or_else(|| {
            let id = agent.to_string();
            let sum = id.bytes().fold(0, |sum, byte| {
                (sum * 31 + usize::from(byte)) % PALETTES.len()
            });
            Self::with_palette(PALETTES[sum])
        })
    }

    /// For a new agent.
    pub fn random() -> Self {
        let number = Uuid::new_v4().as_u128() % PALETTES.len() as u128;
        Self::with_palette(PALETTES[usize::try_from(number).unwrap_or_default()])
    }

    /// The character, without a picture of its own.
    pub fn character(&self) -> Self {
        Self::with_palette(self.palette_id)
    }

    /// The same character with this picture before it, or with none.
    pub fn with_picture(&self, asset: Option<Uuid>) -> Self {
        Self {
            custom_avatar_asset_id: asset,
            ..self.character()
        }
    }

    /// Where its picture is.
    pub fn avatar_url(&self) -> String {
        match self.custom_avatar_asset_id {
            Some(asset) => format!("/api/assets/{asset}/content"),
            None => format!(
                "/api/agent-avatars/{CHARACTER_VERSION}/{}/rest.png?size=512&scale=1",
                self.palette_id
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn said(palette: &str) -> Value {
        json!({ "schemaVersion": 1, "characterVersion": "cap-v1", "paletteId": palette })
    }

    #[test]
    fn only_a_known_appearance_is_one() {
        let one = Appearance::parse(&said("deep-tide")).unwrap();
        assert_eq!(serde_json::to_value(&one).unwrap(), said("deep-tide"));
        assert_eq!(
            one.avatar_url(),
            "/api/agent-avatars/cap-v1/deep-tide/rest.png?size=512&scale=1"
        );
        let id = "22222222-2222-4222-8222-222222222222";
        let mut custom = said("deep-tide");
        custom["customAvatarAssetId"] = json!(id);
        let own = Appearance::parse(&custom).unwrap();
        assert_eq!(own.avatar_url(), format!("/api/assets/{id}/content"));
        assert_eq!(own.character(), one);
        assert_eq!(serde_json::from_value::<Appearance>(custom).unwrap(), own);

        let with = |key: &str, value: Value| {
            let mut said = said("deep-tide");
            said[key] = value;
            said
        };
        for wrong in [
            said("muted-dream"),
            with("schemaVersion", json!(2)),
            with("characterVersion", json!("cap-v2")),
            with("customAvatarAssetId", json!("https://example.test/a")),
            with("customAvatarAssetId", Value::Null),
            with("more", json!(1)),
            json!({}),
            Value::Null,
        ] {
            assert_eq!(Appearance::parse(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn an_agent_without_one_always_looks_the_same() {
        let agent = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        let first = Appearance::of(None, agent);
        assert_eq!(Appearance::of(None, agent), first);
        assert_eq!(Appearance::of(Some("{}"), agent), first);
        // As the original says: `legacyAgentAppearance`.
        assert_eq!(first.palette_id, LEGACY);
        let saved = said("cherry-pop").to_string();
        assert_eq!(Appearance::of(Some(&saved), agent).palette_id, "cherry-pop");
    }

    const LEGACY: &str = "arctic-blue";
}
