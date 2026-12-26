//! End-to-end acceptance tests for SPEC §9 / §13 step 7 (beads till-ipx, till-8):
//!
//! > End-to-end against mock-checkout driven by test harness approvals:
//! > `/stats` proves exactly one submit per payment incl. across broker
//! > restart; fill never touches `/evaluate`; screenshots masked.
//!
//! The file holds the full matrix — all four mock modes, the crash-recovery
//! path and the idempotent-retry path — plus the provider-iframe fixture
//! (ADR 0010, till-55w).
//!
//! # Why these tests are `#[ignore]`d
//!
//! They drive a **real browser**, so they need a live camofox instance and are
//! not part of `script/checks`. Camofox ≥ 1.16 is the documented prerequisite
//! (SPEC §7, ADR 0005); on 1.13.0 every assertion here still holds — the fill,
//! submit-once and masking behaviour is version-independent — but nothing
//! exercises the bus-redaction property, which no HTTP-side test can observe on
//! any version (upstream #9436). Run them on the test host with `script/e2e`,
//! which also captures the stack's logs and database for the redaction audit:
//!
//! ```console
//! TILL_CAMOFOX_URL=http://localhost:9377 TILL_CAMOFOX_USER_ID=jamie \
//! TILL_MOCK_CHECKOUT_URL=http://mock-checkout:9390 \
//! TILL_MOCK_CHECKOUT_PROVIDER_URL=http://mock-checkout:9391 \
//! TILL_MOCK_CHECKOUT_STATS_URL=http://localhost:9390 \
//!   cargo test -p broker --test e2e_mock_checkout -- --ignored --nocapture
//! ```
//!
//! # Where the mock site lives
//!
//! The camofox container cannot reach the host on any port (spike note 1), so
//! anything the browser loads must be reachable from *its* vantage. Two
//! configurations are supported, and the tests behave identically in both:
//!
//! * **In-process** (default): the mock site is served on an ephemeral
//!   localhost port, for a dev machine running camofox natively or with host
//!   networking.
//! * **External** (`TILL_MOCK_CHECKOUT_URL` set): the site runs as a sibling
//!   container on the camofox network (spike note 2). The browser is navigated
//!   to the container-vantage name; `/stats` may be read from a different,
//!   host-vantage name (`TILL_MOCK_CHECKOUT_STATS_URL`), because a container
//!   DNS name does not resolve on the host and a published port does not
//!   resolve inside the camofox container.
//!
//! # What is real and what is a harness
//!
//! * **Real:** HTTP API, state machine, SQLite persistence, the Camofox client
//!   and fill engine, the browser performing the fill and the click, and the
//!   mock checkout's own submission counter.
//! * **Harness:** the Discord side. Approvals and outcome clicks are performed
//!   in-process by [`HarnessDiscord`] instead of by a human clicking buttons —
//!   exactly what the acceptance criterion means by "test harness approvals".
//!   It also records whether the result screenshot was already in the artifact
//!   store when the review was requested, which is how "screenshots masked and
//!   handed over before the human sees them" is asserted.
//! * **Fault injection:** [`ParkedClickCamofox`] is a per-test port script (not
//!   a fake — it delegates to the real fill engine) that loses contact with
//!   Camofox after the click, which is how the crash-during-`submitting`
//!   recovery path (US-12) is exercised live.
//!
//! Every `/stats` assertion is a **delta from the counter's value at test
//! start**, not an absolute, and `script/e2e` runs the suite with
//! `--test-threads=1`: in external mode all tests share one containerized
//! counter, so absolute counts would only hold for the first test and a
//! parallel run could interleave submissions.
//!
//! No card data exists in this file: the card is built at runtime from
//! repeated digits (`script/no-card-digits`, US-14).

use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use broker::{
    ApprovalRequest, ArtifactKind, BoxFuture, CamofoxPort, CardCipher, CardRecord, Cart, CartItem,
    DecisionResult, DiscordPort, EngineConfig, FieldKind, FieldSpec, FieldTarget, FillRequest,
    NewPayment, OrderReference, Outcome, PaymentEngine, PaymentId, PaymentState, PortError,
    ResultReviewRequest, ScreenshotStore, SqliteStore,
};
use camofox_client::{CamofoxClient, CamofoxConfig, CamofoxFillEngine, SettleConfig};
use mock_checkout::Config as MockConfig;
use mock_checkout::Mode;

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const AGENT: &str = "jamie";

/// Browser-vantage base URL of the mock site. Unset ⇒ serve it in-process.
const MOCK_CHECKOUT_URL_ENV_VAR: &str = "TILL_MOCK_CHECKOUT_URL";

/// Browser-vantage base URL of the provider origin (defaults to the shop URL).
const MOCK_CHECKOUT_PROVIDER_URL_ENV_VAR: &str = "TILL_MOCK_CHECKOUT_PROVIDER_URL";

