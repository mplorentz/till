//! Integration tests for the broker core: the state machine, the HTTP API, the
//! long-poll and idempotency (till-1gt acceptance criteria).
//!
//! Everything here runs in-process. Camofox and Discord are the [`Driver`]
//! below — a test double that records every fill/click/approval/review and can
//! be scripted to fail — so no network, no browser, no Discord is involved.
//!
//! The bodies contain obvious placeholder values only; card data does not exist
//! anywhere in this crate (see `crates/broker/src/payment.rs`).

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use broker::{
    ApiKeys, AppState, ApprovalRequest, ArtifactKind, BoxFuture, CamofoxPort, CardCipher,
    CardRecord, Cart, CartItem, DiscordPort, EngineConfig, EngineError, FieldKind, FieldSpec,
    FieldTarget, FillRequest, NewPayment, OrderReference, Outcome, PaymentEngine, PaymentEvent,
    PaymentId, PaymentState, PaymentView, PortError, ResultReviewRequest, ScreenshotStore,
    SqliteStore, StoreError, TransitionEffect,
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tower::ServiceExt;

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const AGENT: &str = "jamie";
const API_KEY: &str = "test-agent-key";

// ---------------------------------------------------------------------------
// Test double for the two ports
// ---------------------------------------------------------------------------

/// Records what the broker asked for, and fails on demand.
#[derive(Debug, Default)]
struct Driver {
    fills: Mutex<Vec<PaymentId>>,
    clicks: Mutex<Vec<PaymentId>>,
    approvals: Mutex<Vec<PaymentId>>,
    reviews: Mutex<Vec<PaymentId>>,
    settles: Mutex<Vec<PaymentId>>,
    captures: Mutex<Vec<PaymentId>>,
    approval_captures: Mutex<Vec<PaymentId>>,
    blank_outs: Mutex<Vec<PaymentId>>,
    capture_png: Mutex<Vec<u8>>,
    /// Every tab the request-time preflight asked about (ADR 0012), in order.
    tab_checks: Mutex<Vec<String>>,
    fill_fails: AtomicBool,
    click_fails: AtomicBool,
    capture_fails: AtomicBool,
    /// How `CamofoxPort::tab_exists` answers (ADR 0012).
    tab_preflight: Mutex<TabPreflight>,
}

/// What the preflight says about a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TabPreflight {
    /// The tab is there — the happy path.
    #[default]
    Exists,
    /// A well-formed listing without the id: the only rejecting answer.
    Missing,
    /// Camofox could not be asked at all: must never reject.
    Unreachable,
}

impl Driver {
    fn fill_fails(mut self) -> Self {
        self.fill_fails = AtomicBool::new(true);
        self
    }

    fn tab_missing(mut self) -> Self {
        self.tab_preflight = Mutex::new(TabPreflight::Missing);
        self
    }

    fn tab_unreachable(mut self) -> Self {
        self.tab_preflight = Mutex::new(TabPreflight::Unreachable);
        self
    }

    /// Change the preflight's answer after the harness was built.
    fn set_tab_preflight(&self, answer: TabPreflight) {
        if let Ok(mut slot) = self.tab_preflight.lock() {
            *slot = answer;
        }
    }

    fn click_fails(mut self) -> Self {
        self.click_fails = AtomicBool::new(true);
        self
    }

    fn capture_fails(mut self) -> Self {
        self.capture_fails = AtomicBool::new(true);
        self
    }

    /// The bytes the capture returns, so an artifact test can read them back.
    fn capture_png(mut self, png: Vec<u8>) -> Self {
        self.capture_png = Mutex::new(png);
        self
    }

    fn record(slot: &Mutex<Vec<PaymentId>>, payment_id: PaymentId) {
        if let Ok(mut ids) = slot.lock() {
            ids.push(payment_id);
        }
    }

    fn fills(&self) -> usize {
        self.fills.lock().map(|ids| ids.len()).unwrap_or_default()
    }

    fn clicks(&self) -> usize {
        self.clicks.lock().map(|ids| ids.len()).unwrap_or_default()
    }

    fn approvals(&self) -> usize {
        self.approvals
            .lock()
            .map(|ids| ids.len())
            .unwrap_or_default()
    }

    fn reviews(&self) -> usize {
        self.reviews.lock().map(|ids| ids.len()).unwrap_or_default()
    }

    fn blank_outs(&self) -> usize {
        self.blank_outs
            .lock()
            .map(|ids| ids.len())
            .unwrap_or_default()
    }

    fn settle_count(&self) -> usize {
        self.settles.lock().map(|ids| ids.len()).unwrap_or_default()
    }

    fn capture_count(&self) -> usize {
        self.captures
            .lock()
            .map(|ids| ids.len())
            .unwrap_or_default()
    }

    /// Approval-time captures (US-6, ADR 0009): taken before any click for the
    /// payment, i.e. when the approval message is built.
    fn approval_capture_count(&self) -> usize {
        self.approval_captures
            .lock()
            .map(|ids| ids.len())
            .unwrap_or_default()
    }

    /// Whether a submit click has already been recorded for this payment — the
    /// boundary between the approval capture and the result capture.
    fn clicked(&self, payment_id: PaymentId) -> bool {
        self.clicks
            .lock()
            .map(|ids| ids.contains(&payment_id))
            .unwrap_or_default()
    }

