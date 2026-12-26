//! Integration tests for the Discord gateway (bead till-q1k acceptance
//! criteria): both message types are posted, button clicks drive the state
//! machine through the `DiscordPort`/engine seam, and the allowlist and
//! stale-click paths are rejected against *mocked* serenity types.
//!
//! serenity's `Context`/`Http` cannot be constructed in a test, so the crate
//! puts every Discord call behind [`DiscordApi`] and every decision behind
//! [`dispatch`]. These tests exercise exactly those seams: a recording
//! `DiscordApi` stands in for Discord, a recording `CamofoxPort` for the
//! browser, and the *real* `PaymentEngine` (over a temporary SQLite database)
//! is the authority the clicks drive — which is the point: the gateway never
//! decides, it asks.
//!
//! Card data does not exist anywhere in this file: the one card is built at
//! runtime (`"4".repeat(16)`) so `script/no-card-digits` stays strict.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use broker::{
    ApprovalRequest, ArtifactKind, BoxFuture, CamofoxPort, CardCipher, CardId, CardRecord,
    CardSummary, Cart, CartItem, DiscordPort, EngineConfig, FieldKind, FieldSpec, FieldTarget,
    FillRequest, NewPayment, PaymentEngine, PaymentId, PaymentState, PortError,
    ResultReviewRequest, ScreenshotStore, SqliteStore,
};
use discord_gw::{
    Artifact, Click, ComponentAction, DiscordApi, DiscordConfig, DiscordGateway, GatewayError,
    GatewayState, InteractionRef, ResponsePlan, approval_message, dispatch,
    dispatch_order_reference, result_review_message,
};
use serenity::all::CreateMessage;

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const AGENT: &str = "jamie";
const APPROVER: u64 = 41;
const STRANGER: u64 = 99;
const CHANNEL: u64 = 7;

// ---------------------------------------------------------------------------
// Mocks
// ---------------------------------------------------------------------------

/// One posted channel message: what Discord would have received.
#[derive(Debug, Clone)]
struct Post {
    channel_id: u64,
    message: serde_json::Value,
    artifact: Option<Artifact>,
}

/// A [`DiscordApi`] that records instead of calling Discord.
#[derive(Debug, Default)]
struct RecordingApi {
    posts: Mutex<Vec<Post>>,
    replies: Mutex<Vec<(u64, &'static str)>>,
    modals: Mutex<Vec<(u64, PaymentId)>>,
}

impl RecordingApi {
    fn posts(&self) -> Result<Vec<Post>, &'static str> {
        self.posts
            .lock()
            .map(|posts| posts.clone())
            .map_err(|_| "poisoned posts")
    }
}

impl DiscordApi for RecordingApi {
    fn post_message(
        &self,
        channel_id: u64,
        message: CreateMessage,
        artifact: Option<Artifact>,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        let message = serde_json::to_value(&message).unwrap_or(serde_json::Value::Null);
        if let Ok(mut posts) = self.posts.lock() {
            posts.push(Post {
                channel_id,
                message,
                artifact,
            });
        }
        Box::pin(async { Ok(()) })
    }

    fn reply_ephemeral(
        &self,
        interaction: InteractionRef,
        text: &'static str,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        if let Ok(mut replies) = self.replies.lock() {
            replies.push((interaction.id, text));
        }
        Box::pin(async { Ok(()) })
    }

    fn open_order_modal(
        &self,
        interaction: InteractionRef,
        payment_id: PaymentId,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        if let Ok(mut modals) = self.modals.lock() {
            modals.push((interaction.id, payment_id));
        }
        Box::pin(async { Ok(()) })
    }
}

/// The browser, recorded: which fills and clicks the engine asked for.
#[derive(Debug, Default)]
struct CamofoxDriver {
    fills: Mutex<Vec<PaymentId>>,
    clicks: Mutex<Vec<PaymentId>>,
}

