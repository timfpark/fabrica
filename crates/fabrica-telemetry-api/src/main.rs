#[cfg(feature = "embed-ui")]
mod embedded_ui;
mod webhook;

use clap::{Args, Parser, Subcommand};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry_api::TelemetryStore;
use fabrica_github::timeline::HttpGitHubTimelineClient;
use fabrica_telemetry::{
    DEFAULT_ACTIVE_POLL_INTERVAL_SECONDS, DEFAULT_BACKLOG_LABEL, DEFAULT_HEARTBEAT_INTERVAL,
    DEFAULT_REPLAY_WINDOW, DEFAULT_SWEEP_INTERVAL_SECONDS, GitHubTimelineReconciler,
    GitHubWebhookReceiver, NoopRepoSyncStatusProvider, ReconcilerConfig, TelemetryAuthConfig,
    TelemetryEventHub, TelemetryServerConfig, build_telemetry_router, openapi_json,
};
use fabrica_telemetry_postgres::{PostgresStoreConfig, PostgresTelemetryStore};
use fabrica_telemetry_sqlite::{SqliteStoreConfig, SqliteTelemetryStore};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8080";
const DEFAULT_DATABASE_URL: &str = "./fabrica-telemetry.db";
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(
    name = "fabrica-telemetry-api",
    version,
    about = "Fabrica observability telemetry API server, healthcheck probe, and OpenAPI generator"
)]
struct Cli {
    #[command(flatten)]
    serve: ServeArgs,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Probe the local /v1/health endpoint and exit 0 on HTTP 200 (for container HEALTHCHECK).
    Healthcheck(HealthcheckArgs),

    /// Emit the deterministic `OpenAPI` 3.1.0 JSON specification.
    Openapi(OpenapiArgs),
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// TCP socket address to bind (default: 127.0.0.1:8080).
    #[arg(long, env = "FABRICA_TELEMETRY_BIND", default_value = DEFAULT_BIND_ADDR)]
    bind: SocketAddr,

    /// Storage backend URL: SQLite file path / sqlite://... (default) or postgres:// / postgresql://.
    #[arg(
        long,
        env = "FABRICA_TELEMETRY_DATABASE_URL",
        default_value = DEFAULT_DATABASE_URL,
        hide_env_values = true
    )]
    database_url: String,

    /// Run pending database migrations and exit without starting the HTTP server.
    #[arg(long, conflicts_with = "no_migrate")]
    migrate_only: bool,

    /// Skip automatic database migrations on startup.
    #[arg(long, conflicts_with = "migrate_only")]
    no_migrate: bool,

    /// Allow binding non-loopback addresses without read-route authentication (for isolated
    /// loopback-published container networks; `FABRICA_TELEMETRY_INGEST_TOKEN` remains enforced
    /// on /v1/ingest/* whenever set).
    #[arg(long)]
    allow_insecure_no_auth: bool,

    /// Bearer token required on /v1/ingest/* routes (and fallback for read routes unless
    /// --allow-insecure-no-auth is set).
    #[arg(long, env = "FABRICA_TELEMETRY_INGEST_TOKEN", hide_env_values = true)]
    ingest_token: Option<String>,

    /// Optional distinct bearer token required on read-only /v1/* routes.
    #[arg(long, env = "FABRICA_TELEMETRY_READ_TOKEN", hide_env_values = true)]
    read_token: Option<String>,

    /// Disable embedded web UI serving (headless API-only mode).
    #[arg(long)]
    no_ui: bool,

    /// Enable or disable embedded web UI serving via environment variable (--no-ui takes precedence).
    #[arg(
        long,
        env = "FABRICA_TELEMETRY_UI_ENABLED",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    ui_enabled: bool,

    /// Comma-separated owner/name allowlist for GitHub timeline reconciliation.
    /// When omitted or empty, repositories are dynamically discovered from telemetry state.
    #[arg(long, env = "FABRICA_TELEMETRY_REPOS", value_delimiter = ',')]
    repos: Vec<String>,

    /// Override the read-only reconciler's GitHub API origin (HTTPS or loopback HTTP).
    #[arg(long, value_parser = fabrica_core::pool::validate_github_api_base_url)]
    github_api_base_url: Option<String>,

    #[command(flatten)]
    webhook: webhook::WebhookArgs,

    /// Active/handoff GitHub reconciliation poll interval in seconds.
    #[arg(long, default_value_t = DEFAULT_ACTIVE_POLL_INTERVAL_SECONDS)]
    reconciler_active_interval: u64,

    /// Recently-updated GitHub issue sweep interval in seconds.
    #[arg(long, default_value_t = DEFAULT_SWEEP_INTERVAL_SECONDS)]
    reconciler_sweep_interval: u64,

    /// Label identifying the central Backlog Issue excluded from `issue_lifecycles` reconciliation.
    #[arg(
        long,
        env = "FABRICA_TELEMETRY_BACKLOG_LABEL",
        default_value = DEFAULT_BACKLOG_LABEL
    )]
    backlog_label: String,

    /// Maximum number of missed events replayed on SSE `Last-Event-ID` reconnect before
    /// emitting `stream.resync_required` (default: 1000).
    #[arg(
        long,
        env = "FABRICA_TELEMETRY_STREAM_REPLAY_WINDOW",
        default_value_t = DEFAULT_REPLAY_WINDOW
    )]
    stream_replay_window: usize,

    /// Interval in milliseconds between SSE `stream.heartbeat` keep-alive frames (default: 15000).
    #[arg(
        long,
        env = "FABRICA_TELEMETRY_STREAM_HEARTBEAT_INTERVAL_MS",
        default_value_t = 15_000
    )]
    stream_heartbeat_interval_ms: u64,
}