    /// How many times the create path preflighted a tab (ADR 0012).
    fn tab_checks(&self) -> usize {
        self.tab_checks
            .lock()
            .map(|tabs| tabs.len())
            .unwrap_or_default()
    }
}

impl CamofoxPort for Driver {
    fn fill_fields<'a>(&'a self, request: FillRequest<'a>) -> BoxFuture<'a, Result<(), PortError>> {
        Self::record(&self.fills, request.payment_id);
        let fails = self.fill_fails.load(Ordering::Relaxed);
        Box::pin(async move { if fails { Err(PortError) } else { Ok(()) } })
    }

    fn click_submit<'a>(
        &'a self,
        payment_id: PaymentId,
        _tab_id: &'a str,
        _submit: &'a broker::FieldTarget,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Self::record(&self.clicks, payment_id);
        let fails = self.click_fails.load(Ordering::Relaxed);
        Box::pin(async move { if fails { Err(PortError) } else { Ok(()) } })
    }

    fn wait_for_settle<'a>(
        &'a self,
        payment_id: PaymentId,
        _tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Self::record(&self.settles, payment_id);
        Box::pin(async { Ok(()) })
    }

    fn capture_masked_result<'a>(
        &'a self,
        payment_id: PaymentId,
        _tab_id: &'a str,
        _fields: &'a [broker::FieldSpec],
    ) -> BoxFuture<'a, Result<Vec<u8>, PortError>> {
        // One port method serves both screenshots (ADR 0009). Before the click
        // it is the approval capture (US-6); after it, the masked result
        // capture (US-10). Recording them apart is what lets a test say "one
        // masked result capture" without counting the approval one.
        if self.clicked(payment_id) {
            Self::record(&self.captures, payment_id);
        } else {
            Self::record(&self.approval_captures, payment_id);
        }
        let fails = self.capture_fails.load(Ordering::Relaxed);
        let png = self
            .capture_png
            .lock()
            .map(|bytes| bytes.clone())
            .unwrap_or_default();
        Box::pin(async move { if fails { Err(PortError) } else { Ok(png) } })
    }

    fn navigate_to_blank<'a>(
        &'a self,
        payment_id: PaymentId,
        _tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Self::record(&self.blank_outs, payment_id);
        Box::pin(async { Ok(()) })
    }

    fn tab_exists<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<bool, PortError>> {
        if let Ok(mut tabs) = self.tab_checks.lock() {
            tabs.push(tab_id.to_string());
        }
        let answer = self
            .tab_preflight
            .lock()
            .map(|slot| *slot)
            .unwrap_or_default();
        Box::pin(async move {
            match answer {
                TabPreflight::Exists => Ok(true),
                TabPreflight::Missing => Ok(false),
                TabPreflight::Unreachable => Err(PortError),
            }
        })
    }
}

impl DiscordPort for Driver {
    fn request_approval(
        &self,
        request: ApprovalRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Self::record(&self.approvals, request.payment_id);
        Box::pin(async { Ok(()) })
    }

    fn request_result_review(
        &self,
        request: ResultReviewRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Self::record(&self.reviews, request.payment_id);
        Box::pin(async { Ok(()) })
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    engine: PaymentEngine,
    app: Router,
    driver: Arc<Driver>,
    cipher: Arc<CardCipher>,
    artifacts: Arc<ScreenshotStore>,
    artifacts_dir: PathBuf,
    path: PathBuf,
}

impl Harness {
    fn new(tag: &str, driver: Arc<Driver>, config: EngineConfig) -> TestResult<Self> {
        let path = temp_db_path(tag);
        let store = Arc::new(SqliteStore::open(&path)?);
        let cipher = Arc::new(CardCipher::generate());
        // One card in the vault: the approval auto-selects it, which is the
        // baseline shape (ADR 0007).
        store.add_card(&cipher, "Test card", &test_card_record()?)?;
        let artifacts_dir = temp_artifacts_dir(tag);
        let artifacts = Arc::new(ScreenshotStore::open(&artifacts_dir)?);
        let engine = PaymentEngine::new(
            Arc::clone(&store),
            Arc::clone(&driver) as Arc<dyn CamofoxPort>,
            Arc::clone(&driver) as Arc<dyn DiscordPort>,
            Arc::clone(&cipher),
            Arc::clone(&artifacts),
            config,
        );
        let app = broker::router(AppState::new(engine.clone(), keys()?));
        Ok(Self {
            engine,
            app,
            driver,
            cipher,
            artifacts,
            artifacts_dir,
            path,
        })
    }

    /// Rebuild the engine over the same database file, as a restart would.
    fn restart(&self, config: EngineConfig) -> TestResult<PaymentEngine> {
        let store = Arc::new(SqliteStore::open(&self.path)?);
        Ok(PaymentEngine::new(
            Arc::clone(&store),
            Arc::clone(&self.driver) as Arc<dyn CamofoxPort>,
            Arc::clone(&self.driver) as Arc<dyn DiscordPort>,
            Arc::clone(&self.cipher),
            Arc::clone(&self.artifacts),
            config,
        ))
    }

    async fn post(&self, key: &str, body: &NewPayment) -> TestResult<(StatusCode, Value)> {
        let request = Request::builder()
            .method("POST")
            .uri("/payments")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::from(serde_json::to_vec(body)?))?;
        collect(self.app.clone().oneshot(request).await?).await
    }

