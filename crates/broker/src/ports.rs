//! The two outside worlds, behind traits (spec §2, §7).
//!
//! The state machine must be testable without Camofox and without Discord, so
//! both live behind a trait object here and the test drivers in `tests/` are
//! the doubles. The production implementations are `crates/camofox-client`
//! (the [`CamofoxPort`]) and `crates/discord-gw` (the [`DiscordPort`]).
//!
//! # Who owns the screenshot (ADR 0008, ADR 0009)
//!
//! The **engine** captures: both screenshots — the approval-time checkout page
//! (US-6) and the masked post-submit page (US-10) — are taken through
//! [`CamofoxPort::capture_masked_result`], the single method that returns
//! pixels, and left in the broker's artifact store keyed by payment id. The
//! **gateway** presents: it reads the file by path and uploads it, so no port
//! type ever carries an image or a `tab_id` ([`ApprovalRequest`] and
//! [`ResultReviewRequest`] are ids, cart and display data only).
//!
//! # Card data boundary (AGENTS.md rules 6–7, ADR 0002/0005/0007)
//!
//! [`FillRequest`] is the single egress of decrypted card values. The engine's
//! fill path resolves the card the human chose at the approval click, decrypts
//! it, builds one `FillRequest`, hands it to the Camofox implementation, and
//! drops the record immediately afterwards (zeroize-on-drop). Two properties
//! fall out of that shape:
//!
//! * No card value exists in the engine outside that one call, in a
//!   `PaymentView`, in an error, or in a log line — [`crate::crypto::CardRecord`]
//!   implements no `Debug`, `Display` or `Serialize`, and `FillRequest`'s own
//!   `Debug` prints a redaction instead of the card.
//! * "Card data reaches Camofox only for an approved payment" is structural:
//!   the only place a `FillRequest` is built is [`crate::engine`]'s fill path,
//!   which runs after `pending_approval → approved` was committed with the
//!   chosen card.
//!
//! [`ApprovalRequest`] carries the card *listing* — pet name and last four
//! only — so the human can pick the card in Discord. That is display data,
//! not a card value (ADR 0007).

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::crypto::CardRecord;
use crate::payment::{CardSummary, Cart, FieldSpec, FieldTarget, PaymentId};

/// A boxed future, so the port traits stay object-safe (`Arc<dyn CamofoxPort>`)
/// without pulling in `async-trait`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A port failed. Carries no payload at all, so a port can never leak card data
/// into a broker log line through an error message (AGENTS.md rule 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("payment port unavailable")]
pub struct PortError;

/// What the broker asks Camofox to type: the selectors, and the values.
///
/// The `card` is the decrypted record for the card the human chose at
/// approval. It lives no longer than this request: the engine drops it as soon
/// as [`CamofoxPort::fill_fields`] returns.
#[derive(Clone, Copy)]
pub struct FillRequest<'a> {
    /// The payment this fill is for (`approved` by construction).
    pub payment_id: PaymentId,
    /// The tab to fill.
    pub tab_id: &'a str,
    /// Where each value goes (parsed: exactly one address per field,
    /// already checked at validation — the port never sees the wire pair).
    pub fields: &'a [FieldSpec],
    /// The values themselves (the chosen card).
    pub card: &'a CardRecord,
}

impl fmt::Debug for FillRequest<'_> {
    /// Prints the selectors and a redaction — never a card value, which is why
    /// this is hand-written rather than derived (AGENTS.md rule 1).
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FillRequest")
            .field("payment_id", &self.payment_id)
            .field("tab_id", &self.tab_id)
            .field("fields", &self.fields)
            .field("card", &"<redacted>")
            .finish()
    }
}

/// The Camofox side: fill, submit, mask, capture and contain one payment
/// (spec §7, ADR 0005, ADR 0008).
///
/// The engine owns the *order* of these calls (it is the state machine); the
/// implementation owns the mechanics. Two properties are enforced by the
/// shape of the trait rather than by review:
///
/// * **Fill uses `/type`, never `evaluate`.** Card digits leave the broker only
///   through [`CamofoxPort::fill_fields`] (ADR 0005 Decision 3). A field
///   addressed by a Camofox ref rides that same `/type` endpoint, so the
///   iframe path (ADR 0010) does not add an egress.
/// * **Pixels only ever leave through masking.** [`CamofoxPort::capture_masked_result`]
///   is the sole method that returns an image, and it must clear the payment
///   fields before capturing (AGENTS.md rule 4, US-10).
pub trait CamofoxPort: Send + Sync + fmt::Debug {
    /// Type every field of the request into `tab_id` — one supervised pass,
    /// never retried (ADR 0005 Decision 2.1).
    fn fill_fields<'a>(&'a self, request: FillRequest<'a>) -> BoxFuture<'a, Result<(), PortError>>;

