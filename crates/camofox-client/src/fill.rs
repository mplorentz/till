//! The supervised fill → submit → settle → mask → capture → contain engine
//! (docs/SPEC.md §7; ADR 0005; ADR 0008).
//!
//! This is the production [`CamofoxPort`]. The *order* of these operations is
//! the broker's business — the engine's state machine drives it — so this type
//! only implements each step, plus the three properties the port promises:
//!
//! 1. **Fill is one supervised pass over `/type`, never `evaluate`.**
//!    [`CamofoxFillEngine::fill_fields`] walks the payment's declared fields
//!    once, in order, and stops at the first failure. It never retries: a
//!    second pass would be a second set of fill operations for one payment
//!    (ADR 0005 Decision 2.1). On camofox ≥ 1.16 each `tab:type` bus event
//!    carries a length, not the text.
//!
//!    The one addition is the **postcode-recovery pass** (ADR 0010, second
//!    amendment): a progressive provider mounts its billing-postcode input only
//!    after the card number is typed, so when the agent declared no postcode
//!    the engine takes its own snapshot afterwards, matches the field by
//!    iframe section + accessible name, and types the vaulted postcode through
//!    the same `/type` primitive. It is best-effort — a miss proceeds to the
//!    submit click — and it never uses `evaluate`.
//! 2. **Capture never precedes masking.** [`CamofoxPort::capture_masked_result`]
//!    is the only method that returns pixels, and it clears the fields first
//!    (US-10, AGENTS.md rule 4).
//! 3. **Containment is `about:blank` via `evaluate`**, because `/navigate`
//!    rejects it (spike finding B).
//!
//! The request-time tab preflight ([`CamofoxPort::tab_exists`], ADR 0012) is
//! one extra digit-free `GET /tabs` on the create path — it is validation, not
//! part of the fill, and it never fills, clicks or captures anything.
//!
//! `/wait` is never used anywhere in this crate (spike finding C).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use broker::{
    BoxFuture, CamofoxPort, CardFields, FieldKind, FieldSpec, FieldTarget, FillRequest, PaymentId,
    PortError,
};
use tokio::time::{Instant, sleep};

use crate::client::{CamofoxClient, CamofoxError};
use crate::{js, snapshot};

/// How long the page gets to settle after the submit click, and how often the
/// probe runs. Bounded on the broker side because camofox's own `/wait` is
/// unusable near a submit button (spike finding C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleConfig {
    /// Total time allowed for the page to look settled.
    pub timeout: Duration,
    /// Gap between probe evaluations.
    pub interval: Duration,
}

impl Default for SettleConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            interval: Duration::from_millis(200),
        }
    }
}

impl SettleConfig {
    /// A configuration with an explicit bound and poll interval.
    #[must_use]
    pub fn new(timeout: Duration, interval: Duration) -> Self {
        Self { timeout, interval }
    }
}

/// How hard the postcode-recovery pass tries before giving up.
///
/// A progressive payment provider mounts its billing-postcode input only once
/// the card number is complete, so the fill engine re-snapshots the tab after
/// the declared pass. The default is the design's "one re-snapshot, short
/// settle retry, then give up": two snapshots half a second apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryConfig {
    /// Total snapshots allowed — the first, plus any re-snapshot.
    pub attempts: u8,
    /// How long to wait before a re-snapshot.
    pub gap: Duration,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            attempts: 2,
            gap: Duration::from_millis(500),
        }
    }
}

impl RecoveryConfig {
    /// A configuration with an explicit attempt count and re-snapshot gap.
    #[must_use]
    pub fn new(attempts: u8, gap: Duration) -> Self {
        Self { attempts, gap }
    }
}

/// The production [`CamofoxPort`]: fills, submits, masks, captures and contains
/// through a [`CamofoxClient`].
#[derive(Debug, Clone)]
pub struct CamofoxFillEngine {
    client: CamofoxClient,
    settle: SettleConfig,
    recovery: RecoveryConfig,
    /// The refs the recovery pass filled, per payment, so the mask pass can
    /// cover fields the broker discovered for itself. `capture_masked_result`
    /// only ever sees the agent's *declared* fields, so without this the
    /// recovered postcode would be on screen in the result screenshot (US-10,
    /// AGENTS.md rule 4). Cleared on capture and on containment.
    recovered: Arc<Mutex<HashMap<PaymentId, Vec<String>>>>,
}

