//! Non-secret application preferences. Credentials belong to a separate boundary.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationMode {
    Standard,
    Expert,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationLanguage {
    English,
    German,
}

/// A complete replacement: missing fields, unknown fields and invalid values
/// are rejected rather than silently changing other preferences.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationSettings {
    pub mode: ApplicationMode,
    pub language: ApplicationLanguage,
}

impl Default for ApplicationSettings {
    fn default() -> Self {
        Self {
            mode: ApplicationMode::Standard,
            language: ApplicationLanguage::English,
        }
    }
}
