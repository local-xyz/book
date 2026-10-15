use std::{net::SocketAddr, time::Duration};

use jsonrpsee::server::{BatchRequestConfig, ServerBuilder, ServerConfig, ServerHandle};

use crate::{
    BookError, BookService, Config, QuoteService,
    rpc::{OrderBookApiServer, OrderBookRpc},
};

/// Server startup or shutdown failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Persistent admission startup failed.
    #[error(transparent)]
    Book(#[from] BookError),
    /// The settlement recovery task exited unexpectedly.
    #[error("settlement recovery task failed: {0}")]
    Recovery(#[from] tokio::task::JoinError),
    /// Configuration violates a server limit.
    #[error("invalid configuration: {0}")]
    Config(&'static str),
    /// Socket creation or inspection failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Accepted work did not finish within the shutdown deadline.
    #[error("order book shutdown deadline exceeded")]
    ShutdownTimeout,
}

/// Owns a running HTTP server, its matching workers, and the settlement recovery task.
#[derive(Debug)]
pub struct OrderBookService {
    address: SocketAddr,
    server: ServerHandle,
    quotes: QuoteService,
    book: BookService,
    recovery: Option<crate::book::RecoveryTask>,
    shutdown_timeout: Duration,
}

impl OrderBookService {
    /// Validate limits, connect storage and the chain, and start serving `orderbook_*`.
    pub async fn start(config: Config) -> Result<Self, Error> {
        config.validate().map_err(Error::Config)?;
        let quotes = QuoteService::new(&config)?;
        let book = BookService::connect(&config, quotes.clone()).await?;
        let server_config = ServerConfig::builder()
            .http_only()
            .set_batch_request_config(BatchRequestConfig::Disabled)
            .max_request_body_size(config.max_request_bytes)
            .max_connections(config.max_connections)
            .build();
        let server =
            ServerBuilder::default().set_config(server_config).build(config.listen_address).await?;
        let address = server.local_addr()?;
        let recovery = Some(book.start_recovery());
        let server = server.start(OrderBookRpc::new(book.clone()).into_rpc());
        Ok(Self {
            address,
            server,
            quotes,
            book,
            recovery,
            shutdown_timeout: config.shutdown_timeout,
        })
    }

    /// Bound address, including the allocated port when port zero was requested.
    pub const fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// Wait for the underlying server or the recovery task to exit unexpectedly.
    pub async fn stopped(&self) {
        if let Some(recovery) = &self.recovery {
            tokio::select! {
                () = self.server.clone().stopped() => {},
                () = recovery.stopped() => {},
            }
        } else {
            self.server.clone().stopped().await;
        }
    }

    /// Stop admission and wait for HTTP requests, the recovery task, and matching jobs.
    pub async fn stop(mut self) -> Result<(), Error> {
        self.quotes.begin_shutdown();
        self.book.begin_shutdown();
        let _ = self.server.stop();
        tokio::time::timeout(self.shutdown_timeout, async {
            self.server.stopped().await;
            if let Some(mut recovery) = self.recovery.take() {
                recovery.stop().await?;
            }
            self.quotes.drain().await;
            self.book.drain().await;
            Ok(())
        })
        .await
        .map_err(|_| Error::ShutdownTimeout)?
    }
}
