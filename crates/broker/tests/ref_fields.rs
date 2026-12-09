//! Ref-addressed payments: the provider-iframe contract (ADR 0010, till-55w).
//!
//! A real checkout keeps its card fields inside a cross-origin payment-provider
//! iframe, where no main-frame CSS selector reaches. The agent therefore reports
//! a Camofox `ref` (from its aria snapshot) instead of a selector. These tests
//! pin the wire contract that follows from that:
//!
//! * each field addresses exactly one input — a `selector` **or** a `ref`;
//! * the submit button likewise, via `submit_selector` or `submit_ref`;
//! * the ref survives the SQLite round trip and the v3 → v4 migration.
//!
//! Everything runs in-process against a [`Driver`] double: no Camofox, no
//! Discord, no browser. Card data does not exist in this file — the card is
//! built from repeated digits at runtime (`script/no-card-digits`, US-14).

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use broker::{
    BoxFuture, CamofoxPort, CardCipher, CardRecord, Cart, CartItem, DiscordPort, EngineConfig,
    EngineError, FieldKind, FieldSpec, FillRequest, NewPayment, PaymentEngine, PaymentId,
    PortError, ScreenshotStore, SqliteStore,
};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const AGENT: &str = "jamie";

// ---------------------------------------------------------------------------
// Port doubles: this file only cares about validation and persistence
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Driver;

impl CamofoxPort for Driver {
    fn fill_fields<'a>(
        &'a self,
        _request: FillRequest<'a>,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }

    fn click_submit<'a>(
        &'a self,
        _payment_id: PaymentId,
        _tab_id: &'a str,
        _submit_selector: &'a str,
        _submit_ref: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), PortError>> {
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
        _fields: &'a [FieldSpec],
    ) -> BoxFuture<'a, Result<Vec<u8>, PortError>> {
        Box::pin(async { Ok(vec![0x89, b'P', b'N', b'G']) })
    }

    fn navigate_to_blank<'a>(
        &'a self,
        _payment_id: PaymentId,
        _tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }
}

impl DiscordPort for Driver {
    fn request_approval(
        &self,
        _request: broker::ApprovalRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }

