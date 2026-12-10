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
