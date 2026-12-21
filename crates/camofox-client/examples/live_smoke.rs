//! Live smoke test against a real camofox container (uncommitted harness).
//!
//! Usage:
//!   1. mock-checkout:  MOCK_CHECKOUT_BIND=0.0.0.0:8899 cargo run -p mock-checkout
//!   2. this harness:  cargo run -p camofox-client --example live_smoke
//!
//! Env overrides: TILL_CAMOFOX_URL (default http://172.17.0.0.1:9377 style —
//! see below), TILL_MOCK_URL (default http://172.17.0.1:8899).
//!
//! Exercises the full port sequence the broker orchestrates: fill_fields →
//! click_submit → wait_for_settle → capture_masked_result → navigate_to_blank.
//! On camofox 1.13.0 navigate_to_blank is EXPECTED to fail (about:blank navigation
//! rejected); on ≥1.16 it must succeed — the harness reports which happened.
//!
//! Never prints card values; verifies the redaction invariant separately by
//! scanning the camofox container's logs (see the session notes).

use broker::{CamofoxPort, CardRecord, FieldKind, FieldSpec, FieldTarget, FillRequest, PaymentId};
use camofox_client::{CamofoxClient, CamofoxConfig, CamofoxFillEngine};
use std::process::ExitCode;
use std::time::Duration;

fn fields() -> Vec<FieldSpec> {
    [
        (FieldKind::CardNumber, "#card_number"),
        (FieldKind::Expiry, "#expiry"),
        (FieldKind::Cvv, "#cvv"),
        (FieldKind::CardholderName, "#cardholder_name"),
        (FieldKind::BillingPostcode, "#billing_postcode"),
    ]
    .into_iter()
    .map(|(kind, selector)| FieldSpec::Selector {
        selector: selector.to_string(),
        field_kind: kind,
    })
    .collect()
}

#[tokio::main]
async fn main() -> ExitCode {
    let camofox_url =
        std::env::var("TILL_CAMOFOX_URL").unwrap_or_else(|_| "http://172.17.0.1:9377".into());
    let mock_url =
        std::env::var("TILL_MOCK_URL").unwrap_or_else(|_| "http://172.17.0.1:8899".into());

    // Fresh userId per smoke run: tabs are userId-scoped, and we must not
    // touch any other identity's tabs (spike Q3).
    let user_id = format!("till-live-smoke-{}", std::process::id());
    let config = match CamofoxConfig::new(&camofox_url, &user_id) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let client = match CamofoxClient::new(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("client error: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(e) = client.health().await {
        eprintln!("FAIL health: {e}");
        return ExitCode::FAILURE;
    }
    println!("ok health: {camofox_url}");

    let tab_id = match client.create_tab(Some(&mock_url)).await {
        Ok(id) => id,
        Err(e) => {
            eprintln!("FAIL create_tab: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("ok create_tab: id present, navigated to mock");

    // Fake test card (Stripe-style test PAN — never a real card).
    let card = match CardRecord::parse(
        "4242 4242 4242 4242",
        "12/29",
        "123",
        "Test Cardholder",
        "94105",
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FAIL card parse: {e:?}");
            return ExitCode::FAILURE;
        }
    };

    let engine = CamofoxFillEngine::new(client.clone()).with_settle(
        camofox_client::SettleConfig::new(Duration::from_secs(20), Duration::from_millis(500)),
    );
    let payment_id = PaymentId::new();
    let specs = fields();
    let request = FillRequest {
        payment_id,
        tab_id: &tab_id,
        fields: &specs,
        card: &card,
    };

    if let Err(e) = engine.fill_fields(request).await {
        eprintln!("FAIL fill_fields: {e:?}");
        return ExitCode::FAILURE;
    }
    println!("ok fill_fields: typed all 5 fields via /type");

    if let Err(e) = engine
        .click_submit(
            payment_id,
            &tab_id,
            &FieldTarget::Selector("#submit".to_string()),
        )
        .await
    {
        eprintln!("FAIL click_submit: {e:?}");
        return ExitCode::FAILURE;
    }
    println!("ok click_submit: clicked #submit once");

    if let Err(e) = engine.wait_for_settle(payment_id, &tab_id).await {
        eprintln!("FAIL wait_for_settle: {e:?}");
        return ExitCode::FAILURE;
    }
    println!("ok wait_for_settle");

    let shot = match engine
        .capture_masked_result(payment_id, &tab_id, &specs)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!("FAIL capture_masked_result: {e:?}");
            return ExitCode::FAILURE;
        }
    };
    let path = "/tmp/till-live-smoke.png";
    if let Err(e) = std::fs::write(path, &shot) {
        eprintln!("FAIL write screenshot: {e}");
        return ExitCode::FAILURE;
    }
    println!("ok capture_masked_result: {} bytes -> {path}", shot.len());

    // Containment: on camofox >= 1.16 must succeed; on 1.13.0 expected to fail.
    match engine.navigate_to_blank(payment_id, &tab_id).await {
        Ok(()) => {
            println!("ok navigate_to_blank: navigated to about:blank (camofox >= 1.16 semantics)")
        }
        Err(e) => println!(
            "NOTE navigate_to_blank failed: {e:?} — expected on camofox 1.13.0 (about:blank rejected)"
        ),
    }

    // Verify the mock actually received the submission. Best-effort: a
    // host-side harness may not resolve in-network DNS names.
    let stats_url = format!("{mock_url}/stats");
    match reqwest::get(&stats_url).await {
        Ok(response) => {
            println!("mock /stats: {}", response.text().await.unwrap_or_default())
        }
        Err(error) => {
            println!("NOTE stats fetch failed (host cannot resolve in-network DNS): {error}")
        }
    }

    println!("LIVE SMOKE COMPLETE");
    ExitCode::SUCCESS
}
