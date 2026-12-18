//! On-demand board server modules (storage adapter, encrypted bundles, head writer).

pub mod bundle;
pub mod http;
pub mod storage;
pub mod wake_loop;

use std::sync::Arc;

use crate::server::bundle::{load_or_create_identity, BoardStore, StorageCrypto};
use crate::server::http::{router, ServerConfig, ServerState, StubWakeManager};
use crate::server::storage::storage_from_env;
use crate::server::wake_loop::{SharedWakeCoordinator, WakeCoordinator};

/// Run the board server HTTP listener and wake coordinator until `SIGINT` or `SIGTERM`.
///
/// Loads `ServerConfig`, `StorageCrypto` (fails closed without `SERVER_STORAGE_KEY`),
/// storage adapter (`S3_BUCKET` or `DATA_DIR`), and persistent server identity, then
/// serves the axum HTTP router on `0.0.0.0:$PORT`. When `always_on` is `true`, also
/// runs the background supervisor that keeps relay-only gossip sessions open for every
/// enrolled board and flushes dirty state after quiet intervals and on shutdown.
pub async fn run_server(always_on: bool) -> Result<(), String> {
    let config = ServerConfig::from_env()?;
    let crypto = StorageCrypto::from_env()?;
    let storage = storage_from_env()?;
    let (identity, _etag) = load_or_create_identity(storage.as_ref(), &crypto)
        .await
        .map_err(|e| format!("failed to load server identity: {e}"))?;

    let store = Arc::new(
        BoardStore::new(storage, crypto).with_allow_dev_urls(config.allow_dev_urls),
    );
    let state = Arc::new(
        ServerState::new(
            config.clone(),
            store,
            identity,
            Arc::new(StubWakeManager),
        )
        .await
        .map_err(|e| format!("failed to initialize server state: {e}"))?,
    );
    let coordinator = WakeCoordinator::new(Arc::clone(&state));
    state
        .set_session_manager(Arc::new(SharedWakeCoordinator(Arc::clone(&coordinator))))
        .await;

    if always_on {
        coordinator.start_always_on().await?;
    }

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, config.port))
        .await
        .map_err(|e| format!("failed to bind 0.0.0.0:{}: {e}", config.port))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect listener address: {e}"))?;
    eprintln!("[server] listening on http://{local_addr} (always_on={always_on})");

    let app = router(Arc::clone(&state));
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let coord_sig = Arc::clone(&coordinator);
    let flush_task = tokio::spawn(async move {
        shutdown_signal().await;
        eprintln!("[server] shutdown signal received; flushing active sessions");
        let _ = stop_tx.send(true);
        coord_sig.shutdown().await;
    });

    let serve_res = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = stop_rx.wait_for(|&stopped| stopped).await;
        })
        .await
        .map_err(|e| format!("http server error: {e}"));

    if !flush_task.is_finished() {
        flush_task.abort();
        coordinator.shutdown().await;
    } else {
        let _ = flush_task.await;
    }

    serve_res
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