/// Host-vantage base URL used to read `/stats` (defaults to the shop URL).
const MOCK_CHECKOUT_STATS_URL_ENV_VAR: &str = "TILL_MOCK_CHECKOUT_STATS_URL";

// ---------------------------------------------------------------------------
// Harness Discord: approvals and outcome clicks without a human
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct HarnessDiscord {
    /// Set when a result review was requested; records whether the masked
    /// artifact already existed at that moment.
    review_saw_artifact: Mutex<Vec<bool>>,
    payments: Mutex<Vec<PaymentId>>,
    artifacts: Mutex<Option<Arc<ScreenshotStore>>>,
}

impl HarnessDiscord {
    fn with_artifacts(artifacts: Arc<ScreenshotStore>) -> Arc<Self> {
        let discord = Arc::new(Self::default());
        if let Ok(mut slot) = discord.artifacts.lock() {
            *slot = Some(artifacts);
        }
        discord
    }

    fn review_saw_artifact(&self) -> Vec<bool> {
        self.review_saw_artifact
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl DiscordPort for HarnessDiscord {
    fn request_approval(
        &self,
        request: ApprovalRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        if let Ok(mut payments) = self.payments.lock() {
            payments.push(request.payment_id);
        }
        Box::pin(async { Ok(()) })
    }

    fn request_result_review(
        &self,
        request: ResultReviewRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        // US-10: the human must never be shown an unmasked page. By the time
        // this is called the engine has already masked and stored the capture.
        let present = self
            .artifacts
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .map(|store| {
                store
                    .path(request.payment_id, ArtifactKind::Result)
                    .exists()
            })
            .unwrap_or(false);
        if let Ok(mut seen) = self.review_saw_artifact.lock() {
            seen.push(present);
        }
        Box::pin(async { Ok(()) })
    }
}

// ---------------------------------------------------------------------------
// Fault injection: a broker that dies after the click
// ---------------------------------------------------------------------------

/// A per-test [`CamofoxPort`] script (note 7: port scripts live in the broker's
/// own tests and are not contract fakes — every call goes to the real fill
/// engine).
///
/// `click_submit` performs the real click and then never returns: the
/// submit-once latch is already committed (AGENTS.md rule 3), the click landed,
/// and the process is gone before it can observe that — precisely the state
/// [`PaymentEngine::recover`] must resolve to `ambiguous` (US-12).
#[derive(Debug)]
struct ParkedClickCamofox {
    inner: Arc<dyn CamofoxPort>,
}

impl CamofoxPort for ParkedClickCamofox {
    fn fill_fields<'a>(&'a self, request: FillRequest<'a>) -> BoxFuture<'a, Result<(), PortError>> {
        self.inner.fill_fields(request)
    }

    fn click_submit<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
        submit: &'a FieldTarget,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async move {
            self.inner.click_submit(payment_id, tab_id, submit).await?;
            // The click landed; the broker is gone before it can observe that.
            std::future::pending::<()>().await;
            Ok(())
        })
    }

    fn wait_for_settle<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        self.inner.wait_for_settle(payment_id, tab_id)
    }

    fn capture_masked_result<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
        fields: &'a [FieldSpec],
    ) -> BoxFuture<'a, Result<Vec<u8>, PortError>> {
        self.inner.capture_masked_result(payment_id, tab_id, fields)
    }

    fn navigate_to_blank<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        self.inner.navigate_to_blank(payment_id, tab_id)
    }

    /// Delegated like every other call: the preflight must go to the real
    /// client so the live suite exercises `GET /tabs` against a live camofox
    /// (ADR 0012).
    fn tab_exists<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<bool, PortError>> {
        self.inner.tab_exists(tab_id)
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn temp_path(tag: &str, suffix: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "till-e2e-{tag}-{}-{seq}{suffix}",
        std::process::id()
    ))
}

fn card() -> TestResult<CardRecord> {
    Ok(CardRecord::parse(
        &"4".repeat(16),
        "12/34",
        &"1".repeat(3),
        "Test Holder",
        &"1".repeat(5),
    )?)
}

fn request(key: &str, tab_id: &str) -> NewPayment {
    NewPayment {
        idempotency_key: key.to_string(),
        tab_id: tab_id.to_string(),
        cart: Cart {
            merchant_origin: "http://127.0.0.1".to_string(),
            items: vec![CartItem {
                name: "Ticket".to_string(),
                quantity: Some(1),
                unit_price: Some("42.00".to_string()),
            }],
            total: "42.00".to_string(),
            currency: "USD".to_string(),
        },
        // The mock checkout's own input ids (crates/mock-checkout/src/pages.rs:
        // every field is rendered as `<input id="{field_kind}" name="{field_kind}">`,
        // and the pay button is `<button id="submit" type="submit">`).
        fields: vec![
            FieldSpec::Selector {
                selector: "#card_number".to_string(),
                field_kind: FieldKind::CardNumber,
            },
            FieldSpec::Selector {
                selector: "#expiry".to_string(),
                field_kind: FieldKind::Expiry,
            },
            FieldSpec::Selector {
                selector: "#cvv".to_string(),
                field_kind: FieldKind::Cvv,
            },
        ],
        submit: FieldTarget::Selector("#submit".to_string()),
    }
}