    async fn get(&self, key: &str, uri: &str) -> TestResult<(StatusCode, Value)> {
        let request = Request::builder()
            .uri(uri)
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())?;
        collect(self.app.clone().oneshot(request).await?).await
    }

    async fn create(&self, body: &NewPayment) -> TestResult<PaymentId> {
        let (status, json) = self.post(API_KEY, body).await?;
        assert_eq!(status, StatusCode::CREATED, "POST /payments: {json}");
        let id = json["payment_id"].as_str().ok_or("missing payment_id")?;
        Ok(id.parse()?)
    }

    fn view(&self, payment_id: PaymentId) -> Result<PaymentView, EngineError> {
        self.engine.view(payment_id)
    }

    /// Poll until the payment reaches `want` (the fill pipeline runs in a task).
    async fn await_state(
        &self,
        payment_id: PaymentId,
        want: PaymentState,
    ) -> TestResult<PaymentView> {
        for _ in 0..500 {
            let view = self.view(payment_id)?;
            if view.state == want {
                return Ok(view);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let actual = self.view(payment_id)?.state;
        Err(format!("expected {want:?}, still {actual:?}").into())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        remove_db(&self.path);
        let _ = std::fs::remove_dir_all(&self.artifacts_dir);
    }
}

/// Test cleanup only: removes this test's own database and WAL sidecars.
fn remove_db(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let _ = std::fs::remove_file(file);
    }
}

fn temp_artifacts_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "broker-test-artifacts-{tag}-{}-{seq}",
        std::process::id()
    ))
}

fn temp_db_path(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("broker-test-{tag}-{}-{seq}.db", std::process::id()))
}

