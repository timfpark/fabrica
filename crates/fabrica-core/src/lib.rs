pub mod agent;
pub mod attempt;
pub mod backlog;
pub mod backlog_lock;
pub mod config;
pub mod convergence;
pub mod copilot;
pub mod diagnostics;
pub mod http;
pub mod output;
pub mod prompt;
pub mod routing;
pub mod secret;
pub mod stage;
pub mod telemetry;
pub mod worktree;

pub const SUPPORTED_CONFIG_VERSION: u32 = 1;
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;