/// A payment whose card fields and pay button all live in the provider iframe.
///
/// The refs are the ones camofox's `buildRefs` assigns for this fixture
/// (`e1` card number, `e2` expiry, `e3` security code, `e4` Authorize), which
/// is the ordering verified live against the cross-origin fixture. A drift in
/// that ordering breaks this test, not the product.
fn iframe_request(key: &str, tab_id: &str) -> NewPayment {
    NewPayment {
        idempotency_key: key.to_string(),
        tab_id: tab_id.to_string(),
        cart: Cart {
            merchant_origin: "http://127.0.0.1".to_string(),
            items: vec![CartItem {
                name: "Ticket".to_string(),
                quantity: Some(1),
                unit_price: Some("42.00".to_string()),
            }],
            total: "42.00".to_string(),
            currency: "USD".to_string(),
        },
        fields: vec![
            FieldSpec::Ref {
                r#ref: "e1".to_string(),
                field_kind: FieldKind::CardNumber,
            },
            FieldSpec::Ref {
                r#ref: "e2".to_string(),
                field_kind: FieldKind::Expiry,
            },
            FieldSpec::Ref {
                r#ref: "e3".to_string(),
                field_kind: FieldKind::Cvv,
            },
        ],
        submit: FieldTarget::Ref("e4".to_string()),
    }
}

fn live_client() -> TestResult<CamofoxClient> {
    // `from_env` requires TILL_CAMOFOX_URL + TILL_CAMOFOX_USER_ID on the host.
    let config = CamofoxConfig::from_env()?;
    Ok(CamofoxClient::new(config)?)
}

// ---------------------------------------------------------------------------
// The mock checkout site, in-process or as a sibling container
// ---------------------------------------------------------------------------

/// A `GET /stats` body (`crates/mock-checkout/src/routes.rs` `StatsResponse`).
#[derive(Debug, serde::Deserialize)]
struct StatsBody {
    total: u64,
    #[serde(default)]
    by_mode: BTreeMap<String, u64>,
}

/// How the test reads the mock site's submission counter.
enum StatsSource {
    /// The site runs in this process; read the shared counter directly.
    InProcess(Arc<mock_checkout::AppState>),
    /// The site runs elsewhere; read `/stats` over HTTP.
    Http {
        base: String,
        client: reqwest::Client,
    },
}

/// Where the browser finds the mock checkout, and where the test reads its
/// submission counter.
///
/// The two vantages are deliberately separate: the browser must be navigated to
/// a URL the camofox *container* can reach, while the test process reads
/// `/stats` from the host. On the compose stack those are
/// `http://mock-checkout:9390` and `http://localhost:9390` respectively.
struct MockSite {
    /// Base URL the browser is navigated to.
    origin: String,
    /// Base URL of the provider origin — distinct from [`Self::origin`] for the
    /// cross-origin fixture (ADR 0010).
    provider_origin: String,
    stats: StatsSource,
    /// In-process listeners, aborted at cleanup.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl MockSite {
    /// The four-mode matrix site: one origin.
    async fn single(mode: Mode) -> TestResult<Self> {
        Self::resolve(mode, false).await
    }

    /// The provider-iframe site: shop and provider on two origins over one
    /// shared counter (SPEC §9, ADR 0010).
    async fn two_origins(mode: Mode) -> TestResult<Self> {
        Self::resolve(mode, true).await
    }