fn keys() -> TestResult<ApiKeys> {
    Ok(ApiKeys::from_spec(&format!("{AGENT}={API_KEY}"))?)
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

/// Synthetic card values, built at runtime: no digit run ever appears in
/// source, which is what `script/no-card-digits` enforces (US-14).
fn test_card_record() -> TestResult<CardRecord> {
    Ok(CardRecord::parse(
        &"4".repeat(16),
        "12/34",
        &"1".repeat(3),
        "Test Holder",
        &"1".repeat(5),
    )?)
}

fn request(idempotency_key: &str) -> NewPayment {
    NewPayment {
        idempotency_key: idempotency_key.to_string(),
        tab_id: "tab-1".to_string(),
        cart: cart(),
        fields: vec![
            FieldSpec::Selector {
                selector: "#card".to_string(),
                field_kind: FieldKind::CardNumber,
            },
            FieldSpec::Selector {
                selector: "#cvv".to_string(),
                field_kind: FieldKind::Cvv,
            },
        ],
        submit: FieldTarget::Selector("#pay".to_string()),
    }
}

async fn collect(response: axum::response::Response) -> TestResult<(StatusCode, Value)> {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

/// Drive a payment to `submitting` with the latch committed, bypassing the
/// ports — the state a crash would leave behind (US-12).
fn seed_submitting(store: &SqliteStore, request: &NewPayment) -> TestResult<PaymentId> {
    let payment_id = store.insert_pending(AGENT, request, i64::MAX)?;
    for (from, event, effect) in [
        (
            PaymentState::PendingApproval,
            PaymentEvent::Approve,
            TransitionEffect::default(),
        ),
        (
            PaymentState::Approved,
            PaymentEvent::FillStarted,
            TransitionEffect::default(),
        ),
        (
            PaymentState::Filling,
            PaymentEvent::SubmitAttempted,
            TransitionEffect {
                submit_attempted: true,
                ..TransitionEffect::default()
            },
        ),
    ] {
        store.transition(payment_id, from, event, &effect)?;
    }
    Ok(payment_id)
}

// ---------------------------------------------------------------------------
// Creation, idempotency, auth
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_payments_creates_pending_approval() -> TestResult<()> {
    let harness = Harness::new(
        "create",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let (status, body) = harness.post(API_KEY, &request("key-1")).await?;

    assert_eq!(status, StatusCode::CREATED, "POST /payments: {body}");
    assert_eq!(body["state"], json!("pending_approval"));
    assert_eq!(body["created"], json!(true));
    assert_eq!(harness.driver.approvals(), 1, "the human must be asked");
    assert_eq!(
        harness.driver.tab_checks(),
        1,
        "ADR 0012: the create path preflights the tab exactly once"
    );
    Ok(())
}

/// ADR 0012: a tab camofox says is gone is refused **before** anything is
/// persisted, so the human's one Approve click is never spent on a payment that
/// could not be filled.
#[tokio::test]
async fn create_payment_rejects_a_payment_whose_tab_is_gone() -> TestResult<()> {
    let harness = Harness::new(
        "tab-gone",
        Arc::new(Driver::default().tab_missing()),
        EngineConfig::default(),
    )?;

    let (status, body) = harness.post(API_KEY, &request("gone-key")).await?;

    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
    assert_eq!(body["error"]["code"], json!("invalid_request"));
    assert_eq!(
        body["error"]["message"],
        json!(broker::TAB_NOT_FOUND),
        "a static message, never an echo of agent text"
    );
    assert_eq!(harness.driver.tab_checks(), 1);
    assert_eq!(
        harness.driver.approvals(),
        0,
        "no approval may be posted for a payment that cannot be filled"
    );
    assert!(
        harness
            .engine
            .store()
            .find_by_idempotency_key(AGENT, "gone-key")?
            .is_none(),
        "nothing is persisted, so the key is still free for the retry"
    );
    Ok(())
}

/// ADR 0012: the preflight must **never** brick payment creation. A camofox
/// that cannot be asked is not a "no": creation proceeds exactly as before and
/// the fill-time failure semantics stand.
#[tokio::test]
async fn create_payment_proceeds_when_the_tab_preflight_cannot_reach_camofox() -> TestResult<()> {
    let harness = Harness::new(
        "tab-unreachable",
        Arc::new(Driver::default().tab_unreachable()),
        EngineConfig::default(),
    )?;

    let (status, body) = harness.post(API_KEY, &request("blip-key")).await?;

    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["state"], json!("pending_approval"));
    assert_eq!(body["created"], json!(true));
    assert_eq!(harness.driver.tab_checks(), 1);
    assert_eq!(harness.driver.approvals(), 1, "the human is still asked");
    Ok(())
}

/// ADR 0012: a replay of an accepted request keeps answering with the original
/// payment even if its tab has died since. The preflight is skipped on the
/// dedupe fast path, so US-13 idempotency is not turned into a 400.
#[tokio::test]
async fn idempotent_replay_skips_the_tab_preflight() -> TestResult<()> {
    let harness = Harness::new(
        "dedupe-preflight",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;

    let (first_status, first) = harness.post(API_KEY, &request("replay-key")).await?;
    assert_eq!(first_status, StatusCode::CREATED);

    // The tab dies while the payment is open; the replay must not notice.
    harness.driver.set_tab_preflight(TabPreflight::Missing);
    let (second_status, second) = harness.post(API_KEY, &request("replay-key")).await?;

    assert_eq!(second_status, StatusCode::OK, "body: {second}");
    assert_eq!(second["created"], json!(false));
    assert_eq!(
        second["payment_id"], first["payment_id"],
        "US-13: the replay still answers with the original payment"
    );
    assert_eq!(
        harness.driver.tab_checks(),
        1,
        "only the creating POST preflights"
    );
    Ok(())
}

#[tokio::test]
async fn idempotency_key_dedupe_returns_same_payment_id() -> TestResult<()> {
    let harness = Harness::new(
        "dedupe",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;

    let (first_status, first) = harness.post(API_KEY, &request("same-key")).await?;
    let (second_status, second) = harness.post(API_KEY, &request("same-key")).await?;

    assert_eq!(first_status, StatusCode::CREATED);
    assert_eq!(second_status, StatusCode::OK, "a dedupe is not a creation");
    assert_eq!(
        first["payment_id"], second["payment_id"],
        "US-13: one payment"
    );
    assert_eq!(second["created"], json!(false));
    Ok(())
}

#[tokio::test]
async fn idempotency_dedupe_survives_restart() -> TestResult<()> {
    let harness = Harness::new(
        "dedupe-restart",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("restart-key")).await?;

    // A second store over the same file stands in for a broker restart.
    let restarted = harness.restart(EngineConfig::default())?;
    let again = restarted
        .create_payment(AGENT, request("restart-key"))
        .await?;

    assert_eq!(
        again.payment_id, payment_id,
        "the unique index outlives the process"
    );
    assert!(!again.created, "a restart must not mint a second payment");
    Ok(())
}

#[tokio::test]
async fn missing_or_wrong_api_key_is_401() -> TestResult<()> {
    let harness = Harness::new("auth", Arc::new(Driver::default()), EngineConfig::default())?;
    let payment_id = harness.create(&request("auth-key")).await?;

    let (bad_post, _) = harness.post("wrong-key", &request("auth-key-2")).await?;
    let (no_get, _) = harness
        .get("wrong-key", &format!("/payments/{payment_id}"))
        .await?;
    let (no_wait, _) = harness
        .get(
            "wrong-key",
            &format!("/payments/{payment_id}/wait?timeout=1"),
        )
        .await?;

    assert_eq!(bad_post, StatusCode::UNAUTHORIZED);
    assert_eq!(no_get, StatusCode::UNAUTHORIZED);
    assert_eq!(no_wait, StatusCode::UNAUTHORIZED);
    Ok(())
}

// ---------------------------------------------------------------------------
// The happy path and the two refusals
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approve_walks_filling_submitting_to_awaiting_result_review() -> TestResult<()> {
    let harness = Harness::new(
        "approve",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("approve-key")).await?;

    assert_eq!(
        harness.engine.approve(payment_id, None)?,
        broker::DecisionResult::Applied
    );
    let view = harness
        .await_state(payment_id, PaymentState::AwaitingResultReview)
        .await?;

    assert_eq!(view.state, PaymentState::AwaitingResultReview);
    assert_eq!(
        harness.driver.fills(),
        1,
        "one fill for the approved payment"
    );
    assert_eq!(harness.driver.clicks(), 1, "one click, exactly once");
    assert_eq!(harness.driver.reviews(), 1, "US-10: the human is asked");
    assert!(harness.engine.store().load(payment_id)?.submit_attempted);
    assert_eq!(
        harness.driver.settle_count(),
        1,
        "the page settles before the capture"
    );
    assert_eq!(
        harness.driver.capture_count(),
        1,
        "exactly one masked capture per payment"
    );
    Ok(())
}

#[tokio::test]
async fn submit_click_issued_exactly_once() -> TestResult<()> {
    let harness = Harness::new("once", Arc::new(Driver::default()), EngineConfig::default())?;
    let payment_id = harness.create(&request("once-key")).await?;
    harness.engine.approve(payment_id, None)?;
    harness
        .await_state(payment_id, PaymentState::AwaitingResultReview)
        .await?;

    // A replayed Approve click must not click again (spec §6 stale clicks).
    let replayed = harness.engine.approve(payment_id, None)?;

    assert_eq!(replayed, broker::DecisionResult::Expired);
    assert_eq!(harness.driver.clicks(), 1, "the submit latch holds");
    Ok(())
}

/// The latch is on disk, so a restart can never produce a second click: a
/// fresh process finds the latch committed, recovers the payment as
/// `ambiguous`, and refuses the replay (US-12, AGENTS.md rule 3).
#[tokio::test]
async fn submit_latch_holds_across_restart() -> TestResult<()> {
    let path = temp_db_path("latch-restart");
    let store = Arc::new(SqliteStore::open(&path)?);
    // The exact state a crash between `COMMIT(latch)` and the click leaves.
    let payment_id = seed_submitting(&store, &request("latch-restart-key"))?;
    assert!(
        store.load(payment_id)?.submit_attempted,
        "the latch was committed before the click"
    );

    let driver = Arc::new(Driver::default());
    let restarted = PaymentEngine::new(
        Arc::clone(&store),
        Arc::clone(&driver) as Arc<dyn CamofoxPort>,
        Arc::clone(&driver) as Arc<dyn DiscordPort>,
        Arc::new(CardCipher::generate()),
        Arc::new(ScreenshotStore::open(temp_artifacts_dir("latch-restart"))?),
        EngineConfig::default(),
    );
    restarted.recover()?;

    assert_eq!(
        restarted.view(payment_id)?.state,
        PaymentState::Ambiguous,
        "a latched payment recovered after restart is ambiguous"
    );
    // And a replayed Approve cannot resurrect it or click again.
    assert_eq!(
        restarted.approve(payment_id, None)?,
        broker::DecisionResult::Expired
    );
    assert_eq!(driver.clicks(), 0, "the restarted broker never clicks");
    assert_eq!(driver.fills(), 0, "the restarted broker never fills");
    remove_db(&path);
    Ok(())
}

#[tokio::test]
async fn decline_never_touches_camofox() -> TestResult<()> {
    let harness = Harness::new(
        "decline",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("decline-key")).await?;

    let decision = harness.engine.decline(payment_id)?;
    let view = harness.view(payment_id)?;

    assert_eq!(decision, broker::DecisionResult::Applied);
    assert_eq!(view.state, PaymentState::Declined, "US-8");
    assert_eq!(harness.driver.fills(), 0, "nothing may be filled");
    assert_eq!(harness.driver.clicks(), 0, "nothing may be submitted");
    Ok(())
}

// ---------------------------------------------------------------------------
// Hold expiry and late clicks (US-9)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hold_expiry_transitions_to_approval_timeout() -> TestResult<()> {
    let config = EngineConfig::new(Duration::from_secs(1), Duration::from_secs(120));
    let harness = Harness::new("ttl", Arc::new(Driver::default()), config)?;
    let payment_id = harness.create(&request("ttl-key")).await?;

    let view = harness
        .await_state(payment_id, PaymentState::ApprovalTimeout)
        .await?;

    assert_eq!(view.state, PaymentState::ApprovalTimeout);
    assert_eq!(
        view.terminal_reason,
        Some(broker::TerminalReason::HoldExpired)
    );
    assert_eq!(harness.driver.fills(), 0, "no approval, no fill");
    Ok(())
}

#[tokio::test]
async fn late_approve_after_timeout_is_rejected_nothing_filled() -> TestResult<()> {
    let config = EngineConfig::new(Duration::from_secs(1), Duration::from_secs(120));
    let harness = Harness::new("late", Arc::new(Driver::default()), config)?;
    let payment_id = harness.create(&request("late-key")).await?;
    harness
        .await_state(payment_id, PaymentState::ApprovalTimeout)
        .await?;

    let decision = harness.engine.approve(payment_id, None)?;

    assert_eq!(decision, broker::DecisionResult::Expired, "US-9");
    assert_eq!(harness.driver.fills(), 0, "a late Approve fills nothing");
    assert_eq!(harness.driver.clicks(), 0, "a late Approve submits nothing");
    Ok(())
}

#[tokio::test]
async fn late_decline_after_timeout_closes_as_approval_timeout() -> TestResult<()> {
    let config = EngineConfig::new(Duration::from_secs(1), Duration::from_secs(120));
    let harness = Harness::new("late-decline", Arc::new(Driver::default()), config)?;
    let payment_id = harness.create(&request("late-decline-key")).await?;
    harness
        .await_state(payment_id, PaymentState::ApprovalTimeout)
        .await?;

    let decision = harness.engine.decline(payment_id)?;

    assert_eq!(
        decision,
        broker::DecisionResult::Expired,
        "both buttons are late after the hold"
    );
    assert_eq!(
        harness.view(payment_id)?.state,
        PaymentState::ApprovalTimeout,
        "a late Decline must not rewrite the close reason"
    );
    assert_eq!(harness.driver.fills(), 0);
    Ok(())
}

// ---------------------------------------------------------------------------
// Pre-submit and post-submit failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn camofox_fill_error_aborts_before_submit() -> TestResult<()> {
    let driver = Arc::new(Driver::default().fill_fails());
    let harness = Harness::new("fill-fail", driver, EngineConfig::default())?;
    let payment_id = harness.create(&request("fill-fail-key")).await?;
    harness.engine.approve(payment_id, None)?;

    let view = harness
        .await_state(payment_id, PaymentState::AbortedBeforeSubmit)
        .await?;

    assert_eq!(view.state, PaymentState::AbortedBeforeSubmit);
    assert_eq!(harness.driver.clicks(), 0, "a fill error must not click");
    assert!(!harness.engine.store().load(payment_id)?.submit_attempted);
    Ok(())
}

#[tokio::test]
async fn click_disconnect_yields_ambiguous_never_retry() -> TestResult<()> {
    let driver = Arc::new(Driver::default().click_fails());
    let harness = Harness::new("click-fail", driver, EngineConfig::default())?;
    let payment_id = harness.create(&request("click-fail-key")).await?;
    harness.engine.approve(payment_id, None)?;

    let view = harness
        .await_state(payment_id, PaymentState::Ambiguous)
        .await?;

    assert_eq!(view.state, PaymentState::Ambiguous, "spec §7: never retry");
    assert!(
        harness.engine.store().load(payment_id)?.submit_attempted,
        "the latch was committed before the click"
    );
    assert_eq!(harness.driver.clicks(), 1);
    Ok(())
}

#[tokio::test]
async fn crash_recovery_marks_inflight_submitting_ambiguous() -> TestResult<()> {
    let path = temp_db_path("recovery");
    let store = Arc::new(SqliteStore::open(&path)?);
    let payment_id = seed_submitting(&store, &request("recovery-key"))?;

    // A fresh process finds the row in `submitting` and cannot prove the click
    // landed, so it must go ambiguous rather than retry (US-12, ADR 0001).
    let driver = Arc::new(Driver::default());
    let engine = PaymentEngine::new(
        Arc::clone(&store),
        Arc::clone(&driver) as Arc<dyn CamofoxPort>,
        Arc::clone(&driver) as Arc<dyn DiscordPort>,
        Arc::new(CardCipher::generate()),
        Arc::new(ScreenshotStore::open(temp_artifacts_dir("recovery"))?),
        EngineConfig::default(),
    );
    engine.recover()?;
    let view = engine.view(payment_id)?;

    assert_eq!(view.state, PaymentState::Ambiguous);
    assert_eq!(
        view.terminal_reason,
        Some(broker::TerminalReason::CrashRecovery)
    );
    assert_eq!(driver.clicks(), 0, "recovery never clicks");
    remove_db(&path);
    Ok(())
}

#[tokio::test]
async fn crash_recovery_aborts_presubmit_and_expires_stale_holds() -> TestResult<()> {
    let path = temp_db_path("recovery-presubmit");
    let store = Arc::new(SqliteStore::open(&path)?);
    // `filling` with no latch: the process died before any click.
    let filling = store.insert_pending(AGENT, &request("recovery-filling"), i64::MAX)?;
    store.transition(
        filling,
        PaymentState::PendingApproval,
        PaymentEvent::Approve,
        &TransitionEffect::default(),
    )?;
    store.transition(
        filling,
        PaymentState::Approved,
        PaymentEvent::FillStarted,
        &TransitionEffect::default(),
    )?;
    // `pending_approval` whose hold already expired while nobody was running.
    let expired = store.insert_pending(AGENT, &request("recovery-expired"), 0)?;

    let driver = Arc::new(Driver::default());
    let engine = PaymentEngine::new(
        Arc::clone(&store),
        Arc::clone(&driver) as Arc<dyn CamofoxPort>,
        Arc::clone(&driver) as Arc<dyn DiscordPort>,
        Arc::new(CardCipher::generate()),
        Arc::new(ScreenshotStore::open(temp_artifacts_dir(
            "recovery-presubmit",
        ))?),
        EngineConfig::default(),
    );
    engine.recover()?;

    assert_eq!(
        engine.view(filling)?.state,
        PaymentState::AbortedBeforeSubmit,
        "pre-submit crash: nothing was clicked"
    );
    assert_eq!(
        engine.view(expired)?.state,
        PaymentState::ApprovalTimeout,
        "an expired hold does not survive a restart"
    );
    remove_db(&path);
    Ok(())
}

// ---------------------------------------------------------------------------
// Outcomes and stale interactions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outcome_buttons_map_to_terminal_states() -> TestResult<()> {
    let harness = Harness::new(
        "outcomes",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;

    let mut reached = Vec::new();
    for (index, outcome) in [
        Outcome::Succeeded {
            order_reference: Some(OrderReference::parse("MC-000123")?),
        },
        Outcome::FailedNoCharge,
        Outcome::Ambiguous,
    ]
    .into_iter()
    .enumerate()
    {
        let payment_id = harness
            .create(&request(&format!("outcome-key-{index}")))
            .await?;
        harness.engine.approve(payment_id, None)?;
        harness
            .await_state(payment_id, PaymentState::AwaitingResultReview)
            .await?;
        let decision = harness.engine.report_outcome(payment_id, outcome)?;
        assert_eq!(decision, broker::DecisionResult::Applied);
        reached.push(harness.view(payment_id)?.state);
    }

    assert_eq!(
        reached,
        vec![
            PaymentState::Succeeded,
            PaymentState::FailedNoCharge,
            PaymentState::Ambiguous
        ],
        "each button has its own terminal state (spec §6)"
    );

    // spec §7: every settled payment's tab is released as `about:blank`, so a
    // card value cannot be read back out of the page. Containment is
    // fire-and-forget, so wait for the spawned tasks.
    for _ in 0..500 {
        if harness.driver.blank_outs() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        harness.driver.blank_outs(),
        3,
        "each terminal outcome contains its tab exactly once"
    );
    Ok(())
}

#[tokio::test]
async fn stale_interaction_on_terminal_payment_rejected() -> TestResult<()> {
    let harness = Harness::new(
        "stale",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("stale-key")).await?;
    harness.engine.decline(payment_id)?;

    let before = harness.view(payment_id)?;
    let decision = harness.engine.report_outcome(
        payment_id,
        Outcome::Succeeded {
            order_reference: None,
        },
    )?;
    let after = harness.view(payment_id)?;

    assert_eq!(decision, broker::DecisionResult::Expired);
    assert_eq!(after.state, before.state, "a settled payment stays settled");
    Ok(())
}

// ---------------------------------------------------------------------------
// Long-poll (ADR 0004)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wait_wakes_on_state_change() -> TestResult<()> {
    let harness = Harness::new(
        "wait-wake",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("wait-key")).await?;

    let waiting = {
        let engine = harness.engine.clone();
        tokio::spawn(async move { engine.wait(payment_id, Some(Duration::from_secs(30))).await })
    };
    // Give the waiter a moment to park on the channel, then move the machine.
    tokio::time::sleep(Duration::from_millis(50)).await;
    harness.engine.decline(payment_id)?;

    let view = join(waiting).await?;
    assert_eq!(
        view.state,
        PaymentState::Declined,
        "the wake carries the change"
    );
    Ok(())
}

#[tokio::test]
async fn wait_timeout_returns_current_non_terminal_state_with_200() -> TestResult<()> {
    let harness = Harness::new(
        "wait-timeout",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("wait-timeout-key")).await?;

    let started = std::time::Instant::now();
    let (status, body) = harness
        .get(API_KEY, &format!("/payments/{payment_id}/wait?timeout=1"))
        .await?;

    assert_eq!(status, StatusCode::OK, "a timeout is 200, not an error");
    assert_eq!(body["state"], json!("pending_approval"));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the wait was bounded"
    );
    Ok(())
}