#[derive(Debug, Args)]
struct HealthcheckArgs {
    /// Explicit health endpoint URL override (defaults to `http://127.0.0.1:<port>/v1/health`).
    #[arg(long)]
    url: Option<String>,

    /// Port to probe on 127.0.0.1 when --url is not provided.
    #[arg(long, env = "FABRICA_TELEMETRY_PORT")]
    port: Option<u16>,

    /// Request timeout in seconds.
    #[arg(long, default_value_t = 5)]
    timeout_secs: u64,
}

#[derive(Debug, Args)]
struct OpenapiArgs {
    /// Optional output file path; prints to stdout when omitted.
    #[arg(long, short)]
    output: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Healthcheck(args)) => run_healthcheck(&args, cli.serve.bind.port()).await,
        Some(Command::Openapi(args)) => run_openapi(&args),
        None => run_serve(cli.serve).await,
    }
}

fn run_openapi(args: &OpenapiArgs) -> ExitCode {
    let spec = openapi_json();
    if let Some(path) = &args.output {
        if let Err(err) = std::fs::write(path, spec) {
            eprintln!(
                "error: failed writing OpenAPI spec to '{}': {err}",
                path.display()
            );
            return ExitCode::FAILURE;
        }
    } else {
        print!("{spec}");
    }
    ExitCode::SUCCESS
}