impl CamofoxFillEngine {
    /// Wrap a client with the default settle bound and recovery policy.
    #[must_use]
    pub fn new(client: CamofoxClient) -> Self {
        Self {
            client,
            settle: SettleConfig::default(),
            recovery: RecoveryConfig::default(),
            recovered: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Replace the settle bound (used by the end-to-end harness).
    #[must_use]
    pub fn with_settle(mut self, settle: SettleConfig) -> Self {
        self.settle = settle;
        self
    }

    /// Replace the postcode-recovery policy (used by tests).
    #[must_use]
    pub fn with_recovery(mut self, recovery: RecoveryConfig) -> Self {
        self.recovery = recovery;
        self
    }

    /// The client underneath, for the harness (tab creation, health).
    #[must_use]
    pub fn client(&self) -> &CamofoxClient {
        &self.client
    }
}

/// Map one agent-declared field kind onto the value the vault holds for it.
///
/// The agent only ever names *selectors* and *kinds*; the broker supplies the
/// value (spec §5). Keeping the mapping in one place is what makes "the fill
/// sends exactly the card the human approved" reviewable in five lines.
fn value_for<'a>(kind: FieldKind, card: &'a CardFields<'a>) -> &'a str {
    match kind {
        FieldKind::CardNumber => card.card_number,
        FieldKind::Expiry => card.expiry,
        FieldKind::Cvv => card.cvv,
        FieldKind::CardholderName => card.cardholder_name,
        FieldKind::BillingPostcode => card.billing_postcode,
    }
}

/// Placeholder typed over a ref-addressed field before the result capture.
///
/// `evaluate` only reaches the main frame, so a card field inside a
/// cross-origin provider iframe cannot be cleared the selector way (ADR 0010).
/// `/type` replaces a field's content, so typing this fixed literal over the
/// field masks it in the pixels that leave the broker (US-10, AGENTS.md rule
/// 4). It is a broker-owned constant, not card data, and on camofox ≥ 1.16 the
/// `/type` bus payload is length-only — so the mask is bus-clean too.
pub(crate) const MASK_PLACEHOLDER: &str = "••••••••••••••••";

/// Broker-owned key combination pressed before [`MASK_PLACEHOLDER`] so the
/// keyboard-mode mask replaces the field content instead of appending to it
/// (select-all). A fixed constant, never card data.
pub(crate) const MASK_SELECT_ALL: &str = "ControlOrMeta+a";

/// Selectors of every field that is addressed by one.
///
/// Ref-addressed fields are deliberately excluded: `evaluate` cannot leave the
/// main frame, so they are masked through `/type` instead.
fn selectors(fields: &[FieldSpec]) -> Vec<String> {
    fields
        .iter()
        .filter_map(|field| match field {
            FieldSpec::Selector { selector, .. } => Some(selector.clone()),
            FieldSpec::Ref { .. } => None,
        })
        .collect()
}

/// The refs of every field that is addressed by one (ADR 0010).
fn refs(fields: &[FieldSpec]) -> Vec<String> {
    fields
        .iter()
        .filter_map(|field| match field {
            FieldSpec::Ref { r#ref, .. } => Some(r#ref.clone()),
            FieldSpec::Selector { .. } => None,
        })
        .collect()
}

fn port(error: CamofoxError) -> PortError {
    // Deliberately discards the kind: `PortError` carries no payload at all, so
    // a port failure can never become a log line with page content in it.
    let _ = error;
    PortError
}

impl CamofoxPort for CamofoxFillEngine {
    fn fill_fields<'a>(&'a self, request: FillRequest<'a>) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async move {
            // The human-approved card, borrowed for exactly this pass: nothing
            // is copied, and the caller drops the record on return.
            let card = request.card.fields();

            // One pass, sequential, no retry. A failure aborts the whole fill
            // so the engine can go `aborted_before_submit` rather than submit a
            // half-typed form (engine.rs `FillFailed`).
            for field in request.fields {
                let value = value_for(field.field_kind(), &card);
                // A ref target lives inside a provider iframe, where no
                // main-frame selector reaches (ADR 0010). Same `/type`
                // endpoint, same one-pass rule.
                self.client
                    .type_into(request.tab_id, &field.target(), value)
                    .await
                    .map_err(port)?;
            }

            // Progressive providers (Square's single-card element) mount the
            // billing-postcode input only after a Luhn-valid PAN is typed, so
            // the agent could not address it at request time. When the agent
            // did not declare a postcode, recover it here — the declared pass
            // above is what triggers the provider to mount the field.
            let postcode_declared = request
                .fields
                .iter()
                .any(|field| field.field_kind() == FieldKind::BillingPostcode);
            if !postcode_declared {
                self.recover_postcode(request.payment_id, request.tab_id, card.billing_postcode)
                    .await;
            }
            Ok(())
        })
    }