impl CamofoxDriver {
    fn fills(&self) -> usize {
        self.fills.lock().map(|ids| ids.len()).unwrap_or_default()
    }

    fn clicks(&self) -> usize {
        self.clicks.lock().map(|ids| ids.len()).unwrap_or_default()
    }
}

/// The PNG stand-in both captures return. Built at runtime for the same reason
/// the card is: no digit-shaped constant in source.
fn png() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    bytes.extend_from_slice(&[0u8; 8]);
    bytes
}

impl CamofoxPort for CamofoxDriver {
    fn fill_fields<'a>(&'a self, request: FillRequest<'a>) -> BoxFuture<'a, Result<(), PortError>> {
        if let Ok(mut fills) = self.fills.lock() {
            fills.push(request.payment_id);
        }
        Box::pin(async { Ok(()) })
    }

    fn click_submit<'a>(
        &'a self,
        payment_id: PaymentId,
        _tab_id: &'a str,
        _submit: &'a broker::FieldTarget,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        if let Ok(mut clicks) = self.clicks.lock() {
            clicks.push(payment_id);
        }
        Box::pin(async { Ok(()) })
    }

    fn wait_for_settle<'a>(
        &'a self,
        _payment_id: PaymentId,
        _tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }

    fn capture_masked_result<'a>(
        &'a self,
        _payment_id: PaymentId,
        _tab_id: &'a str,
        _fields: &'a [broker::FieldSpec],
    ) -> BoxFuture<'a, Result<Vec<u8>, PortError>> {
        Box::pin(async { Ok(png()) })
    }

    fn navigate_to_blank<'a>(
        &'a self,
        _payment_id: PaymentId,
        _tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }

    /// Every tab exists: the gateway never reasons about the request-time
    /// preflight (ADR 0012), it just needs a `CamofoxPort` that compiles.
    fn tab_exists<'a>(&'a self, _tab_id: &'a str) -> BoxFuture<'a, Result<bool, PortError>> {
        Box::pin(async { Ok(true) })
    }
}

/// The broker's Discord port for engine-driven tests: the gateway itself is
/// under test elsewhere, so this only records that it was asked.
#[derive(Debug, Default)]
struct QuietDiscord;

impl DiscordPort for QuietDiscord {
    fn request_approval(
        &self,
        _request: ApprovalRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }

    fn request_result_review(
        &self,
        _request: ResultReviewRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    engine: PaymentEngine,
    camofox: Arc<CamofoxDriver>,
    store: Arc<SqliteStore>,
    artifacts: Arc<ScreenshotStore>,
    artifacts_dir: PathBuf,
    db: PathBuf,
    config: DiscordConfig,
    /// Distinct idempotency keys per `create`, so a second call really is a
    /// second payment rather than a dedupe onto the first (US-13).
    created: AtomicU64,
}

impl Harness {
    /// A real engine over a temporary database, with `card_count` registered
    /// cards (one unless a test needs the "several cards" shape).
    fn new(tag: &str, card_count: usize, engine_config: EngineConfig) -> TestResult<Self> {
        let db = temp_path(tag, "db");
        let store = Arc::new(SqliteStore::open(&db)?);
        let cipher = Arc::new(CardCipher::generate());
        for index in 0..card_count {
            store.add_card(
                &cipher,
                &format!("Card {index}"),
                &CardRecord::parse(
                    &"4".repeat(16),
                    "12/34",
                    &"1".repeat(3),
                    "Test Holder",
                    &"1".repeat(5),
                )?,
            )?;
        }
        let artifacts_dir = temp_path(tag, "artifacts");
        let artifacts = Arc::new(ScreenshotStore::open(&artifacts_dir)?);
        let camofox = Arc::new(CamofoxDriver::default());
        let engine = PaymentEngine::new(
            Arc::clone(&store),
            Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
            Arc::new(QuietDiscord) as Arc<dyn DiscordPort>,
            cipher,
            Arc::clone(&artifacts),
            engine_config,
        );
        let config = DiscordConfig::new("test-token", CHANNEL, [APPROVER])?;
        Ok(Self {
            engine,
            camofox,
            store,
            artifacts,
            artifacts_dir,
            db,
            config,
            created: AtomicU64::new(0),
        })
    }

