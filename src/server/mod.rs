//! On-demand board server modules (storage adapter, encrypted bundles, head writer,
//! zero-knowledge pickup store, and encrypted board blob storage).

pub mod blob_store;
pub mod bundle;
pub mod http;
pub mod pickup;
pub mod storage;
pub mod wake_loop;

use std::sync::Arc;
use std::time::Duration;

use crate::server::bundle::{load_or_create_identity, BoardStore, StorageCrypto};
use crate::server::http::{current_time_ms, router, ServerConfig, ServerState, StubWakeManager};
use crate::server::storage::storage_from_env;
use crate::server::wake_loop::{SharedWakeCoordinator, WakeCoordinator};

const PICKUP_REAP_INTERVAL_SECS: u64 = 60;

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
    let mut reap_stop_rx = stop_rx.clone();
    let reap_state = Arc::clone(&state);
    let reaper_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(PICKUP_REAP_INTERVAL_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let reaped = reap_state.pickup_store().reap_expired(current_time_ms()).await;
                    if reaped > 0 {
                        eprintln!("[server] reaped {reaped} expired/exhausted pickup(s)");
                    }
                }
                res = reap_stop_rx.changed() => {
                    if res.is_err() || *reap_stop_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    let coord_sig = Arc::clone(&coordinator);
    let stop_tx_sig = stop_tx.clone();
    let flush_task = tokio::spawn(async move {
        shutdown_signal().await;
        eprintln!("[server] shutdown signal received; flushing active sessions");
        let _ = stop_tx_sig.send(true);
        coord_sig.shutdown().await;
    });

    let serve_res = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = stop_rx.wait_for(|&stopped| stopped).await;
        })
        .await
        .map_err(|e| format!("http server error: {e}"));

    if !flush_task.is_finished() {
        let _ = stop_tx.send(true);
        flush_task.abort();
        coordinator.shutdown().await;
    } else {
        let _ = flush_task.await;
    }
    let _ = reaper_task.await;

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
