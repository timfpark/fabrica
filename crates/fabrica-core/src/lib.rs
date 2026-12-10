pub mod config;
pub mod diagnostics;
pub mod http;
pub mod routing;
pub mod secret;
pub mod stage;
pub mod worktree;

pub const SUPPORTED_CONFIG_VERSION: u32 = 1;
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;