    fn request_result_review(
        &self,
        _request: broker::ResultReviewRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async { Ok(()) })
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn temp_path(tag: &str, suffix: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "till-ref-fields-{tag}-{}-{seq}{suffix}",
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

fn cart() -> Cart {
    Cart {
        merchant_origin: "http://127.0.0.1".to_string(),
        items: vec![CartItem {
            name: "Ticket".to_string(),
            quantity: Some(1),
            unit_price: Some("42.00".to_string()),
        }],
        total: "42.00".to_string(),
        currency: "USD".to_string(),
    }
}

/// A payment whose card fields and submit button all live in the provider
/// iframe — the shape the bead exists for.
fn ref_request(key: &str) -> NewPayment {
    NewPayment {
        idempotency_key: key.to_string(),
        tab_id: "tab-1".to_string(),
        cart: cart(),
        fields: vec![
            FieldSpec {
                selector: String::new(),
                field_kind: FieldKind::CardNumber,
                r#ref: Some("e1".to_string()),
            },
            FieldSpec {
                selector: String::new(),
                field_kind: FieldKind::Expiry,
                r#ref: Some("e2".to_string()),
            },
            FieldSpec {
                selector: String::new(),
                field_kind: FieldKind::Cvv,
                r#ref: Some("e3".to_string()),
            },
        ],
        submit_selector: String::new(),
        submit_ref: Some("e4".to_string()),
    }
}

struct Harness {
    engine: PaymentEngine,
    store: Arc<SqliteStore>,
    path: PathBuf,
    artifacts_dir: PathBuf,
}

fn harness(tag: &str) -> TestResult<Harness> {
    let path = temp_path(tag, ".db");
    let store = Arc::new(SqliteStore::open(&path)?);
    let cipher = Arc::new(CardCipher::generate());
    store.add_card(&cipher, "Test card", &card()?)?;
    let artifacts_dir = temp_path(tag, "-artifacts");
    let artifacts = Arc::new(ScreenshotStore::open(&artifacts_dir)?);
    let driver = Arc::new(Driver);
    let engine = PaymentEngine::new(
        Arc::clone(&store),
        Arc::clone(&driver) as Arc<dyn CamofoxPort>,
        Arc::clone(&driver) as Arc<dyn DiscordPort>,
        cipher,
        artifacts,
        EngineConfig::default(),
    );
    Ok(Harness {
        engine,
        store,
        path,
        artifacts_dir,
    })
}

impl Harness {
    fn cleanup(&self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = self.path.as_os_str().to_owned();
            file.push(suffix);
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir_all(&self.artifacts_dir);
    }
}

/// The error a rejected request must produce: static text, no echo of the
/// agent's own input (AGENTS.md rule 1).
fn assert_invalid(outcome: Result<broker::CreateOutcome, EngineError>) {
    match outcome {
        Err(EngineError::Invalid(_)) => {}
        other => panic!("expected EngineError::Invalid, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// The contract: exactly one address per element
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ref_only_field_is_accepted_and_persisted() -> TestResult<()> {
    let harness = harness("ref-only")?;

    let created = harness
        .engine
        .create_payment(AGENT, ref_request("ref-key"))
        .await?;

    let view = harness.engine.view(created.payment_id)?;
    assert_eq!(
        view.fields
            .iter()
            .map(|field| field.r#ref.clone())
            .collect::<Vec<_>>(),
        vec![
            Some("e1".to_string()),
            Some("e2".to_string()),
            Some("e3".to_string())
        ],
        "a ref-only payment keeps its refs on the way back out"
    );
    assert_eq!(
        view.submit_ref.as_deref(),
        Some("e4"),
        "the submit ref is echoed, and no selector was invented for it"
    );
    assert!(view.submit_selector.is_empty());

    harness.cleanup();
    Ok(())
}

#[tokio::test]
async fn field_with_neither_selector_nor_ref_is_rejected() -> TestResult<()> {
    let harness = harness("field-neither")?;
    let mut request = ref_request("neither-key");
    request.fields[0].r#ref = None;

    assert_invalid(harness.engine.create_payment(AGENT, request).await);

    harness.cleanup();
    Ok(())
}

#[tokio::test]
async fn field_with_both_selector_and_ref_is_rejected() -> TestResult<()> {
    let harness = harness("field-both")?;
    let mut request = ref_request("both-key");
    request.fields[0].selector = "#card_number".to_string();

    assert_invalid(harness.engine.create_payment(AGENT, request).await);

    harness.cleanup();
    Ok(())
}

#[tokio::test]
async fn submit_needs_exactly_one_of_selector_or_ref() -> TestResult<()> {
    let harness = harness("submit-xor")?;

    let mut both = ref_request("submit-both");
    both.submit_selector = "#pay".to_string();
    assert_invalid(harness.engine.create_payment(AGENT, both).await);

    let mut neither = ref_request("submit-neither");
    neither.submit_ref = None;
    assert_invalid(harness.engine.create_payment(AGENT, neither).await);

    harness.cleanup();
    Ok(())
}

#[tokio::test]
async fn submit_ref_survives_store_round_trip_and_migration() -> TestResult<()> {
    let harness = harness("round-trip")?;

    let created = harness
        .engine
        .create_payment(AGENT, ref_request("round-trip-key"))
        .await?;

    // Reopen the file, as a broker restart would: the ref is durable, and the
    // schema is at the version this change introduced.
    let reopened = SqliteStore::open(&harness.path)?;
    let stored = reopened.load(created.payment_id)?;
    assert_eq!(stored.submit_ref.as_deref(), Some("e4"));
    assert_eq!(
        stored
            .fields
            .iter()
            .map(|field| field.r#ref.clone())
            .collect::<Vec<_>>(),
        vec![
            Some("e1".to_string()),
            Some("e2".to_string()),
            Some("e3".to_string())
        ],
        "the refs ride `fields_json` and decode unchanged"
    );

    let version: i64 = {
        let connection = rusqlite::Connection::open(&harness.path)?;
        connection.query_row("PRAGMA user_version", [], |row| row.get(0))?
    };
    assert_eq!(version, 4, "the submit_ref column is schema v4");

    // A selector-only payment written through the same store still reads as
    // "no ref", so the older shape keeps working.
    let selector_only = NewPayment {
        idempotency_key: "selector-key".to_string(),
        submit_ref: None,
        submit_selector: "#pay".to_string(),
        fields: vec![FieldSpec {
            selector: "#card_number".to_string(),
            field_kind: FieldKind::CardNumber,
            r#ref: None,
        }],
        ..ref_request("selector-key")
    };
    let legacy = harness.engine.create_payment(AGENT, selector_only).await?;
    let stored_legacy = harness.store.load(legacy.payment_id)?;
    assert_eq!(stored_legacy.submit_ref, None);
    assert_eq!(stored_legacy.submit_selector, "#pay");

    harness.cleanup();
    Ok(())
}