    fn click_submit<'a>(
        &'a self,
        _payment_id: PaymentId,
        tab_id: &'a str,
        submit: &'a FieldTarget,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async move { self.client.click(tab_id, submit).await.map_err(port) })
    }

    fn wait_for_settle<'a>(
        &'a self,
        _payment_id: PaymentId,
        tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async move {
            let probe = js::settle_probe();
            let deadline = Instant::now() + self.settle.timeout;
            loop {
                // The probe answers a boolean; `true` means "settled". A probe
                // that errors is not fatal on its own — the tab may be
                // mid-navigation — so retry until the bound, then give up.
                let settled = matches!(
                    self.client.evaluate_digit_free(tab_id, &probe).await,
                    Ok(ref value) if value.as_bool() == Some(true)
                );
                if settled {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(port(CamofoxError::SettleTimeout));
                }
                sleep(self.settle.interval).await;
            }
        })
    }

    fn capture_masked_result<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
        fields: &'a [FieldSpec],
    ) -> BoxFuture<'a, Result<Vec<u8>, PortError>> {
        Box::pin(async move {
            // Mask first: the image that leaves the broker must not contain a
            // card value (US-10, AGENTS.md rule 4). The expression carries
            // selectors only, so it is safe to evaluate while the values are
            // still in the DOM (ADR 0005).
            let clear = js::clear_fields(&selectors(fields));
            self.client
                .evaluate_digit_free(tab_id, &clear)
                .await
                .map_err(port)?;

            // Ref-addressed fields are inside a provider iframe that
            // `evaluate` cannot cross, so they are masked with the type
            // primitive instead (ADR 0010). A failure here is tolerated:
            // after a submit the provider has usually replaced its form, which
            // means there is nothing left to mask — the `evaluate` clear above
            // remains mandatory.
            //
            // Keyboard mode (which ref fields now use) APPENDS rather than
            // replaces, and a provider super-input that registered the digits
            // still shows them — so select-all first: the placeholder then
            // replaces the selection instead of extending the digits. Both
            // steps are best-effort for the same reason as before.
            for r#ref in refs(fields) {
                self.mask_ref(tab_id, &r#ref).await;
            }

            // Fields the recovery pass filled are not in `fields` — the agent
            // never declared them — so they are masked from the engine's own
            // record of what it typed (ADR 0010 second amendment).
            for r#ref in self.take_recovered(payment_id) {
                self.mask_ref(tab_id, &r#ref).await;
            }

            self.client.screenshot(tab_id).await.map_err(port)
        })
    }

    fn navigate_to_blank<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async move {
            // A fill that dies after the recovery pass never reaches the
            // capture, so containment is also where its recovered refs are
            // forgotten (the entry would otherwise outlive the payment).
            let _ = self.take_recovered(payment_id);

            // `/navigate` rejects `about:blank` (spike finding B), so
            // the blank-out is the one navigation that goes through `evaluate`.
            self.client
                .evaluate_digit_free(tab_id, &js::navigate_to_blank())
                .await
                .map_err(port)?;
            Ok(())
        })
    }

    fn tab_exists<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<bool, PortError>> {
        Box::pin(async move {
            // `GET /tabs?userId=` is the spike's re-verify primitive (ADR 0012).
            // A listing we cannot read is an `Err` — "could not tell" — never
            // `Ok(false)`: only a listing this client understood may reject a
            // payment, because a camofox blip must not brick creation.
            let tabs = self.client.list_tabs().await.map_err(port)?;
            Ok(tabs.iter().any(|existing| existing == tab_id))
        })
    }
}

