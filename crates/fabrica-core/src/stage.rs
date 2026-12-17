use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Canonical Issue Agent reasoning stages defined in ADRs 0002 and 0003.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Readiness,
    Implementation,
    Review,
    Feedback,
    CiFix,
    ConflictResolution,
    Followup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMode {
    ReadOnly,
    ReadWrite,
}

impl Stage {
    pub const ALL: [Self; 7] = [
        Self::Readiness,
        Self::Implementation,
        Self::Review,
        Self::Feedback,
        Self::CiFix,
        Self::ConflictResolution,
        Self::Followup,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Readiness => "readiness",
            Self::Implementation => "implementation",
            Self::Review => "review",
            Self::Feedback => "feedback",
            Self::CiFix => "ci_fix",
            Self::ConflictResolution => "conflict_resolution",
            Self::Followup => "followup",
        }
    }

    pub const fn env_suffix(self) -> &'static str {
        match self {
            Self::Readiness => "READINESS",
            Self::Implementation => "IMPLEMENTATION",
            Self::Review => "REVIEW",
            Self::Feedback => "FEEDBACK",
            Self::CiFix => "CI_FIX",
            Self::ConflictResolution => "CONFLICT_RESOLUTION",
            Self::Followup => "FOLLOWUP",
        }
    }

    pub const fn workspace_mode(self) -> WorkspaceMode {
        match self {
            Self::Readiness | Self::Review | Self::Followup => WorkspaceMode::ReadOnly,
            Self::Implementation | Self::Feedback | Self::CiFix | Self::ConflictResolution => {
                WorkspaceMode::ReadWrite
            }
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown stage '{0}'")]
pub struct ParseStageError(pub String);

impl FromStr for Stage {
    type Err = ParseStageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "readiness" => Ok(Self::Readiness),
            "implementation" => Ok(Self::Implementation),
            "review" => Ok(Self::Review),
            "feedback" => Ok(Self::Feedback),
            "ci_fix" => Ok(Self::CiFix),
            "conflict_resolution" => Ok(Self::ConflictResolution),
            "followup" => Ok(Self::Followup),
            _ => Err(ParseStageError(s.to_string())),
        }
    }
}

/// Copilot contracts include auxiliary read-only planners without extending the
/// seven-stage feature-delivery state machine or its telemetry classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningStage {
    Decomposition,
    DecompositionCritique,
    #[serde(untagged)]
    Delivery(Stage),
}

impl ReasoningStage {
    pub fn all() -> impl Iterator<Item = Self> {
        Stage::ALL
            .into_iter()
            .map(Self::Delivery)
            .chain([Self::Decomposition, Self::DecompositionCritique])
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delivery(stage) => stage.as_str(),
            Self::Decomposition => "decomposition",
            Self::DecompositionCritique => "decomposition_critique",
        }
    }

    pub const fn workspace_mode(self) -> WorkspaceMode {
        match self {
            Self::Delivery(stage) => stage.workspace_mode(),
            Self::Decomposition | Self::DecompositionCritique => WorkspaceMode::ReadOnly,
        }
    }
}

impl From<Stage> for ReasoningStage {
    fn from(stage: Stage) -> Self {
        Self::Delivery(stage)
    }
}

impl PartialEq<Stage> for ReasoningStage {
    fn eq(&self, other: &Stage) -> bool {
        *self == Self::Delivery(*other)
    }
}

impl From<ReasoningStage> for StageId {
    fn from(stage: ReasoningStage) -> Self {
        Self(stage.as_str().to_owned())
    }
}

impl FromStr for ReasoningStage {
    type Err = ParseStageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "decomposition" => Ok(Self::Decomposition),
            "decomposition_critique" => Ok(Self::DecompositionCritique),
            _ => s.parse().map(Self::Delivery),
        }
    }
}

impl fmt::Display for ReasoningStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validation error returned when constructing a [`StageId`] that does not match
/// `^[a-z][a-z0-9_]*$`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid stage identifier '{0}': must match ^[a-z][a-z0-9_]*$")]
pub struct InvalidStageIdError(pub String);