#[tokio::test]
async fn wait_returns_immediately_on_a_terminal_payment() -> TestResult<()> {
    let harness = Harness::new(
        "wait-terminal",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("wait-terminal-key")).await?;
    harness.engine.decline(payment_id)?;

    let (status, body) = harness
        .get(API_KEY, &format!("/payments/{payment_id}/wait?timeout=30"))
        .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"], json!("declined"));
    Ok(())
}

async fn join(handle: JoinHandle<Result<PaymentView, EngineError>>) -> TestResult<PaymentView> {
    match handle.await {
        Ok(result) => Ok(result?),
        Err(error) => Err(error.into()),
    }
}

// ---------------------------------------------------------------------------
// Security boundary (AGENTS.md rules 6–7) and history
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_responses_never_contain_card_value_fields() -> TestResult<()> {
    let harness = Harness::new(
        "boundary",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("boundary-key")).await?;

    let (status, body) = harness
        .get(API_KEY, &format!("/payments/{payment_id}"))
        .await?;
    assert_eq!(status, StatusCode::OK);

    let mut keys = Vec::new();
    collect_keys(&body, &mut keys);
    let forbidden = [
        "card_number",
        "pan",
        "cvv",
        "expiry",
        "cardholder_name",
        "billing_postcode",
    ];
    for key in &keys {
        assert!(
            !forbidden.contains(&key.as_str()),
            "API response leaked a card field name: {key}"
        );
    }
    // No 13–19 digit run anywhere: neither a PAN nor a last-four may appear.
    let serialized = serde_json::to_string(&body)?;
    assert!(
        !contains_long_digit_run(&serialized),
        "API response contains a card-shaped digit run"
    );
    Ok(())
}

