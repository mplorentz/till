//! `cargo run -p mock-checkout` — serve the 4-mode mock checkout site.
//!
//! Environment:
//! - `MOCK_CHECKOUT_BIND`: listen address (default `127.0.0.1:9390`)
//! - `MOCK_CHECKOUT_MODE`: default mode when no `?mode=` is given
//! - `MOCK_CHECKOUT_STATS_FILE`: append-only counter file (default
//!   `mock-checkout-stats.jsonl`)
//! - `MOCK_CHECKOUT_HOLD_SECONDS`: `short_hold` TTL (default 60)
//! - `MOCK_CHECKOUT_PROVIDER_BIND`: optional second listen address serving the
//!   same state on a second origin (the provider-iframe fixture, SPEC §9)

use std::error::Error;
use std::process::ExitCode;

use mock_checkout::{AppState, Config, PROVIDER_BIND_ENV_VAR, router};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mock-checkout: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let config = Config::from_env()?;
    let state = AppState::new(config.clone())?;

    let listener = tokio::net::TcpListener::bind(&config.bind_addr).await?;
    let addr = listener.local_addr()?;
    println!(
        "mock-checkout listening on http://{addr} (default mode {}, stats file {})",
        config.default_mode,
        config.stats_file.display()
    );

    // The primary origin runs until ctrl-c, then drains.
    let primary =
        axum::serve(listener, router(state.clone())).with_graceful_shutdown(shutdown_signal());

    // The optional provider origin (SPEC §9: two ports, one shared counter).
    // Same `AppState`, so a submission counted on either origin lands in the
    // same `/stats` — which is what makes "clicked exactly once" provable
    // across the cross-origin boundary (ADR 0010).
    let provider_bind = std::env::var(PROVIDER_BIND_ENV_VAR)
        .ok()
        .filter(|bind| !bind.trim().is_empty());

    match provider_bind {
        Some(bind) => {
            let provider_listener = tokio::net::TcpListener::bind(bind.trim()).await?;
            let provider_addr = provider_listener.local_addr()?;
            println!("mock-checkout provider origin on http://{provider_addr} (shared counter)");
            let provider = axum::serve(provider_listener, router(state));
            // Whichever server ends first ends the process, like `till-bot`.
            tokio::select! {
                served = primary => served?,
                served = provider => served?,
            }
        }
        None => primary.await?,
    }
    Ok(())
}

async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        eprintln!("mock-checkout: could not listen for ctrl-c: {error}");
    }
}