    async fn resolve(mode: Mode, two_origins: bool) -> TestResult<Self> {
        if let Some(origin) = env_url(MOCK_CHECKOUT_URL_ENV_VAR) {
            // Sibling container(s) on the camofox network (spike note 2).
            return Ok(Self {
                provider_origin: env_url(MOCK_CHECKOUT_PROVIDER_URL_ENV_VAR)
                    .unwrap_or_else(|| origin.clone()),
                stats: StatsSource::Http {
                    base: env_url(MOCK_CHECKOUT_STATS_URL_ENV_VAR)
                        .unwrap_or_else(|| origin.clone()),
                    client: reqwest::Client::new(),
                },
                origin,
                tasks: Vec::new(),
            });
        }

        let stats_file = temp_path("stats", ".jsonl");
        let mut config = MockConfig::new(stats_file);
        config.default_mode = mode;
        let state = Arc::new(mock_checkout::AppState::new(config)?);

        let wanted = if two_origins { 2 } else { 1 };
        let mut origins = Vec::new();
        let mut tasks = Vec::new();
        for _ in 0..wanted {
            let app = mock_checkout::router((*state).clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            origins.push(format!("http://{address}"));
            tasks.push(tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            }));
        }
        let origin = origins.pop().ok_or("no mock origin")?;
        let provider_origin = origins.pop().unwrap_or_else(|| origin.clone());
        Ok(Self {
            origin,
            provider_origin,
            stats: StatsSource::InProcess(state),
            tasks,
        })
    }

    /// The checkout URL a tab is navigated to for `mode`.
    fn checkout_url(&self, mode: Mode) -> String {
        format!("{}/checkout?mode={mode}", self.origin)
    }

    /// The same checkout with its card fields inside a cross-origin provider
    /// iframe (SPEC §9 "Provider-iframe fixture", ADR 0010).
    fn iframe_url(&self, mode: Mode) -> String {
        format!(
            "{}/checkout?mode={mode}&layout=iframe&provider={}",
            self.origin, self.provider_origin
        )
    }

    /// The iframe checkout with the provider's **progressive-reveal** layout:
    /// the billing-postcode input does not exist until the card number is
    /// typed, which is the state the broker's recovery pass exists for
    /// (ADR 0010, second amendment; bead till-gbk).
    fn progressive_iframe_url(&self, mode: Mode) -> String {
        format!(
            "{}/checkout?mode={mode}&layout=iframe&progressive=1&provider={}",
            self.origin, self.provider_origin
        )
    }

    /// Total accepted submissions.
    async fn total(&self) -> TestResult<u64> {
        Ok(self.stats().await?.total)
    }

    /// Accepted submissions for one mode.
    async fn by_mode(&self, mode: Mode) -> TestResult<u64> {
        Ok(self
            .stats()
            .await?
            .by_mode
            .get(mode.as_str())
            .copied()
            .unwrap_or(0))
    }

    async fn stats(&self) -> TestResult<StatsBody> {
        match &self.stats {
            StatsSource::InProcess(state) => {
                let snapshot = state.counter().snapshot();
                Ok(StatsBody {
                    total: snapshot.total,
                    by_mode: snapshot.by_mode,
                })
            }
            StatsSource::Http { base, client } => Ok(client
                .get(format!("{base}/stats"))
                .send()
                .await?
                .error_for_status()?
                .json::<StatsBody>()
                .await?),
        }
    }
}

fn env_url(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
}

/// Best-effort teardown: release the tab, stop in-process listeners, remove the
/// broker's database and artifacts.
async fn cleanup(
    site: MockSite,
    client: &CamofoxClient,
    tab_id: &str,
    db_path: &Path,
    artifacts_dir: &Path,
) {
    let MockSite { origin, tasks, .. } = site;
    let _ = client.navigate(tab_id, &format!("{origin}/")).await;
    for task in tasks {
        task.abort();
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut file = db_path.as_os_str().to_owned();
        file.push(suffix);
        let _ = std::fs::remove_file(file);
    }
    let _ = std::fs::remove_dir_all(artifacts_dir);
}

// ---------------------------------------------------------------------------
// Engine assembly
// ---------------------------------------------------------------------------

fn build_engine(
    store: Arc<SqliteStore>,
    camofox: Arc<dyn CamofoxPort>,
    discord: Arc<dyn DiscordPort>,
    cipher: Arc<CardCipher>,
    artifacts: Arc<ScreenshotStore>,
) -> PaymentEngine {
    build_engine_with(
        store,
        camofox,
        discord,
        cipher,
        artifacts,
        EngineConfig::default(),
    )
}

fn build_engine_with(
    store: Arc<SqliteStore>,
    camofox: Arc<dyn CamofoxPort>,
    discord: Arc<dyn DiscordPort>,
    cipher: Arc<CardCipher>,
    artifacts: Arc<ScreenshotStore>,
    config: EngineConfig,
) -> PaymentEngine {
    PaymentEngine::new(store, camofox, discord, cipher, artifacts, config)
}

/// The broker's persistent half on fresh temp paths: a database with one
/// registered card, the deployment cipher, and the masked-artifact directory.
struct BrokerHome {
    db_path: PathBuf,
    store: Arc<SqliteStore>,
    cipher: Arc<CardCipher>,
    artifacts_dir: PathBuf,
    artifacts: Arc<ScreenshotStore>,
}

fn broker_home(tag: &str) -> TestResult<BrokerHome> {
    let db_path = temp_path(tag, ".db");
    let artifacts_dir = temp_path(&format!("{tag}-artifacts"), "");
    let store = Arc::new(SqliteStore::open(&db_path)?);
    let cipher = Arc::new(CardCipher::generate());
    store.add_card(&cipher, "Test card", &card()?)?;
    let artifacts = Arc::new(ScreenshotStore::open(&artifacts_dir)?);
    Ok(BrokerHome {
        db_path,
        store,
        cipher,
        artifacts_dir,
        artifacts,
    })
}