async fn run_healthcheck(args: &HealthcheckArgs, default_port: u16) -> ExitCode {
    let url = args.url.clone().unwrap_or_else(|| {
        let port = args.port.unwrap_or(default_port);
        format!("http://127.0.0.1:{port}/v1/health")
    });

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(args.timeout_secs.max(1)))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            eprintln!("healthcheck failed to construct HTTP client: {err}");
            return ExitCode::FAILURE;
        }
    };

    match client.get(&url).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::OK => ExitCode::SUCCESS,
        Ok(resp) => {
            eprintln!("healthcheck failed: {url} returned HTTP {}", resp.status());
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("healthcheck failed: {url}: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_serve(args: ServeArgs) -> ExitCode {
    let mut redactor = SecretRedactor::new();
    let ingest_secret = args
        .ingest_token
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(SecretString::new);
    let read_secret = args
        .read_token
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(SecretString::new);

    if let Some(ref secret) = ingest_secret {
        redactor.register(secret);
    }
    if let Some(ref secret) = read_secret {
        redactor.register(secret);
    }
    redactor.register_url_credentials(&args.database_url);

    let auth_policy = if args.migrate_only {
        fabrica_telemetry::ResolvedAuthPolicy::default()
    } else {
        match (TelemetryAuthConfig {
            ingest_token: ingest_secret,
            read_token: read_secret,
            allow_insecure_no_auth: args.allow_insecure_no_auth,
        })
        .resolve(args.bind)
        {
            Ok(policy) => policy,
            Err(err) => {
                eprintln!("error: {}", redactor.redact(&err.to_string()));
                return ExitCode::FAILURE;
            }
        }
    };

    let auto_migrate = !args.no_migrate;
    let store: Arc<dyn TelemetryStore> =
        match open_store(&args.database_url, auto_migrate, &redactor).await {
            Ok(store) => store,
            Err(err) => {
                eprintln!("error: {}", redactor.redact(&err));
                return ExitCode::FAILURE;
            }
        };

    if args.migrate_only {
        match store.schema_version().await {
            Ok(version) => {
                eprintln!(
                    "fabrica-telemetry-api: migrations complete (backend={}, schema_version={version})",
                    store.backend_name()
                );
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("error: {}", redactor.redact(&err.to_string()));
                return ExitCode::FAILURE;
            }
        }
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    if let Err(err) = spawn_shutdown_signal_handler(shutdown_tx) {
        eprintln!("error: failed to install shutdown handler: {err}");
        return ExitCode::FAILURE;
    }

    let event_hub = TelemetryEventHub::new();

    let reconciliation =
        match prepare_reconciliation(Arc::clone(&store), &args, &mut redactor, event_hub.clone())
            .await
        {
            Ok(service) => service,
            Err(err) => {
                eprintln!("error: {}", redactor.redact(err));
                return ExitCode::FAILURE;
            }
        };

    let ui_requested = args.ui_enabled && !args.no_ui;
    #[cfg(feature = "embed-ui")]
    let ui_assets: Option<Arc<dyn fabrica_telemetry::UiAssetSource>> = if ui_requested {
        Some(Arc::new(embedded_ui::EmbeddedWebappAssets))
    } else {
        None
    };
    #[cfg(not(feature = "embed-ui"))]
    let ui_assets: Option<Arc<dyn fabrica_telemetry::UiAssetSource>> = None;

    let ui_enabled = ui_requested && ui_assets.is_some();
    let stream_heartbeat_interval = if args.stream_heartbeat_interval_ms == 0 {
        DEFAULT_HEARTBEAT_INTERVAL
    } else {
        Duration::from_millis(args.stream_heartbeat_interval_ms)
    };
    let router = build_telemetry_router(
        Arc::clone(&store),
        match &reconciliation.worker {
            Some(worker) => worker.clone(),
            None => Arc::new(NoopRepoSyncStatusProvider),
        },
        redactor.clone(),
        TelemetryServerConfig {
            auth: auth_policy,
            ui_enabled,
            ui_assets,
            stream_replay_window: args.stream_replay_window,
            stream_heartbeat_interval,
            event_hub: Some(event_hub),
            github_webhook: reconciliation.receiver,
            shutdown: Some(shutdown_rx.clone()),
        },
    );

    let listener = match TcpListener::bind(args.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!(
                "error: failed binding {}: {}",
                args.bind,
                redactor.redact(&err.to_string())
            );
            return ExitCode::FAILURE;
        }
    };

    let bound_addr = listener.local_addr().unwrap_or(args.bind);
    eprintln!(
        "fabrica-telemetry-api listening on http://{bound_addr} (backend={}, ui_enabled={ui_enabled})",
        store.backend_name()
    );

    let reconciler_handle = reconciliation
        .worker
        .map(|worker| tokio::spawn(worker.run_until_shutdown(shutdown_rx.clone())));
    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(wait_for_shutdown(shutdown_rx))
        .await;

    if let Some(handle) = reconciler_handle
        && handle.await.is_err()
    {
        eprintln!("error: GitHub timeline reconciler task failed");
        return ExitCode::FAILURE;
    }

    match serve_result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!(
                "error: server exited with failure: {}",
                redactor.redact(&err.to_string())
            );
            ExitCode::FAILURE
        }
    }
}