    fn state(&self) -> GatewayState {
        GatewayState::new(self.engine.clone(), self.config.clone())
    }

    /// Create one pending payment through the engine, as `POST /payments` does.
    async fn create(&self) -> TestResult<PaymentId> {
        let key = format!("key-{}", self.created.fetch_add(1, Ordering::Relaxed));
        let outcome = self.engine.create_payment(AGENT, new_payment(&key)).await?;
        Ok(outcome.payment_id)
    }

    fn card_ids(&self) -> TestResult<Vec<CardId>> {
        Ok(self
            .store
            .cards()?
            .into_iter()
            .map(|card| card.card_id)
            .collect())
    }

    /// Poll until the payment reaches `want`: the fill pipeline runs in a task.
    async fn await_state(&self, payment_id: PaymentId, want: PaymentState) -> TestResult<()> {
        for _ in 0..500 {
            if self.engine.view(payment_id)?.state == want {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let actual = self.engine.view(payment_id)?.state;
        Err(format!("expected {want:?}, still {actual:?}").into())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = self.db.as_os_str().to_owned();
            file.push(suffix);
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir_all(&self.artifacts_dir);
    }
}

fn temp_path(tag: &str, kind: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("discord-gw-{tag}-{kind}-{}-{seq}", std::process::id());
    if kind == "db" {
        std::env::temp_dir().join(format!("{name}.sqlite"))
    } else {
        std::env::temp_dir().join(name)
    }
}

fn cart() -> Cart {
    Cart {
        merchant_origin: "https://shop.example".to_string(),
        items: vec![CartItem {
            name: "Ticket".to_string(),
            quantity: Some(1),
            unit_price: Some("42.00".to_string()),
        }],
        total: "42.00".to_string(),
        currency: "USD".to_string(),
    }
}

fn new_payment(key: &str) -> NewPayment {
    NewPayment {
        idempotency_key: key.to_string(),
        tab_id: "tab-1".to_string(),
        cart: cart(),
        fields: vec![FieldSpec::Selector {
            selector: "#card".to_string(),
            field_kind: FieldKind::CardNumber,
        }],
        submit: FieldTarget::Selector("#pay".to_string()),
    }
}

fn summary(pet_name: &str, last4: &str) -> CardSummary {
    CardSummary {
        card_id: CardId::new(),
        pet_name: pet_name.to_string(),
        last4: last4.to_string(),
    }
}

/// The `(custom_id, label)` pairs of every button in a message.
fn button_pairs(message: &CreateMessage) -> TestResult<Vec<(String, String)>> {
    let value = serde_json::to_value(message)?;
    let mut found = Vec::new();
    let Some(rows) = value.get("components").and_then(|rows| rows.as_array()) else {
        return Ok(found);
    };
    for row in rows {
        let Some(components) = row.get("components").and_then(|row| row.as_array()) else {
            continue;
        };
        for component in components {
            let Some(custom_id) = component.get("custom_id").and_then(|id| id.as_str()) else {
                continue;
            };
            let label = component
                .get("label")
                .and_then(|label| label.as_str())
                .unwrap_or_default();
            found.push((custom_id.to_string(), label.to_string()));
        }
    }
    Ok(found)
}

/// Everything a message says, as one string: the cheapest honest way to assert
/// "the cart and the hold expiry are in the message".
fn text_of(message: &CreateMessage) -> TestResult<String> {
    Ok(serde_json::to_string(message)?)
}

// ---------------------------------------------------------------------------
// The approval message (US-6)
// ---------------------------------------------------------------------------

#[test]
fn approval_message_has_one_approve_per_card_plus_decline() -> TestResult<()> {
    let payment_id = PaymentId::new();
    let cart = cart();
    let cards = vec![summary("Personal", "4242"), summary("Work", "1111")];

    let message = approval_message(&ApprovalRequest {
        payment_id,
        cart: &cart,
        approval_deadline: 1_700_000_000,
        cards: &cards,
    });
    let buttons = button_pairs(&message)?;

    assert_eq!(buttons.len(), 3, "two cards, two Approves, one Decline");
    assert_eq!(
        buttons[0].0,
        ComponentAction::Approve {
            payment_id,
            card_id: Some(cards[0].card_id)
        }
        .encode(),
        "the click carries the chosen card (ADR 0007)"
    );
    assert!(
        buttons[0].1.contains("Personal") && buttons[0].1.contains("4242"),
        "the label names the card by pet name and last four: {}",
        buttons[0].1
    );
    assert!(
        buttons[1].1.contains("Work"),
        "each card gets its own button"
    );
    assert_eq!(
        buttons[2].0,
        ComponentAction::Decline { payment_id }.encode(),
        "Decline is always offered"
    );

    // With exactly one card the engine auto-selects, so the click names none.
    let single = vec![summary("Personal", "4242")];
    let message = approval_message(&ApprovalRequest {
        payment_id,
        cart: &cart,
        approval_deadline: 1_700_000_000,
        cards: &single,
    });
    let buttons = button_pairs(&message)?;
    assert_eq!(buttons.len(), 2, "one Approve, one Decline");
    assert_eq!(
        buttons[0].0,
        ComponentAction::Approve {
            payment_id,
            card_id: None
        }
        .encode(),
        "a single card needs no choice in the id"
    );
    Ok(())
}

#[test]
fn approval_message_shows_cart_and_hold_expiry() -> TestResult<()> {
    let payment_id = PaymentId::new();
    let cart = cart();
    let cards = vec![summary("Personal", "4242")];

    let message = approval_message(&ApprovalRequest {
        payment_id,
        cart: &cart,
        approval_deadline: 1_700_000_000,
        cards: &cards,
    });
    let text = text_of(&message)?;

    assert!(
        text.contains("https://shop.example"),
        "the human checks the merchant against the screenshot"
    );
    assert!(text.contains("42.00"), "the total is shown");
    assert!(text.contains("USD"), "the currency is shown");
    assert!(
        text.contains("<t:1700000000:R>"),
        "the hold expiry is a live Discord timestamp (ADR 0004)"
    );
    assert!(
        text.contains(&payment_id.to_string()),
        "the message names the payment"
    );
    Ok(())
}

#[test]
fn result_review_message_has_three_outcome_buttons() -> TestResult<()> {
    let payment_id = PaymentId::new();
    let cart = cart();

    let message = result_review_message(&ResultReviewRequest {
        payment_id,
        cart: &cart,
    });
    let buttons = button_pairs(&message)?;

    assert_eq!(buttons.len(), 3, "spec §6: three ways to classify");
    let ids: Vec<&str> = buttons.iter().map(|(id, _)| id.as_str()).collect();
    for kind in ["succeeded", "failed_no_charge", "ambiguous"] {
        let expected = ComponentAction::Outcome {
            payment_id,
            kind: match kind {
                "succeeded" => broker::OutcomeKind::Succeeded,
                "failed_no_charge" => broker::OutcomeKind::FailedNoCharge,
                _ => broker::OutcomeKind::Ambiguous,
            },
        }
        .encode();
        assert!(
            ids.contains(&expected.as_str()),
            "the {kind} button carries the payment id: {ids:?}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The screenshot handoff: the gateway reads what the engine captured
// (ADR 0008, ADR 0009)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approval_message_reads_artifact_when_present() -> TestResult<()> {
    let harness = Harness::new("approval-artifact", 1, EngineConfig::default())?;
    let payment_id = PaymentId::new();
    let stored = png();
    harness
        .artifacts
        .store(payment_id, ArtifactKind::Approval, &stored)?;

    let api = Arc::new(RecordingApi::default());
    let gateway = DiscordGateway::new(
        Arc::clone(&api),
        harness.config.clone(),
        Arc::clone(&harness.artifacts),
    );
    let cart = cart();
    let cards = vec![summary("Personal", "4242")];
    gateway
        .request_approval(ApprovalRequest {
            payment_id,
            cart: &cart,
            approval_deadline: 1_700_000_000,
            cards: &cards,
        })
        .await?;

    let posts = api.posts().map_err(|error| error.to_string())?;
    assert_eq!(posts.len(), 1, "one approval message");
    assert_eq!(
        posts[0].channel_id, CHANNEL,
        "posted to the configured channel"
    );
    assert!(
        posts[0]
            .message
            .to_string()
            .contains(&payment_id.to_string()),
        "the posted message is the one built for this payment"
    );
    let artifact = posts[0].artifact.as_ref().ok_or("no attachment")?;
    assert_eq!(
        artifact.bytes, stored,
        "the engine's masked capture is uploaded verbatim"
    );
    assert_eq!(artifact.filename, "checkout.png");
    Ok(())
}

#[tokio::test]
async fn approval_message_degrades_to_text_only_when_capture_failed() -> TestResult<()> {
    let harness = Harness::new("approval-no-artifact", 1, EngineConfig::default())?;
    let payment_id = PaymentId::new();

    let api = Arc::new(RecordingApi::default());
    let gateway = DiscordGateway::new(
        Arc::clone(&api),
        harness.config.clone(),
        Arc::clone(&harness.artifacts),
    );
    let cart = cart();
    let cards = vec![summary("Personal", "4242")];
    gateway
        .request_approval(ApprovalRequest {
            payment_id,
            cart: &cart,
            approval_deadline: 1_700_000_000,
            cards: &cards,
        })
        .await?;

    let posts = api.posts().map_err(|error| error.to_string())?;
    assert_eq!(
        posts.len(),
        1,
        "US-6: a missing capture must not cost the human the buttons"
    );
    assert!(
        posts[0].artifact.is_none(),
        "no attachment when there is no capture"
    );
    Ok(())
}

#[tokio::test]
async fn result_review_reads_result_artifact() -> TestResult<()> {
    let harness = Harness::new("result-artifact", 1, EngineConfig::default())?;
    let payment_id = PaymentId::new();
    let stored = png();
    harness
        .artifacts
        .store(payment_id, ArtifactKind::Result, &stored)?;

    let api = Arc::new(RecordingApi::default());
    let gateway = DiscordGateway::new(
        Arc::clone(&api),
        harness.config.clone(),
        Arc::clone(&harness.artifacts),
    );
    let cart = cart();
    gateway
        .request_result_review(ResultReviewRequest {
            payment_id,
            cart: &cart,
        })
        .await?;

    let posts = api.posts().map_err(|error| error.to_string())?;
    let artifact = posts
        .first()
        .and_then(|post| post.artifact.as_ref())
        .ok_or("no attachment")?;
    assert_eq!(artifact.bytes, stored, "the masked result is uploaded");
    assert_eq!(artifact.filename, "result.png");

    // And the same degradation on the result side: no artifact, no attachment.
    let other = PaymentId::new();
    gateway
        .request_result_review(ResultReviewRequest {
            payment_id: other,
            cart: &cart,
        })
        .await?;
    let posts = api.posts().map_err(|error| error.to_string())?;
    assert!(
        posts[1].artifact.is_none(),
        "a failed capture leaves the payment awaiting review, unillustrated"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Clicks drive the state machine (spec §6)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn allowlist_rejects_unknown_clicker_without_engine_call() -> TestResult<()> {
    let harness = Harness::new("allowlist", 1, EngineConfig::default())?;
    let payment_id = harness.create().await?;
    let state = harness.state();

    let stranger = Click::new(
        STRANGER,
        ComponentAction::Approve {
            payment_id,
            card_id: None,
        }
        .encode(),
    );

    assert_eq!(
        dispatch(&state, &stranger),
        ResponsePlan::Ephemeral(discord_gw::handler::DENIED),
        "a non-allowlisted click is refused"
    );
    assert_eq!(
        harness.engine.view(payment_id)?.state,
        PaymentState::PendingApproval,
        "nothing changed"
    );
    assert_eq!(harness.camofox.fills(), 0, "nothing was filled");
    assert_eq!(harness.camofox.clicks(), 0, "nothing was submitted");
    Ok(())
}

#[tokio::test]
async fn stale_click_on_terminal_payment_answers_expired() -> TestResult<()> {
    let harness = Harness::new("stale", 1, EngineConfig::default())?;
    let payment_id = harness.create().await?;
    let state = harness.state();

    let decline = Click::new(APPROVER, ComponentAction::Decline { payment_id }.encode());
    assert_eq!(
        dispatch(&state, &decline),
        ResponsePlan::Ephemeral(discord_gw::handler::DECLINED)
    );
    assert_eq!(
        harness.engine.view(payment_id)?.state,
        PaymentState::Declined
    );

    // The same button, clicked after the payment settled: inert (US-9).
    let late = Click::new(
        APPROVER,
        ComponentAction::Approve {
            payment_id,
            card_id: None,
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &late),
        ResponsePlan::Ephemeral(discord_gw::handler::EXPIRED),
        "a terminal payment answers \"this request has expired\""
    );
    assert_eq!(harness.camofox.fills(), 0, "nothing was filled");
    assert_eq!(harness.camofox.clicks(), 0, "nothing was submitted");
    Ok(())
}

#[tokio::test]
async fn late_approve_after_hold_expiry_answers_expired() -> TestResult<()> {
    // A one-second hold: the shortest the engine allows (ADR 0004).
    let config = EngineConfig::new(Duration::from_secs(1), Duration::from_secs(120));
    let harness = Harness::new("late-approve", 1, config)?;
    let payment_id = harness.create().await?;
    let state = harness.state();

    tokio::time::sleep(Duration::from_millis(1_200)).await;

    let approve = Click::new(
        APPROVER,
        ComponentAction::Approve {
            payment_id,
            card_id: None,
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &approve),
        ResponsePlan::Ephemeral(discord_gw::handler::EXPIRED),
        "a post-timeout Approve is refused (US-9)"
    );
    assert_eq!(
        harness.engine.view(payment_id)?.state,
        PaymentState::ApprovalTimeout
    );
    assert_eq!(harness.camofox.fills(), 0, "nothing was filled");
    assert_eq!(harness.camofox.clicks(), 0, "nothing was submitted");
    Ok(())
}

#[tokio::test]
async fn approve_without_card_when_several_registered_is_refused() -> TestResult<()> {
    let harness = Harness::new("refused", 2, EngineConfig::default())?;
    let payment_id = harness.create().await?;
    let state = harness.state();
    assert_eq!(harness.card_ids()?.len(), 2, "two cards are registered");

    let approve = Click::new(
        APPROVER,
        ComponentAction::Approve {
            payment_id,
            card_id: None,
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &approve),
        ResponsePlan::Ephemeral(discord_gw::handler::REFUSED),
        "the engine never guesses which card pays (ADR 0007)"
    );
    assert_eq!(
        harness.engine.view(payment_id)?.state,
        PaymentState::PendingApproval,
        "a refused click changes nothing"
    );
    assert_eq!(harness.camofox.fills(), 0, "nothing was filled");
    Ok(())
}

#[tokio::test]
async fn approve_click_carries_card_choice() -> TestResult<()> {
    let harness = Harness::new("card-choice", 2, EngineConfig::default())?;
    let payment_id = harness.create().await?;
    let state = harness.state();
    let card_id = *harness.card_ids()?.first().ok_or("no registered card")?;

    let approve = Click::new(
        APPROVER,
        ComponentAction::Approve {
            payment_id,
            card_id: Some(card_id),
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &approve),
        ResponsePlan::Ephemeral(discord_gw::handler::APPROVED)
    );

    assert_eq!(
        harness.store.load(payment_id)?.chosen_card,
        Some(card_id),
        "the human's choice is committed with the approval (ADR 0007)"
    );
    harness
        .await_state(payment_id, PaymentState::AwaitingResultReview)
        .await?;
    assert_eq!(
        harness.camofox.fills(),
        1,
        "one fill for the approved payment"
    );
    assert_eq!(harness.camofox.clicks(), 1, "one click, exactly once");
    Ok(())
}

#[tokio::test]
async fn order_reference_modal_submit_drives_succeeded() -> TestResult<()> {
    let harness = Harness::new("order-ref", 1, EngineConfig::default())?;
    let payment_id = harness.create().await?;
    let state = harness.state();

    // Get the payment to `awaiting_result_review` through the real pipeline.
    let approve = Click::new(
        APPROVER,
        ComponentAction::Approve {
            payment_id,
            card_id: None,
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &approve),
        ResponsePlan::Ephemeral(discord_gw::handler::APPROVED)
    );
    harness
        .await_state(payment_id, PaymentState::AwaitingResultReview)
        .await?;

    // "Order confirmed" opens the modal rather than settling immediately, so
    // the human can type an optional reference (spec §6).
    let confirmed = Click::new(
        APPROVER,
        ComponentAction::Outcome {
            payment_id,
            kind: broker::OutcomeKind::Succeeded,
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &confirmed),
        ResponsePlan::OpenOrderModal(payment_id),
        "succeeded asks for the optional order reference first"
    );

    // The modal submission settles the payment.
    assert_eq!(
        dispatch_order_reference(&state, APPROVER, payment_id, "ORDER-123"),
        ResponsePlan::Ephemeral(discord_gw::handler::ORDER_RECORDED)
    );
    let stored = harness.store.load(payment_id)?;
    assert_eq!(stored.state, PaymentState::Succeeded);
    assert_eq!(
        stored
            .order_reference
            .map(|reference| reference.to_string()),
        Some("ORDER-123".to_string()),
        "the human's reference is recorded"
    );

    // An unusable reference is refused and the payment is untouched.
    let other = harness.create().await?;
    assert_eq!(
        dispatch_order_reference(&state, APPROVER, other, "not a reference!"),
        ResponsePlan::Ephemeral(discord_gw::handler::ORDER_INVALID),
        "a bad reference is answered, not stored"
    );
    assert_eq!(
        harness.engine.view(other)?.state,
        PaymentState::PendingApproval
    );
    Ok(())
}

#[tokio::test]
async fn outcome_click_on_a_pending_payment_answers_expired() -> TestResult<()> {
    let harness = Harness::new("early-outcome", 1, EngineConfig::default())?;
    let payment_id = harness.create().await?;
    let state = harness.state();

    // A result-review button can only be clicked after submit; on a pending
    // payment it must be inert (spec §6 stale handling).
    let outcome = Click::new(
        APPROVER,
        ComponentAction::Outcome {
            payment_id,
            kind: broker::OutcomeKind::FailedNoCharge,
        }
        .encode(),
    );
    assert_eq!(
        dispatch(&state, &outcome),
        ResponsePlan::Ephemeral(discord_gw::handler::EXPIRED)
    );
    assert_eq!(
        harness.engine.view(payment_id)?.state,
        PaymentState::PendingApproval
    );
    Ok(())
}

#[test]
fn foreign_custom_id_is_ignored_not_guessed() -> TestResult<()> {
    let harness = Harness::new("foreign-id", 1, EngineConfig::default())?;
    let state = harness.state();

    let click = Click::new(APPROVER, "some-other-bot:approve:whatever");
    assert_eq!(
        dispatch(&state, &click),
        ResponsePlan::Ignore,
        "only ids this crate minted are acted on (ADR 0003)"
    );
    Ok(())
}