impl CamofoxFillEngine {
    /// The postcode-recovery pass (ADR 0010 second amendment).
    ///
    /// *Never fails the fill.* A progressive form is filled by the declared
    /// pass already; the postcode is opportunistic, and the submit click's own
    /// validation is the judge — a match-miss proceeds to the click, exactly as
    /// the design says.
    ///
    /// The snapshot is the only place a11y text enters the broker. It is parsed
    /// and dropped here; only the refs the matcher returns are kept (and only
    /// so the mask pass can cover them).
    async fn recover_postcode(&self, payment_id: PaymentId, tab_id: &str, postcode: &str) {
        for attempt in 0..self.recovery.attempts {
            if attempt > 0 {
                sleep(self.recovery.gap).await;
            }
            // The GET carries a userId and nothing else (digit-free request);
            // its response is the tab's a11y text, which may render card
            // digits — see `CamofoxClient::aria_snapshot`.
            let snapshot = match self.client.aria_snapshot(tab_id).await {
                Ok(snapshot) => snapshot,
                // A tab mid-render can answer badly; try again until the bound.
                Err(_) => continue,
            };
            let refs = snapshot::find_postcode_refs(&snapshot);
            // Drop the a11y text the moment the refs are out of it: the broker
            // never persists or logs it (AGENTS.md rule 1, US-14).
            drop(snapshot);
            if refs.is_empty() {
                continue;
            }

            // Every iframe-scoped match gets the vaulted billing postcode —
            // never a shipping postal (AVS checks the zip against the card, so
            // a substituted shipping zip produces mismatch declines).
            let mut filled = Vec::new();
            for r#ref in refs {
                let target = FieldTarget::Ref(r#ref.clone());
                if self
                    .client
                    .type_into(tab_id, &target, postcode)
                    .await
                    .is_ok()
                {
                    filled.push(r#ref);
                }
                // A failed recovery `/type` is not fatal either: the remaining
                // matches are still attempted and the click decides.
            }
            if !filled.is_empty() {
                self.remember_recovered(payment_id, filled);
            }
            return;
        }
    }

    /// Record the refs the recovery pass filled, so the mask pass can cover
    /// them later in the same payment's lifecycle.
    fn remember_recovered(&self, payment_id: PaymentId, refs: Vec<String>) {
        if let Ok(mut recovered) = self.recovered.lock() {
            recovered.insert(payment_id, refs);
        }
    }

    /// Take (and forget) the recovered refs for one payment.
    fn take_recovered(&self, payment_id: PaymentId) -> Vec<String> {
        self.recovered
            .lock()
            .ok()
            .and_then(|mut recovered| recovered.remove(&payment_id))
            .unwrap_or_default()
    }

    /// Mask one ref-addressed field with the broker's placeholder.
    ///
    /// Keyboard mode appends rather than replaces, so select-all comes first —
    /// otherwise the placeholder would extend the digits instead of replacing
    /// them (ADR 0010 first amendment). Both steps are best-effort: after a
    /// submit the provider has usually replaced its form.
    async fn mask_ref(&self, tab_id: &str, r#ref: &str) {
        let target = FieldTarget::Ref(r#ref.to_string());
        let _ = self.client.press(tab_id, MASK_SELECT_ALL).await;
        let _ = self
            .client
            .type_into(tab_id, &target, MASK_PLACEHOLDER)
            .await;
    }
}
