//! Entry point. Command-line arguments are ignored, so a leftover `command:` in a Compose file
//! does no harm. `payment-service-rs healthcheck` probes the local
//! `/actuator/health` and exits 0 when it answers 200: distroless has no shell for the
//! Compose healthcheck's `bash` probe. `health` is an alias, kept because the production
//! Compose file and the image's `HEALTHCHECK` call it.

use std::process::ExitCode;
use std::sync::Arc;

use payment_service_rs::app::App;
use payment_service_rs::clock::SystemClock;
use payment_service_rs::config::Config;
use payment_service_rs::telemetry::{Telemetry, TelemetryProvider};
use payment_service_rs::{bugs, db, http, logging, migrate, start_background};

fn main() -> ExitCode {
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("healthcheck" | "health")
    ) {
        return health_probe();
    }
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("payment-service-rs: {error}");
            return ExitCode::FAILURE;
        }
    };
    logging::init(config.ecs_logs);
    logging::install_panic_hook();
    // The OTLP exporter sends from its own thread with a blocking client, so it is built (and
    // later shut down) outside the async runtime.
    let (telemetry, provider) = if config.tracing_enabled {
        match Telemetry::otlp(&config.otlp_endpoint, config.sampling_probability) {
            Ok(pair) => pair,
            Err(error) => {
                tracing::error!("Cannot export spans to {}: {error}", config.otlp_endpoint);
                return ExitCode::FAILURE;
            }
        }
    } else {
        (Telemetry::disabled(), TelemetryProvider::none())
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Tokio runtime");
    let code = runtime.block_on(run(config, telemetry));
    drop(runtime);
    provider.shutdown();
    code
}

async fn run(config: Config, telemetry: Telemetry) -> ExitCode {
    tracing::info!("Starting payment-service-rs {}", env!("CARGO_PKG_VERSION"));
    bugs::init(config.bug_mode);
    if config.bug_mode {
        tracing::warn!("Bug mode is ON: planted defects are active (training only)");
    }
    let pool = db::pool(&config.db);
    {
        let mut connection = match pool.acquire().await {
            Ok(connection) => connection,
            Err(error) => {
                tracing::error!("Cannot connect to the database: {error}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(error) = migrate::run(&mut connection, &config.db.schema).await {
            tracing::error!("Database migration failed: {error}");
            return ExitCode::FAILURE;
        }
    }
    let app = App::new(&config, pool, Arc::new(SystemClock), telemetry);
    let mut jobs = tokio::task::JoinSet::new();
    start_background(&config, &app, &mut jobs);

    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", config.port)).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("Cannot listen on port {}: {error}", config.port);
            return ExitCode::FAILURE;
        }
    };
    tracing::info!("payment-service-rs listening on port {}", config.port);
    let served = axum::serve(listener, http::router(app.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await;
    jobs.shutdown().await;
    // Results committed just before the shutdown are delivered now rather than by the next
    // instance's scheduled retry.
    let _ = app
        .dispatcher
        .await_triggered(std::time::Duration::from_secs(5))
        .await;
    app.pool.close().await;
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("Server failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
    tracing::info!("Shutting down");
}

/// `GET /actuator/health` on the local port; for the container healthcheck.
fn health_probe() -> ExitCode {
    use std::io::{Read, Write};
    let port = std::env::var("SERVER_PORT").unwrap_or_else(|_| "4004".to_owned());
    let probe = || -> std::io::Result<bool> {
        let address = format!("127.0.0.1:{port}");
        let mut stream = std::net::TcpStream::connect_timeout(
            &address.parse().map_err(std::io::Error::other)?,
            std::time::Duration::from_secs(3),
        )?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
        stream.write_all(b"GET /actuator/health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut head = [0u8; 12];
        stream.read_exact(&mut head)?;
        Ok(head.starts_with(b"HTTP/1.") && &head[9..12] == b"200")
    };
    match probe() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
