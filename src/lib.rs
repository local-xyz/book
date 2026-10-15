//! Book order book executable.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::net::SocketAddr;

use book_service::OrderBookService;
use clap::Parser;
use metrics_exporter_prometheus::PrometheusBuilder;
use tracing_subscriber::EnvFilter;

mod cli;
use cli::LogFormat;

/// Run the quote server until an interrupt or server failure occurs.
pub fn orderbook_main() -> eyre::Result<()> {
    let args = cli::Cli::parse();
    let process = args.process();
    init_tracing(process.log_format)?;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = runtime.block_on(async move {
        if let Some(address) = process.metrics_address {
            install_metrics(address)?;
        }
        let service = OrderBookService::start(args.into()).await?;
        tracing::info!(address = %service.local_addr(), "Order book service started");
        let outcome = tokio::select! {
            signal = shutdown_signal() => signal.map_err(eyre::Report::from),
            () = service.stopped() => Err(eyre::eyre!("order book server stopped unexpectedly")),
        };
        service.stop().await?;
        outcome
    });
    // A timed-out blocking job cannot be aborted. Do not let runtime drop defeat the deadline.
    runtime.shutdown_timeout(std::time::Duration::ZERO);
    result
}

/// Install the global subscriber. `RUST_LOG` selects verbosity (default `info`); `format`
/// selects the line encoding.
fn init_tracing(format: LogFormat) -> eyre::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    let installed = match format {
        LogFormat::Text => builder.try_init(),
        LogFormat::Json => builder.json().flatten_event(true).try_init(),
    };
    installed.map_err(|error| eyre::eyre!("failed to install logging: {error}"))
}

/// Install the Prometheus recorder, serve `GET /metrics` at `address` on the current
/// runtime, and attach descriptions to the service metrics.
fn install_metrics(address: SocketAddr) -> eyre::Result<()> {
    let (recorder, exporter) = PrometheusBuilder::new()
        .with_http_listener(address)
        .build()
        .map_err(|error| eyre::eyre!("failed to build metrics exporter: {error}"))?;
    metrics::set_global_recorder(recorder)
        .map_err(|error| eyre::eyre!("failed to install metrics recorder: {error}"))?;
    tokio::spawn(async move {
        if let Err(error) = exporter.await {
            tracing::error!(?error, "Metrics exporter stopped");
        }
    });
    book_service::metrics::describe();
    tracing::info!(%address, "Metrics exporter started");
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
