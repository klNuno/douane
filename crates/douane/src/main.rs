use anyhow::{Context, Result};
use clap::Parser;
use douane::{settings::Config, state::AppState};
use std::{path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(
    version,
    about = "Subscription proxy with OAuth accounts, quota routing, and an embedded dashboard"
)]
struct Cli {
    #[arg(long, default_value = "douane.toml")]
    config: PathBuf,
    #[arg(long)]
    listen: Option<String>,
    #[arg(long)]
    auth_dir: Option<PathBuf>,
    #[arg(long)]
    check: bool,
}
fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "douane=info,tower_http=warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let path = std::path::absolute(&cli.config)?;
    let mut config = if path.exists() {
        Config::load(&path)?
    } else {
        Config::default()
    };
    if let Some(listen) = cli.listen {
        config.server.listen = listen;
    }
    if let Some(auth_dir) = cli.auth_dir {
        config.server.auth_dir = auth_dir;
    }
    config.settings.validate()?;
    if cli.check {
        if let Some(name) = &config.server.management_token_env {
            std::env::var(name).with_context(|| {
                format!("management token environment variable {name} is unavailable")
            })?;
        }
        println!("configuration valid");
        return Ok(());
    }
    // listenfd consumes systemd's environment variables before any workers start.
    let inherited = inherited_listener(&config.server.listen)?;
    run(config, path, inherited)
}

#[cfg(target_os = "linux")]
fn inherited_listener(listen: &str) -> Result<Option<std::net::TcpListener>> {
    if std::env::var("LISTEN_PID")
        .ok()
        .and_then(|v| v.parse().ok())
        != Some(std::process::id())
    {
        return Ok(None);
    }
    anyhow::ensure!(
        std::env::var("LISTEN_FDS").as_deref() == Ok("1"),
        "expected one systemd listening socket"
    );
    let socket = listenfd::ListenFd::from_env()
        .take_tcp_listener(0)?
        .context("missing systemd socket")?;
    let expected: std::net::SocketAddr = listen
        .parse()
        .context("socket activation requires a numeric listen address")?;
    anyhow::ensure!(
        socket2::SockRef::from(&socket).is_listener()? && socket.local_addr()? == expected,
        "systemd socket is not listening on {listen}"
    );
    socket.set_nonblocking(true)?;
    Ok(Some(socket))
}

#[cfg(not(target_os = "linux"))]
fn inherited_listener(_: &str) -> Result<Option<std::net::TcpListener>> {
    Ok(None)
}

#[tokio::main(worker_threads = 4)]
async fn run(
    config: Config,
    path: PathBuf,
    inherited: Option<std::net::TcpListener>,
) -> Result<()> {
    let listen = config.server.listen.clone();
    let state = AppState::new(config, Some(path))?;
    state.refresh_models().await;
    // The models.dev copy is fetched at most daily, apart from the quota
    // poller so a slow fetch delays nothing; a new copy is applied to the
    // model listing at once.
    let catalog = state.clone();
    let catalog_task = tokio::spawn(async move {
        loop {
            if catalog.model_catalog.refresh().await {
                catalog.refresh_models().await;
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    let poller = state.clone();
    let task = tokio::spawn(async move {
        // Each account keeps its own schedule: the refresh interval when its
        // reads succeed, a widening retry delay when they fail. Snapshots are
        // saved every 5 minutes and at shutdown.
        let mut pass = 0u64;
        loop {
            pass += 1;
            poller.refresh_due_quotas().await;
            poller.sample_quotas().await;
            if pass.is_multiple_of(20) {
                poller.quotas.save().await;
            }
            // Every catalog is read again each hour, so a model a provider
            // adds or retires shows without a restart; a live model listing
            // that failed is read again after a delay that doubles from one
            // minute.
            if pass.is_multiple_of(240) {
                let retention = douane::quota_history::RETENTION_DAYS * 86400;
                poller
                    .ledger
                    .prune_samples(time::OffsetDateTime::now_utc().unix_timestamp() - retention);
                poller.refresh_models().await;
            } else {
                for pool in poller.stale_pools_due(std::time::Instant::now()) {
                    poller.refresh_models_in(Some(&pool)).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    let listener = match inherited {
        Some(socket) => tokio::net::TcpListener::from_std(socket)?,
        None => tokio::net::TcpListener::bind(&listen)
            .await
            .with_context(|| format!("binding {listen}"))?,
    };
    let clients = state.clients.list().len();
    tracing::info!(listen=%listen,accounts=state.accounts.list().await.len(),clients,"subscription proxy ready");
    if clients == 0 {
        tracing::warn!(
            "no client yet: every API call is refused until one is created on the Clients page or with `douanectl client add`"
        );
    }
    douane::serve(listener, state.clone(), shutdown()).await?;
    task.abort();
    catalog_task.abort();
    state.quotas.save().await;
    state.ledger.flush().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), state.oauth.settled()).await;
    Ok(())
}
async fn shutdown() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{}}
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