#[tokio::test]
async fn every_legal_transition_is_recorded_in_history() -> TestResult<()> {
    let harness = Harness::new(
        "history",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("history-key")).await?;
    harness.engine.approve(payment_id, None)?;
    harness
        .await_state(payment_id, PaymentState::AwaitingResultReview)
        .await?;
    harness.engine.report_outcome(
        payment_id,
        Outcome::Succeeded {
            order_reference: Some(OrderReference::parse("MC-42")?),
        },
    )?;

    let history = harness.engine.store().history(payment_id)?;
    let states: Vec<PaymentState> = history.iter().map(|(_, to, _)| *to).collect();

    assert_eq!(
        states,
        vec![
            PaymentState::PendingApproval,
            PaymentState::Approved,
            PaymentState::Filling,
            PaymentState::Submitting,
            PaymentState::AwaitingResultReview,
            PaymentState::Succeeded,
        ],
        "the append-only log is the product's history (ADR 0001)"
    );
    Ok(())
}

#[tokio::test]
async fn store_rejects_a_foreign_state_change() -> TestResult<()> {
    let harness = Harness::new("cas", Arc::new(Driver::default()), EngineConfig::default())?;
    let payment_id = harness.create(&request("cas-key")).await?;
    harness.engine.approve(payment_id, None)?;
    harness
        .await_state(payment_id, PaymentState::AwaitingResultReview)
        .await?;

    // The compare-and-set must refuse a transition from a state we are not in.
    let result = harness.engine.store().transition(
        payment_id,
        PaymentState::PendingApproval,
        PaymentEvent::Decline,
        &TransitionEffect::default(),
    );

    assert!(
        matches!(result, Err(StoreError::Conflict { .. })),
        "a stale from-state cannot move the machine"
    );
    Ok(())
}

