use axum::{routing::any, Router};
use compressors::ccr::CcrStore;
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing::info;

use retoken_core::cache::ResponseCache;
use retoken_core::config::AppConfig;

pub mod block_reuse;
pub mod bypass;
pub mod handler;
mod host_guard;
pub mod interceptor;
pub mod lift_pin;
pub mod optimizer;
pub mod provider;
pub mod stream_usage;
pub mod trace;
pub mod update;

use handler::{handler as gateway_handler, GatewayState};

/// Builds the single upstream HTTP client shared by all requests, so connections are pooled.
///
/// `upstream_timeout_secs` bounds connecting and each idle gap between body reads, not the
/// whole request: a total timeout would cut off long-running streamed generations.
/// Unless private upstreams are allowed, DNS resolution goes through [`provider::SsrfResolver`],
/// which enforces the SSRF policy on the exact addresses that get dialed.
pub fn build_upstream_client(config: &AppConfig) -> reqwest::Result<Client> {
    let timeout = Duration::from_secs(config.upstream_timeout_secs);
    let mut builder = Client::builder()
        .connect_timeout(timeout)
        .read_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if !config.allow_private_upstreams {
        builder = builder.dns_resolver(Arc::new(provider::SsrfResolver));
    }
    builder.build()
}

/// Builds the gateway router for the given configuration and CCR store.
pub fn app(config: AppConfig, ccr_store: Arc<CcrStore>) -> anyhow::Result<Router> {
    let client = build_upstream_client(&config)?;
    let response_cache = Arc::new(Mutex::new(ResponseCache::new(
        config.cache_ttl_secs,
        config.max_cache_entries,
        config.max_cache_bytes,
    )));
    let telemetry = Arc::new(Mutex::new(retoken_core::FlightTelemetry::new()));

    let state = Arc::new(GatewayState {
        client,
        response_cache,
        config,
        ccr_store,
        start_time: std::time::Instant::now(),
        telemetry,
    });

    Ok(Router::new()
        .route(
            "/_retoken/cache/clear",
            axum::routing::post(handler::admin::admin_cache_clear),
        )
        .route(
            "/_retoken/cache",
            axum::routing::get(handler::admin::admin_cache_list)
                .delete(handler::admin::admin_cache_invalidate),
        )
        .route(
            "/_retoken/stats",
            axum::routing::get(handler::admin::admin_stats),
        )
        .route(
            "/_retoken/restart",
            axum::routing::post(handler::admin::admin_restart),
        )
        .route("/*path", any(gateway_handler))
        .route("/", any(gateway_handler))
        .layer(axum::middleware::from_fn(host_guard::require_loopback_host))
        .with_state(state))
}

/// How often the CCR store is garbage-collected. The daemon runs for weeks from logon, so
/// collecting only at startup would let the store grow without bound.
const CCR_GC_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Collects stale CCR entries now and then every [`CCR_GC_INTERVAL`], off the async runtime.
fn spawn_ccr_gc(store: Arc<CcrStore>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CCR_GC_INTERVAL);
        loop {
            tick.tick().await;
            let store = store.clone();
            if let Err(e) =
                tokio::task::spawn_blocking(move || store.gc(compressors::ccr::store::MAX_AGE_SECS))
                    .await
            {
                tracing::warn!("CCR gc task failed: {}", e);
            }
        }
    });
}

pub async fn start(config: AppConfig) -> anyhow::Result<()> {
    update::remember_install_path();
    let addr = format!("127.0.0.1:{}", config.port);
    let auto_update = config.auto_update;
    let ccr_store = match CcrStore::open(None) {
        Ok(store) => {
            let store = Arc::new(store);
            spawn_ccr_gc(store.clone());
            store
        }
        Err(e) => {
            tracing::warn!(
                "Failed to open persistent CCR store: {}. Falling back to in-memory store.",
                e
            );
            Arc::new(CcrStore::open_in_memory().map_err(anyhow::Error::msg)?)
        }
    };
    let app = app(config, ccr_store)?;
    // A proxy started by a restart tells the old one it may let go of the port.
    update::signal_ready();

    let listener = bind_with_retry(&addr).await?;
    info!(
        "ReToken Gateway {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        addr
    );
    update::spawn_auto_update(auto_update);

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            update::shutdown_requested().await;
            info!("Restarting: handing the port to the new proxy, finishing in-flight requests");
            // A stalled stream must not keep the old version alive forever.
            tokio::spawn(async {
                tokio::time::sleep(update::DRAIN_LIMIT).await;
                std::process::exit(0);
            });
        })
        .await?;
    Ok(())
}

/// Binds the proxy port. A proxy started by a restart ([`update::BIND_RETRY_ENV`]) keeps
/// retrying while the old proxy is still letting go of the port.
async fn bind_with_retry(addr: &str) -> anyhow::Result<TcpListener> {
    let retry_secs = std::env::var(update::BIND_RETRY_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let deadline = std::time::Instant::now() + Duration::from_secs(retry_secs);
    loop {
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(e)
                if e.kind() == std::io::ErrorKind::AddrInUse
                    && std::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}
