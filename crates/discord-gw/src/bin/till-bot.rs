//! `till-bot` — the broker sidecar process: agent HTTP API and Discord gateway
//! in one runtime (ADR 0006: both crates ship in the same container, and clicks
//! reach the engine in-process).
//!
//! Assembly order matters, because the engine needs the gateway and the handler
//! needs the engine:
//!
//! 1. configuration (all of it fail-closed);
//! 2. the Discord client — one `Http`, shared by the poster and the handler;
//! 3. the Camofox fill engine — handed **only** to the payment engine, so the
//!    gateway cannot capture (ADR 0009);
//! 4. the payment engine, with the gateway as its `DiscordPort`;
//! 5. crash recovery (US-12), then the two servers.
//!
//! Nothing here logs a card value, a token or a page's content: failures print
//! a payment id or nothing at all (AGENTS.md rule 1).

use std::sync::Arc;

use broker::crypto::{IDENTITY_ENV_VAR, IDENTITY_FILE_NAME};
use broker::{
    ARTIFACTS_DIR_ENV_VAR, ApiKeys, AppState, CardCipher, DEFAULT_ARTIFACTS_DIR, EngineConfig,
    PaymentEngine, ScreenshotStore, SqliteStore,
};
use camofox_client::{CamofoxClient, CamofoxConfig, CamofoxFillEngine};
use discord_gw::{DiscordConfig, DiscordGateway, GatewayState, Handler, SerenityApi};
use serenity::all::{Client, GatewayIntents};
use tokio::net::TcpListener;

/// Environment variable naming the database.
const DB_ENV_VAR: &str = "TILL_DB";
/// Where the broker keeps its database inside the container.
const DEFAULT_DB_PATH: &str = "/data/till.db";
/// Environment variable naming the agent key set (ADR 0006).
const AGENT_KEYS_ENV_VAR: &str = "TILL_AGENT_KEYS";
/// Environment variable naming the address the agent API binds.
const BIND_ENV_VAR: &str = "TILL_BIND_ADDR";
/// Local-development default for the agent API.
const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8080";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Configuration. Every one of these fails closed.
    let database = std::env::var(DB_ENV_VAR).unwrap_or_else(|_| DEFAULT_DB_PATH.to_string());
    let identity = identity_path(&database);
    let artifacts_dir =
        std::env::var(ARTIFACTS_DIR_ENV_VAR).unwrap_or_else(|_| DEFAULT_ARTIFACTS_DIR.to_string());
    let bind_addr = std::env::var(BIND_ENV_VAR).unwrap_or_else(|_| DEFAULT_BIND_ADDR.to_string());
    let agent_keys = std::env::var(AGENT_KEYS_ENV_VAR).unwrap_or_default();

    let discord_config = DiscordConfig::from_env()?;
    let camofox_config = CamofoxConfig::from_env()?;

    // The bot token, for serenity's client builder only. Read once, here,
    // because the config is moved into the handler state below. It is never
    // logged and never rendered by a `Debug` (AGENTS.md rule 1).
    let bot_token = discord_gw::config::expose_token(&discord_config).to_string();

    // 2. The Discord client: one HTTP handle, two consumers (poster, handler).
    let api = Arc::new(SerenityApi::with_token(discord_config.token()));

    // 3. The fill engine. It is handed to the payment engine only — the gateway
    //    reads finished artifacts instead (ADR 0009).
    let camofox = Arc::new(CamofoxFillEngine::new(CamofoxClient::new(camofox_config)?));

    let store = Arc::new(SqliteStore::open(&database)?);
    let cipher = Arc::new(CardCipher::load_or_generate(&identity)?);
    let artifacts = Arc::new(ScreenshotStore::open(&artifacts_dir)?);

    // 4. The engine, with the gateway as its Discord port.
    let gateway = Arc::new(DiscordGateway::new(
        Arc::clone(&api),
        discord_config.clone(),
        Arc::clone(&artifacts),
    ));
    let engine = PaymentEngine::new(
        Arc::clone(&store),
        camofox,
        gateway,
        cipher,
        Arc::clone(&artifacts),
        EngineConfig::default(),
    );

    // 5. US-12: bring the store to a consistent post-crash state before serving.
    engine.recover()?;

    // The agent-facing HTTP API (ADR 0004, ADR 0006).
    let keys = ApiKeys::from_spec(&agent_keys)?;
    let router = broker::router(AppState::new(engine.clone(), keys));
    let listener = TcpListener::bind(&bind_addr).await?;
    eprintln!("till-bot: agent api on {bind_addr}");

    // The gateway: one handler, no command framework (ADR 0003).
    let state = Arc::new(GatewayState::new(engine, discord_config));
    let handler = Handler::new(state, Arc::clone(&api));
    let mut client = Client::builder(bot_token, GatewayIntents::GUILDS)
        .event_handler(handler)
        .await?;

    // Both run for the life of the process; whichever fails first ends it.
    tokio::select! {
        served = axum::serve(listener, router) => {
            served?;
        }
        gateway = client.start() => {
            gateway?;
        }
    }
    Ok(())
}

/// The age identity: `TILL_AGE_IDENTITY`, else the data volume next to the
/// database (the same resolution `till-card` uses, ADR 0007).
fn identity_path(database: &str) -> String {
    if let Ok(path) = std::env::var(IDENTITY_ENV_VAR) {
        return path;
    }
    let directory = std::path::Path::new(database)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    directory.join(IDENTITY_FILE_NAME).to_string_lossy().into()
}