/// The store is the single writer of `payments.state` and refuses any pair the
/// spec §4 table does not list — `pending_approval → filling` would fill a card
/// before approval (AGENTS.md rule 7), so it must be impossible to ask for.
#[tokio::test]
async fn store_refuses_a_transition_the_spec_does_not_list() -> TestResult<()> {
    let harness = Harness::new(
        "illegal",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;
    let payment_id = harness.create(&request("illegal-key")).await?;

    // `FillStarted` is only legal from `approved`; from `pending_approval` it is
    // the pre-approval fill that rule 7 forbids.
    let illegal = harness.engine.store().transition(
        payment_id,
        PaymentState::PendingApproval,
        PaymentEvent::FillStarted,
        &TransitionEffect::default(),
    );
    // And a terminal payment accepts nothing at all.
    harness.engine.decline(payment_id)?;
    let after_terminal = harness.engine.store().transition(
        payment_id,
        PaymentState::Declined,
        PaymentEvent::Approve,
        &TransitionEffect::default(),
    );

    assert!(
        matches!(illegal, Err(StoreError::Illegal(_))),
        "the table, not the caller, decides what is legal"
    );
    assert!(
        matches!(after_terminal, Err(StoreError::Illegal(_))),
        "a terminal state accepts nothing (stale-click rejection)"
    );
    assert_eq!(
        harness.view(payment_id)?.state,
        PaymentState::Declined,
        "a refused transition writes nothing"
    );
    assert_eq!(harness.driver.fills(), 0, "nothing could have been filled");
    Ok(())
}

// ---------------------------------------------------------------------------
// The approval-time screenshot (US-6, ADR 0009)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approval_capture_is_stored_at_request_time() -> TestResult<()> {
    // A capture that returns recognisable bytes, so "stored verbatim" is
    // checkable. Not a real PNG: the store is byte-transparent.
    let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let harness = Harness::new(
        "approval-capture",
        Arc::new(Driver::default().capture_png(png.clone())),
        EngineConfig::default(),
    )?;

    let payment_id = harness.create(&request("approval-capture-key")).await?;

    assert_eq!(
        harness.driver.approval_capture_count(),
        1,
        "US-6: the approval message carries a broker-captured screenshot"
    );
    assert_eq!(
        harness.driver.capture_count(),
        0,
        "no result capture before the human has approved"
    );
    let path = harness.artifacts.path(payment_id, ArtifactKind::Approval);
    assert_eq!(
        std::fs::read(&path)?,
        png,
        "the approval artifact is keyed by payment id and stored verbatim"
    );
    Ok(())
}