/// Validated open-ended stage identifier for telemetry events, fleet state, and API DTOs.
///
/// Accepts lowercase `snake_case` identifiers matching `^[a-z][a-z0-9_]*$`, including all
/// built-in [`Stage`] variants as well as future or custom workflow stages (for example,
/// `security_scan` or `design_critique`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(value_type = String, pattern = "^[a-z][a-z0-9_]*$"))]
#[serde(try_from = "String", into = "String")]
pub struct StageId(String);

impl StageId {
    /// Validates and constructs a [`StageId`] matching `^[a-z][a-z0-9_]*$`.
    pub fn new(raw: impl Into<String>) -> Result<Self, InvalidStageIdError> {
        let s = raw.into();
        if Self::is_valid(&s) {
            Ok(Self(s))
        } else {
            Err(InvalidStageIdError(s))
        }
    }

    /// Returns the canonical `merge` stage identifier for Stage 6 merge/handoff
    /// orchestration intervals.
    pub fn merge() -> Self {
        Self("merge".to_string())
    }

    /// Returns `true` if `s` matches `^[a-z][a-z0-9_]*$`.
    pub fn is_valid(s: &str) -> bool {
        let mut bytes = s.bytes();
        let Some(first) = bytes.next() else {
            return false;
        };
        if !first.is_ascii_lowercase() {
            return false;
        }
        bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }

    /// Maps this identifier back to a built-in 7-stage [`Stage`] variant when it matches one.
    pub fn as_known_stage(&self) -> Option<Stage> {
        Stage::from_str(&self.0).ok()
    }
}

impl From<Stage> for StageId {
    fn from(stage: Stage) -> Self {
        Self(stage.as_str().to_string())
    }
}

impl From<StageId> for String {
    fn from(id: StageId) -> Self {
        id.0
    }
}

impl TryFrom<String> for StageId {
    type Error = InvalidStageIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for StageId {
    type Error = InvalidStageIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for StageId {
    type Err = InvalidStageIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl AsRef<str> for StageId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for StageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<Stage> for StageId {
    fn eq(&self, other: &Stage) -> bool {
        self.0 == other.as_str()
    }
}

impl PartialEq<str> for StageId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for StageId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_id_accepts_all_builtin_stages_and_custom_stages() {
        for stage in Stage::ALL {
            let id = StageId::from(stage);
            assert_eq!(id.as_str(), stage.as_str());
            assert_eq!(id.as_known_stage(), Some(stage));
            assert_eq!(id, stage);
            let json = serde_json::to_string(&id).unwrap();
            let parsed: StageId = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, id);
        }

        for custom in ["security_scan", "design_critique", "soak_v2", "a", "a_0_b"] {
            let id = StageId::new(custom).expect("valid custom stage id");
            assert_eq!(id.as_str(), custom);
            assert_eq!(id.as_known_stage(), None);
            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(json, format!("\"{custom}\""));
            let parsed: StageId = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, id);
        }

        let merge_id = StageId::merge();
        assert_eq!(merge_id.as_str(), "merge");
        assert_eq!(merge_id, "merge");
        assert_eq!(merge_id.as_known_stage(), None);
        let merge_json = serde_json::to_string(&merge_id).unwrap();
        assert_eq!(merge_json, "\"merge\"");
        assert_eq!(
            serde_json::from_str::<StageId>(&merge_json).unwrap(),
            merge_id
        );
    }

    #[test]
    fn stage_id_rejects_invalid_identifiers_and_bad_json() {
        for invalid in [
            "",
            "Review",
            "UPPER",
            "1stage",
            "_leading",
            "design-critique",
            "with space",
            " trailing",
            "trailing ",
            "stage.name",
        ] {
            assert!(
                StageId::new(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
            let json = serde_json::to_string(invalid).unwrap();
            assert!(
                serde_json::from_str::<StageId>(&json).is_err(),
                "expected JSON {json} to fail deserialization"
            );
        }
    }
}