    /// Click the submit button exactly once (spec §7). The button is one
    /// [`FieldTarget`] — a main-frame selector, or a ref for a button inside
    /// a provider iframe (ADR 0010) — never a both/neither pair.
    fn click_submit<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
        submit: &'a FieldTarget,
    ) -> BoxFuture<'a, Result<(), PortError>>;

    /// Wait for the page to settle after the submit click, with a broker-side
    /// bound. Failures never change the state: the click is already confirmed.
    fn wait_for_settle<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>>;

    /// Clear or mask the payment fields, **then** capture the page, returning
    /// the raw PNG bytes.
    ///
    /// Masking is fused to capture so "masked before every screenshot that
    /// leaves the broker" (US-10) is not a caller obligation. `fields` carries
    /// selectors only — no card value is needed to clear a field.
    fn capture_masked_result<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
        fields: &'a [FieldSpec],
    ) -> BoxFuture<'a, Result<Vec<u8>, PortError>>;

    /// Wipe the payment page off the tab: navigate it to `about:blank`.
    ///
    /// After a payment finishes — or dies partway — the checkout page is
    /// still loaded in the browser and may still be showing the typed card
    /// values. This replaces it with a blank page, so nothing left on the
    /// merchant page (script, DOM, live display) can be read or re-submitted
    /// afterwards. The spec calls this "containment" (§7); mechanically it
    /// is a `location.replace('about:blank')` through the digit-free
    /// `evaluate` path, because `/navigate` refuses `about:blank`.
    fn navigate_to_blank<'a>(
        &'a self,
        payment_id: PaymentId,
        tab_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PortError>>;

    /// Does `tab_id` still exist for this broker's user? — the **request-time
    /// preflight** (ADR 0012).
    ///
    /// Asks camofox for its tab listing (`GET /tabs?userId=`, the spike's
    /// re-verify primitive) and matches `tab_id` against it. The request is
    /// digit-free: it carries a `userId` and nothing else.
    ///
    /// The three answers are distinct on purpose, and the distinction is the
    /// design rather than an implementation detail:
    ///
    /// * `Ok(true)` — the tab is there; creation proceeds.
    /// * `Ok(false)` — **positively** not found (a well-formed listing without
    ///   the id). This is the *only* answer that may reject a request, and it
    ///   is a real rejection: the tab is gone (idle-reaped, or the agent
    ///   sent the wrong id), so no payment for it can ever be filled.
    /// * `Err(PortError)` — we could not tell: transport failure, a non-2xx, or
    ///   an unreadable body. This **must not** reject anything; the caller
    ///   proceeds and the fill-time failure semantics stand as before. A
    ///   camofox blip must never brick payment creation.
    ///
    /// [`PortError`] carries no payload, so "could not tell" cannot ride the
    /// error type — it rides this `bool`, which is why `Ok(false)` may only be
    /// returned for a listing this port actually understood.
    fn tab_exists<'a>(&'a self, tab_id: &'a str) -> BoxFuture<'a, Result<bool, PortError>>;
}

/// The approval message the gateway must post (spec §6, US-6, ADR 0007). Cart,
/// deadline and the card listing. The screenshot is not carried here: the
/// engine captured it at request time and left it in the artifact store under
/// [`crate::artifacts::ArtifactKind::Approval`], which the gateway reads by
/// payment id (ADR 0009).
#[derive(Debug, Clone, Copy)]
pub struct ApprovalRequest<'a> {
    /// Which payment the buttons belong to.
    pub payment_id: PaymentId,
    /// The structured cart summary the human checks against the screenshot.
    pub cart: &'a Cart,
    /// When the hold expires, for the "TTL display" line (ADR 0004).
    pub approval_deadline: i64,
    /// The cards the human may pay with: pet name and last four only.
    pub cards: &'a [CardSummary],
}

/// The result-review message the gateway must post after submit (spec §6,
/// US-10). Payment id + cart only: the engine masks and captures the
/// screenshot itself ([`CamofoxPort::capture_masked_result`]) and leaves it in
/// the broker's artifact store, keyed by payment id — the gateway reads it
/// from there (ADR 0008). The same division covers the approval screenshot
/// (ADR 0009), so neither request type needs a `tab_id`.
#[derive(Debug, Clone, Copy)]
pub struct ResultReviewRequest<'a> {
    /// Which payment the outcome buttons belong to.
    pub payment_id: PaymentId,
    /// The cart, repeated so the human knows what was bought.
    pub cart: &'a Cart,
}

/// The Discord side: post an approval request, then a result-review request.
pub trait DiscordPort: Send + Sync + fmt::Debug {
    /// Post the approval message with Approve/Decline buttons (US-6).
    fn request_approval(
        &self,
        request: ApprovalRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>>;

    /// Post the result-review message with the three outcome buttons (US-10).
    fn request_result_review(
        &self,
        request: ResultReviewRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>>;
}