fn settle() -> SettleConfig {
    SettleConfig::new(Duration::from_secs(15), Duration::from_millis(250))
}

async fn await_state(
    engine: &PaymentEngine,
    payment_id: PaymentId,
    want: PaymentState,
) -> TestResult<()> {
    for _ in 0..2_000 {
        if engine.view(payment_id)?.state == want {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let actual = engine.view(payment_id)?.state;
    Err(format!("expected {want:?}, still {actual:?}").into())
}

/// Poll the mock's counter until it reports `want`, or fail after ~10s.
async fn await_stats(site: &MockSite, want: u64) -> TestResult<()> {
    for _ in 0..400 {
        if site.total().await? == want {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let actual = site.total().await?;
    Err(format!("expected {want} submission(s), saw {actual}").into())
}

// ---------------------------------------------------------------------------
// One live payment run, up to the human's result review
// ---------------------------------------------------------------------------

/// A payment that has reached `awaiting_result_review` against the live stack,
/// with the invariants every mode must satisfy already asserted.
struct Run {
    site: MockSite,
    client: CamofoxClient,
    tab_id: String,
    engine: PaymentEngine,
    payment_id: PaymentId,
    /// The mock's counter before this run started: every assertion is a delta.
    baseline: u64,
    db_path: PathBuf,
    artifacts_dir: PathBuf,
}

impl Run {
    /// Create a payment, let the harness human approve it, and wait for the
    /// result review. Asserts the two mode-independent guarantees:
    /// exactly one submission reached the merchant (SPEC §9) and the masked
    /// capture existed before the human was asked to judge it (US-10).
    async fn start(mode: Mode) -> TestResult<Self> {
        let site = MockSite::single(mode).await?;
        let client = live_client()?;
        let tab_id = client.create_tab(Some(&site.checkout_url(mode))).await?;
        // Let the page load before the fill starts.
        tokio::time::sleep(Duration::from_secs(2)).await;

        let home = broker_home("matrix")?;
        let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
        let camofox = Arc::new(CamofoxFillEngine::new(client.clone()).with_settle(settle()));
        let engine = build_engine(
            home.store,
            Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
            Arc::clone(&discord) as Arc<dyn DiscordPort>,
            home.cipher,
            Arc::clone(&home.artifacts),
        );

        let baseline = site.total().await?;
        let payment_id = engine
            .create_payment(AGENT, request(&format!("matrix-{mode}"), &tab_id))
            .await?
            .payment_id;
        engine.approve(payment_id, None)?;
        await_state(&engine, payment_id, PaymentState::AwaitingResultReview).await?;

        // SPEC §9: the button was clicked exactly once.
        assert_eq!(
            site.total().await?,
            baseline + 1,
            "exactly one submission reached the mock checkout in {mode} mode"
        );
        // US-10: the masked capture existed before the human was asked to judge it.
        assert_eq!(
            discord.review_saw_artifact(),
            vec![true],
            "the result review is only requested once the masked artifact is stored"
        );
        let png = std::fs::read(home.artifacts.path(payment_id, ArtifactKind::Result))?;
        assert!(
            png.starts_with(&[0x89, b'P', b'N', b'G']),
            "the artifact is a PNG"
        );

        Ok(Self {
            site,
            client,
            tab_id,
            engine,
            payment_id,
            baseline,
            db_path: home.db_path,
            artifacts_dir: home.artifacts_dir,
        })
    }

    /// The human classifies the result: the click is applied, the payment lands
    /// in `expected`, and the run is torn down.
    async fn classify(self, outcome: Outcome, expected: PaymentState) -> TestResult<()> {
        assert_eq!(
            self.engine.report_outcome(self.payment_id, outcome)?,
            DecisionResult::Applied,
            "the human's classification is applied"
        );
        assert_eq!(
            self.engine.view(self.payment_id)?.state,
            expected,
            "the payment ends in {expected:?}"
        );
        // Nothing was submitted twice, whatever the human said.
        assert_eq!(
            self.site.total().await?,
            self.baseline + 1,
            "the outcome click never submits again"
        );
        self.cleanup().await;
        Ok(())
    }

    async fn cleanup(self) {
        let Self {
            site,
            client,
            tab_id,
            db_path,
            artifacts_dir,
            ..
        } = self;
        cleanup(site, &client, &tab_id, &db_path, &artifacts_dir).await;
    }
}

// ---------------------------------------------------------------------------
// The matrix: one test per mock mode (SPEC §9)
// ---------------------------------------------------------------------------

/// `success` — the human confirms the order: `succeeded`.
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn matrix_success_reaches_succeeded_after_human_confirm() -> TestResult<()> {
    let run = Run::start(Mode::Success).await?;
    let reference = OrderReference::parse("order-42")?;
    run.classify(
        Outcome::Succeeded {
            order_reference: Some(reference),
        },
        PaymentState::Succeeded,
    )
    .await
}

/// `declined` — the human records "failed — no charge": `failed_no_charge`.
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn matrix_declined_reaches_failed_no_charge() -> TestResult<()> {
    let run = Run::start(Mode::Declined).await?;
    run.classify(Outcome::FailedNoCharge, PaymentState::FailedNoCharge)
        .await
}

/// `ambiguous` — the spinner never resolves and the human picks "outcome
/// unclear": `ambiguous`, which is never retried automatically (US-3).
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn matrix_ambiguous_reaches_ambiguous_via_outcome_unclear() -> TestResult<()> {
    let run = Run::start(Mode::Ambiguous).await?;
    run.classify(Outcome::Ambiguous, PaymentState::Ambiguous)
        .await
}

/// `short_hold` — the approval window closes with no click: `approval_timeout`,
/// and the late Approve is refused with nothing filled or submitted (US-9).
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn matrix_short_hold_times_out_and_rejects_late_approve() -> TestResult<()> {
    let site = MockSite::single(Mode::ShortHold).await?;
    let client = live_client()?;
    // A two-second merchant hold, so the test does not wait the full 60s.
    let tab_id = client
        .create_tab(Some(&format!(
            "{}&hold_seconds=2",
            site.checkout_url(Mode::ShortHold)
        )))
        .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let home = broker_home("shorthold")?;
    let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
    let camofox = Arc::new(CamofoxFillEngine::new(client.clone()));
    // The merchant hold is the approval deadline (D8). Three seconds is far
    // inside camofox's tab-inactivity bound, and short enough to observe.
    let engine = build_engine_with(
        home.store,
        Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        home.cipher,
        Arc::clone(&home.artifacts),
        EngineConfig::new(Duration::from_secs(3), Duration::from_secs(5)),
    );

    let baseline = site.total().await?;
    let short_hold_baseline = site.by_mode(Mode::ShortHold).await?;
    let payment_id = engine
        .create_payment(AGENT, request("short-hold-key", &tab_id))
        .await?
        .payment_id;
    await_state(&engine, payment_id, PaymentState::ApprovalTimeout).await?;

    // US-9: the late click is refused, and nothing was ever filled or submitted.
    assert_eq!(
        engine.approve(payment_id, None)?,
        DecisionResult::Expired,
        "a late Approve after approval_timeout is refused"
    );
    assert_eq!(
        site.total().await?,
        baseline,
        "nothing was submitted when the hold elapsed"
    );
    assert_eq!(
        site.by_mode(Mode::ShortHold).await?,
        short_hold_baseline,
        "no short_hold submission was recorded"
    );

    cleanup(site, &client, &tab_id, &home.db_path, &home.artifacts_dir).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Crash recovery (US-12) and idempotent retry (US-13)
// ---------------------------------------------------------------------------

/// A broker that dies with the submit-once latch committed comes back
/// `ambiguous` and never clicks again — `/stats` stays at exactly one.
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn crash_during_submitting_recovers_ambiguous_without_resubmitting() -> TestResult<()> {
    let site = MockSite::single(Mode::Success).await?;
    let client = live_client()?;
    let tab_id = client
        .create_tab(Some(&site.checkout_url(Mode::Success)))
        .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let home = broker_home("crash")?;
    let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
    let real = Arc::new(CamofoxFillEngine::new(client.clone()).with_settle(settle()));
    let parked = Arc::new(ParkedClickCamofox {
        inner: Arc::clone(&real) as Arc<dyn CamofoxPort>,
    });

    // The process that dies.
    let dying = build_engine(
        home.store,
        Arc::clone(&parked) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        Arc::clone(&home.cipher),
        Arc::clone(&home.artifacts),
    );
    let baseline = site.total().await?;
    let payment_id = dying
        .create_payment(AGENT, request("crash-key", &tab_id))
        .await?
        .payment_id;
    dying.approve(payment_id, None)?;

    // The click lands and the latch is committed; the broker never learns.
    await_stats(&site, baseline + 1).await?;
    assert_eq!(
        dying.view(payment_id)?.state,
        PaymentState::Submitting,
        "the payment is latched in submitting when the broker dies"
    );
    drop(dying);

    // A fresh process over the same database cannot prove the click.
    let restarted = build_engine(
        Arc::new(SqliteStore::open(&home.db_path)?),
        Arc::clone(&real) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        Arc::clone(&home.cipher),
        Arc::clone(&home.artifacts),
    );
    restarted.recover()?;
    assert_eq!(
        restarted.view(payment_id)?.state,
        PaymentState::Ambiguous,
        "a crash during submitting recovers as ambiguous (US-12)"
    );
    assert_eq!(
        restarted.approve(payment_id, None)?,
        DecisionResult::Expired,
        "a replayed Approve after recovery is refused"
    );

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        site.total().await?,
        baseline + 1,
        "SPEC §9: exactly one submission reached the merchant across the crash"
    );

    cleanup(site, &client, &tab_id, &home.db_path, &home.artifacts_dir).await;
    Ok(())
}

/// An agent retry of the same `idempotency_key` returns the original payment
/// and submits nothing new (US-13).
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn idempotent_replay_dedupes_and_submits_once() -> TestResult<()> {
    let site = MockSite::single(Mode::Success).await?;
    let client = live_client()?;
    let tab_id = client
        .create_tab(Some(&site.checkout_url(Mode::Success)))
        .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;

    let home = broker_home("dedupe")?;
    let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
    let camofox = Arc::new(CamofoxFillEngine::new(client.clone()).with_settle(settle()));
    let engine = build_engine(
        home.store,
        Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        home.cipher,
        Arc::clone(&home.artifacts),
    );

    let baseline = site.total().await?;
    let first = engine
        .create_payment(AGENT, request("retry-key", &tab_id))
        .await?;
    assert!(first.created, "the first POST creates the payment");

    let replay = engine
        .create_payment(AGENT, request("retry-key", &tab_id))
        .await?;
    assert_eq!(
        replay.payment_id, first.payment_id,
        "an agent retry dedupes onto the same payment"
    );
    assert!(
        !replay.created,
        "the replay does not create a second payment"
    );

    engine.approve(first.payment_id, None)?;
    await_state(
        &engine,
        first.payment_id,
        PaymentState::AwaitingResultReview,
    )
    .await?;
    assert_eq!(
        site.total().await?,
        baseline + 1,
        "the deduped retry submitted exactly once"
    );
    engine.report_outcome(first.payment_id, Outcome::FailedNoCharge)?;

    cleanup(site, &client, &tab_id, &home.db_path, &home.artifacts_dir).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// The original acceptance run: one submit, including across a restart
// ---------------------------------------------------------------------------

/// One full payment against the live stack: create → approve → fill → submit →
/// masked capture → outcome, then a broker restart that must not submit again.
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn stats_proves_exactly_one_submit_including_across_broker_restart() -> TestResult<()> {
    let site = MockSite::single(Mode::Success).await?;
    let client = live_client()?;
    // A tab on the real browser, pointed at the mock checkout's confirm screen.
    let tab_id = client
        .create_tab(Some(&site.checkout_url(Mode::Success)))
        .await?;
    // Let the page load before the fill starts.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let home = broker_home("restart")?;
    let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
    let camofox = Arc::new(CamofoxFillEngine::new(client.clone()).with_settle(settle()));
    let engine = build_engine(
        Arc::clone(&home.store),
        Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        Arc::clone(&home.cipher),
        Arc::clone(&home.artifacts),
    );

    let baseline = site.total().await?;
    let payment_id = engine
        .create_payment(AGENT, request("e2e-key", &tab_id))
        .await?
        .payment_id;
    engine.approve(payment_id, None)?;
    await_state(&engine, payment_id, PaymentState::AwaitingResultReview).await?;

    // SPEC §9: the button was clicked exactly once.
    assert_eq!(
        site.total().await?,
        baseline + 1,
        "exactly one submission reached the mock checkout"
    );

    // US-10: the masked capture existed before the human was asked to judge it.
    assert_eq!(
        discord.review_saw_artifact(),
        vec![true],
        "the result review is only requested once the masked artifact is stored"
    );
    let artifact = home.artifacts.path(payment_id, ArtifactKind::Result);
    let png = std::fs::read(&artifact)?;
    assert!(
        png.starts_with(&[0x89, b'P', b'N', b'G']),
        "the artifact is a PNG"
    );

    // The human classifies the result.
    engine.report_outcome(payment_id, Outcome::FailedNoCharge)?;

    // ---- restart: a fresh engine over the same database must not submit ----
    let restarted_store = Arc::new(SqliteStore::open(&home.db_path)?);
    let restarted = build_engine(
        restarted_store,
        Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        Arc::clone(&home.cipher),
        Arc::clone(&home.artifacts),
    );
    restarted.recover()?;

    // A replayed Approve on the restarted broker is refused; nothing re-fills.
    let replay = restarted.approve(payment_id, None)?;
    assert_eq!(
        replay,
        DecisionResult::Expired,
        "a settled payment refuses a replayed Approve"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        site.total().await?,
        baseline + 1,
        "SPEC §9: still exactly one submission after a broker restart"
    );

    cleanup(site, &client, &tab_id, &home.db_path, &home.artifacts_dir).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// The provider-iframe acceptance run (ADR 0010, till-55w)
// ---------------------------------------------------------------------------

/// The whole point of the bead: a fill and a submit that reach fields **inside
/// a cross-origin provider iframe**, where no main-frame selector can go.
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn iframe_fill_reaches_provider_and_submits_once() -> TestResult<()> {
    let client = live_client()?;
    let site = MockSite::two_origins(Mode::Success).await?;

    let tab_id = client
        .create_tab(Some(&site.iframe_url(Mode::Success)))
        .await?;
    // Let the outer page and the cross-origin frame both load.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let home = broker_home("iframe")?;
    let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
    let camofox = Arc::new(CamofoxFillEngine::new(client.clone()).with_settle(settle()));
    let engine = build_engine(
        home.store,
        Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        home.cipher,
        Arc::clone(&home.artifacts),
    );

    let baseline = site.total().await?;
    let payment_id = engine
        .create_payment(AGENT, iframe_request("iframe-key", &tab_id))
        .await?
        .payment_id;
    engine.approve(payment_id, None)?;
    await_state(&engine, payment_id, PaymentState::AwaitingResultReview).await?;

    // The provider received the click — the only proof that a ref-addressed
    // click can reach into the frame at all.
    assert_eq!(
        site.total().await?,
        baseline + 1,
        "exactly one submission reached the provider iframe"
    );

    // US-10: the masked capture existed before the human was asked to judge it.
    assert_eq!(
        discord.review_saw_artifact(),
        vec![true],
        "the result review is only requested once the masked artifact is stored"
    );
    let png = std::fs::read(home.artifacts.path(payment_id, ArtifactKind::Result))?;
    assert!(
        png.starts_with(&[0x89, b'P', b'N', b'G']),
        "the artifact is a PNG"
    );

    engine.report_outcome(payment_id, Outcome::FailedNoCharge)?;

    cleanup(site, &client, &tab_id, &home.db_path, &home.artifacts_dir).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// The progressive-reveal acceptance run (ADR 0010, second amendment; till-gbk)
// ---------------------------------------------------------------------------

/// The broker fills a field that **cannot be addressed at request time**: the
/// provider mounts its `Postcode` input only after the card number is typed, so
/// the recovery pass has to look for it after the declared pass.
///
/// The assertion is behavioural and value-free. The revealed postcode input is
/// `required`, so the browser itself refuses to submit the form while it is
/// empty — and the mock site never reads a form value (`submit_provider`). A
/// `/stats` delta of exactly one therefore proves the recovery fill landed and
/// still produced a single submission.
#[tokio::test]
#[ignore = "needs a live camofox and a browser; run on the test host via script/e2e"]
async fn progressive_reveal_recovery_fill_submits_once() -> TestResult<()> {
    let client = live_client()?;
    let site = MockSite::two_origins(Mode::Success).await?;

    let tab_id = client
        .create_tab(Some(&site.progressive_iframe_url(Mode::Success)))
        .await?;
    // Let the outer page and the cross-origin frame both load.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let home = broker_home("progressive")?;
    let discord = HarnessDiscord::with_artifacts(Arc::clone(&home.artifacts));
    let camofox = Arc::new(CamofoxFillEngine::new(client.clone()).with_settle(settle()));
    let engine = build_engine(
        home.store,
        Arc::clone(&camofox) as Arc<dyn CamofoxPort>,
        Arc::clone(&discord) as Arc<dyn DiscordPort>,
        home.cipher,
        Arc::clone(&home.artifacts),
    );

    // The agent declares card, expiry and security code from its pre-request
    // snapshot, and **no postcode** — it does not exist yet.
    let baseline = site.total().await?;
    let payment_id = engine
        .create_payment(AGENT, iframe_request("progressive-key", &tab_id))
        .await?
        .payment_id;
    engine.approve(payment_id, None)?;
    await_state(&engine, payment_id, PaymentState::AwaitingResultReview).await?;

    assert_eq!(
        site.total().await?,
        baseline + 1,
        "the provider accepted exactly one submission — impossible unless the \
         broker recovered the revealed, required postcode field (ADR 0010)"
    );

    // US-10 still holds for the field the broker discovered for itself: the
    // recovered ref is compounded into the mask pass before the capture.
    assert_eq!(
        discord.review_saw_artifact(),
        vec![true],
        "the result review is only requested once the masked artifact is stored"
    );
    let png = std::fs::read(home.artifacts.path(payment_id, ArtifactKind::Result))?;
    assert!(
        png.starts_with(&[0x89, b'P', b'N', b'G']),
        "the artifact is a PNG"
    );

    engine.report_outcome(payment_id, Outcome::FailedNoCharge)?;

    cleanup(site, &client, &tab_id, &home.db_path, &home.artifacts_dir).await;
    Ok(())
}