async fn open_store(
    database_url: &str,
    auto_migrate: bool,
    redactor: &SecretRedactor,
) -> Result<Arc<dyn TelemetryStore>, String> {
    let trimmed = database_url.trim();
    if trimmed.is_empty() {
        return Err("FABRICA_TELEMETRY_DATABASE_URL must not be empty".to_string());
    }

    let mut local_redactor = redactor.clone();
    local_redactor.register_url_credentials(trimmed);

    if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
        let config = PostgresStoreConfig::new(trimmed).with_run_migrations(auto_migrate);
        let store = PostgresTelemetryStore::connect(config)
            .await
            .map_err(|err| local_redactor.redact(&err.to_string()))?;
        return Ok(Arc::new(store));
    }

    if trimmed == ":memory:" || trimmed == "sqlite://:memory:" {
        let store = SqliteTelemetryStore::open_in_memory()
            .map_err(|err| local_redactor.redact(&err.to_string()))?;
        return Ok(Arc::new(store));
    }

    let sqlite_path = if let Some(rest) = trimmed.strip_prefix("sqlite://") {
        if rest.is_empty() {
            return Err("invalid sqlite:// URL: path must not be empty".to_string());
        }
        PathBuf::from(rest)
    } else if let Some((scheme, _)) = trimmed.split_once("://") {
        let is_valid_scheme = !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if is_valid_scheme {
            return Err(format!(
                "unsupported database URL scheme '{scheme}://'; expected sqlite://, file path, postgres://, or postgresql://"
            ));
        }
        return Err(
            "unsupported database URL scheme; expected sqlite://, file path, postgres://, or postgresql://"
                .to_string(),
        );
    } else {
        PathBuf::from(trimmed)
    };

    let config = SqliteStoreConfig::new(sqlite_path).with_auto_migrate(auto_migrate);
    let store = SqliteTelemetryStore::open_with_config(&config)
        .map_err(|err| local_redactor.redact(&err.to_string()))?;
    Ok(Arc::new(store))
}

#[derive(Default)]
struct Reconciliation {
    worker: Option<Arc<GitHubTimelineReconciler<dyn TelemetryStore, HttpGitHubTimelineClient>>>,
    receiver: Option<Arc<GitHubWebhookReceiver>>,
}