#[tokio::test]
async fn duplicate_post_does_not_recapture_or_repost() -> TestResult<()> {
    let harness = Harness::new(
        "approval-capture-dedupe",
        Arc::new(Driver::default()),
        EngineConfig::default(),
    )?;

    let first = harness.create(&request("approval-dedupe-key")).await?;
    let (status, second) = harness
        .post(API_KEY, &request("approval-dedupe-key"))
        .await?;

    assert_eq!(status, StatusCode::OK, "a dedupe is not a creation");
    assert_eq!(second["payment_id"], json!(first.to_string()));
    assert_eq!(
        harness.driver.approval_capture_count(),
        1,
        "a deduped POST must not screenshot the tab again"
    );
    assert_eq!(
        harness.driver.approvals(),
        1,
        "a deduped POST must not post a second approval message"
    );
    Ok(())
}

#[tokio::test]
async fn capture_failure_still_requests_approval() -> TestResult<()> {
    let harness = Harness::new(
        "approval-capture-fail",
        Arc::new(Driver::default().capture_fails()),
        EngineConfig::default(),
    )?;

    let payment_id = harness
        .create(&request("approval-capture-fail-key"))
        .await?;

    assert_eq!(
        harness.view(payment_id)?.state,
        PaymentState::PendingApproval,
        "a capture failure must not fail the POST (US-6)"
    );
    assert_eq!(
        harness.driver.approvals(),
        1,
        "the human still gets buttons, just no picture"
    );
    assert!(
        !harness
            .artifacts
            .path(payment_id, ArtifactKind::Approval)
            .exists(),
        "no artifact is written when the capture fails"
    );
    Ok(())
}

fn collect_keys(value: &Value, keys: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                keys.push(key.clone());
                collect_keys(child, keys);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_keys(item, keys);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn contains_long_digit_run(text: &str) -> bool {
    let mut run = 0;
    for character in text.chars() {
        if character.is_ascii_digit() {
            run += 1;
            if run >= 13 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}
