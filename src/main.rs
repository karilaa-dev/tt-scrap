mod connection;

use axum::Router;
use std::{env, process::ExitCode, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};
use tt_scrap::{Config, api, identity, instagram, net, platform::Service};

type Startup = Result<(), &'static str>;

fn main() -> ExitCode {
    // Never print a panic payload. It could contain an upstream URL or a
    // database connection string. Retain the source location for diagnostics.
    std::panic::set_hook(Box::new(|info| {
        if let Some(at) = info.location() {
            eprintln!("unexpected panic at {}:{}", at.file(), at.line());
        }
    }));
    let health = env::args_os().nth(1).is_some_and(|a| a == "healthcheck");
    let mut builder = if health {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    let Ok(rt) = builder.enable_all().build() else {
        return failure("cannot start async runtime");
    };
    if health {
        if rt.block_on(healthcheck()) {
            return ExitCode::SUCCESS;
        }
        eprintln!("service is not ready");
        return ExitCode::FAILURE;
    }
    let cfg = match Config::load() {
        Ok(cfg) => cfg,
        Err(e) => return failure(&e),
    };
    log_setup(&cfg.log_level);
    match rt.block_on(run(Arc::new(cfg))) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => failure(e),
    }
}

fn failure(message: &str) -> ExitCode {
    println!(
        "{}",
        serde_json::json!({"level":"ERROR","msg":"service stopped","error":message})
    );
    ExitCode::FAILURE
}

fn log_setup(level: &str) {
    let level = match level {
        "DEBUG" => LevelFilter::DEBUG,
        "WARN" | "WARNING" => LevelFilter::WARN,
        "ERROR" => LevelFilter::ERROR,
        "CRITICAL" => LevelFilter::OFF,
        _ => LevelFilter::INFO,
    };
    tracing_subscriber::registry()
        .with(Targets::new().with_target("tt_scrap", level))
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .flatten_event(true)
                .with_target(false),
        )
        .init();
}
async fn healthcheck() -> bool {
    let port = env::var("PORT")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "8000".into());
    let Ok(1..=u16::MAX) = port.parse::<u16>() else {
        return false;
    };
    let Ok(client) = net::client("", 1) else {
        return false;
    };
    client
        .get(format!("http://127.0.0.1:{port}/health/ready"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status() == 200)
}

fn temp_dir(path: &str) -> Startup {
    if !path.is_empty() {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .recursive(true)
            .create(path)
            .map_err(|_| "cannot create TEMP_DIR")?;
        if !std::path::Path::new(path).is_dir() {
            return Err("TEMP_DIR is not a directory");
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut term) = signal(SignalKind::terminate()) else {
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn run(cfg: Arc<Config>) -> Startup {
    temp_dir(&cfg.temp_dir)?;
    let signal = shutdown_signal();
    tokio::pin!(signal);
    let tt = tokio::select! {
        _ = &mut signal => return Ok(()),
        pool = identity::Pool::open(cfg.clone()) => pool?,
    };
    let result = async {
        let ig = instagram::Pool::open(cfg.clone(), tt.addresses())
            .await
            .map_err(|e| {
                error!(error_code = e.code, error = %e, "Instagram initialization failed");
                "cannot load Instagram accounts"
            })?;
        info!(
            accounts = ig.count(),
            active_limit = cfg.active_accounts,
            "Instagram accounts loaded"
        );
        let result = async {
            info!(
                target = tt.status().target,
                "preparing identities before API startup"
            );
            tokio::select! {
                _ = &mut signal => return Ok(()),
                prepared = tt.prepare() => prepared?,
            }
            info!(ready = tt.status().ready, "identities prepared");
            let service = Service::new(cfg.clone(), tt.clone(), ig.clone())
                .map_err(|_| "cannot initialize clients")?;
            let stopped = CancellationToken::new();
            let router = api::live_router(service, stopped.clone())
                .map_err(|_| "cannot initialize HTTP routes")?;
            let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))
                .await
                .map_err(|_| "cannot bind HTTP listener")?;
            info!(host = %cfg.host, port = cfg.port, proxies = tt.status().proxies, "service started");
            let stop = async {
                tokio::select! {
                    _ = signal => Ok(()),
                    _ = tt.lost() => Err("lost identity pool ownership"),
                }
            };
            serve(listener, router, stopped, stop).await
        }
        .await;
        let close = ig
            .close()
            .await
            .map_err(|_| "cannot save Instagram accounts");
        result.and(close)
    }
    .await;
    if !tt.close().await && result.is_ok() {
        return Err("identity state not saved before shutdown");
    }
    result
}

const MAX_INBOUND_CONNECTIONS: usize = 1024;

async fn serve(
    listener: TcpListener,
    router: Router,
    stopped: CancellationToken,
    stop: impl Future<Output = Startup>,
) -> Startup {
    let drain = CancellationToken::new();
    let connections = Arc::new(tokio::sync::Semaphore::new(MAX_INBOUND_CONNECTIONS));
    let mut tasks = JoinSet::new();
    tokio::pin!(stop);
    let reason = loop {
        let permit = tokio::select! {
            biased;
            result = &mut stop => break result,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
            permit = connections.clone().acquire_owned() => match permit {
                Ok(p) => p,
                Err(_) => break Ok(()),
            },
        };
        tokio::select! {
            biased;
            result = &mut stop => break result,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
            connection = listener.accept() => match connection {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let router = router.clone();
                    let drain = drain.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        connection::serve(stream, router, drain).await;
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => continue,
                Err(_) => {
                    warn!("Listener temporarily unavailable");
                    sleep(Duration::from_millis(250)).await;
                }
            },
        }
    };
    drop(listener);
    info!("service stopping");
    drain.cancel();
    if timeout(Duration::from_secs(30), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        stopped.cancel();
        warn!("HTTP drain timed out");
        tasks.shutdown().await;
    }
    stopped.cancel();
    reason
}