async fn prepare_reconciliation(
    store: Arc<dyn TelemetryStore>,
    args: &ServeArgs,
    redactor: &mut SecretRedactor,
    event_hub: TelemetryEventHub,
) -> Result<Reconciliation, &'static str> {
    let enabled = args.webhook.configured();
    let mut client = match HttpGitHubTimelineClient::from_env(redactor.clone()) {
        Ok(client) => client,
        Err(_) if enabled => {
            return Err("webhook recovery requires valid read-only GitHub credentials");
        }
        Err(err) => {
            eprintln!(
                "fabrica-telemetry-api: GitHub timeline reconciler disabled ({})",
                redactor.redact(&err.to_string())
            );
            return Ok(Reconciliation::default());
        }
    };
    if let Some(base) = &args.github_api_base_url {
        client = client.with_api_base_url(base);
    }
    let config = ReconcilerConfig {
        repos: args
            .repos
            .iter()
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .map(ToString::to_string)
            .collect(),
        active_poll_interval: Duration::from_secs(args.reconciler_active_interval.max(1)),
        sweep_interval: Duration::from_secs(args.reconciler_sweep_interval.max(1)),
        backlog_label: args.backlog_label.clone(),
        ..ReconcilerConfig::default()
    };
    if enabled {
        let url = args.database_url.trim();
        let path = url.strip_prefix("sqlite://").unwrap_or(url);
        if path == ":memory:" || path.starts_with("file:") {
            return Err("webhook delivery requires a persistent SQLite file or PostgreSQL");
        }
        if args.no_migrate && !matches!(store.schema_version().await, Ok(14..)) {
            return Err("webhook recovery requires database migrations through 0014");
        }
    }
    let mut reconciler =
        GitHubTimelineReconciler::new(store, Arc::new(client), config).with_event_hub(event_hub);
    let receiver = if enabled {
        let configured = args.webhook.receiver(
            &reconciler.config().repos,
            reconciler.webhook_notify(),
            redactor,
            [args.ingest_token.as_deref(), args.read_token.as_deref()],
        )?;
        reconciler = reconciler.with_webhook_receiver(configured.clone());
        (!args.webhook.webhook_paused).then_some(configured)
    } else {
        None
    };
    Ok(Reconciliation {
        worker: Some(Arc::new(reconciler.with_redactor(redactor.clone()))),
        receiver,
    })
}

fn spawn_shutdown_signal_handler(shutdown_tx: watch::Sender<bool>) -> std::io::Result<()> {
    // Keep the deadline and signals live even if the server runtime is waiting
    // for a blocking database task during teardown.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let guard = runtime.enter();
    #[cfg(unix)]
    let mut next_signal = {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        async move || {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        }
    };
    #[cfg(windows)]
    let mut next_signal = {
        let mut interrupt = tokio::signal::windows::ctrl_c()?;
        async move || {
            interrupt.recv().await;
        }
    };
    drop(guard);

    let watchdog = async move {
        next_signal().await;
        let deadline = tokio::time::sleep(SHUTDOWN_BUDGET);
        shutdown_tx.send_replace(true);
        let reason = tokio::select! {
            () = deadline => format!("{}s shutdown deadline reached", SHUTDOWN_BUDGET.as_secs()),
            () = next_signal() => "second signal received".to_owned(),
        };
        let _ = writeln!(
            std::io::stderr(),
            "fabrica-telemetry-api: forcing exit: {reason}"
        );
        std::process::exit(1);
    };
    std::thread::Builder::new()
        .name("shutdown-watchdog".into())
        .spawn(move || runtime.block_on(watchdog))?;
    Ok(())
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn open_store_unsupported_scheme_omits_raw_url_and_credentials() {
        let redactor = SecretRedactor::new();

        let err = open_store(
            "mysql://admin:secret-mysql-unit-pw@db.example.internal:3306/telemetry",
            false,
            &redactor,
        )
        .await
        .err()
        .expect("mysql scheme should be rejected");
        assert!(!err.contains("secret-mysql-unit-pw"));
        assert!(!err.contains("db.example.internal"));
        assert!(err.contains("unsupported database URL scheme 'mysql://'"));

        let malformed_err = open_store(
            "user:secret-malformed-unit-pw@db.example.internal/db?next=http://other",
            false,
            &redactor,
        )
        .await
        .err()
        .expect("malformed scheme should be rejected");
        assert!(!malformed_err.contains("secret-malformed-unit-pw"));
        assert!(!malformed_err.contains("db.example.internal"));
        assert!(malformed_err.contains("unsupported database URL scheme;"));
    }

    #[tokio::test]
    async fn open_store_malformed_postgres_url_redacts_password() {
        let redactor = SecretRedactor::new();
        let err = open_store(
            "postgres://admin:secret-pg-unit-pw@db.example.internal:notaport/telemetry",
            false,
            &redactor,
        )
        .await
        .err()
        .expect("malformed postgres URL should fail");
        assert!(!err.contains("secret-pg-unit-pw"));
    }
}
