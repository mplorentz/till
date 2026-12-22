//! Server-rendered HTML for the mock checkout site (spec §9).
//!
//! The form field `id`/`name` values are exactly the spec `field_kinds`
//! (`docs/SPEC.md` §5) so a broker test can drive the same selectors it would
//! use on a real merchant: `card_number`, `expiry`, `cvv`,
//! `cardholder_name`, `billing_postcode`.
//!
//! No page ever renders a submitted value back to the client.

use crate::mode::Mode;

/// The spec `field_kinds`, in spec order (`docs/SPEC.md` §5).
pub const FIELD_KINDS: [&str; 5] = [
    "card_number",
    "expiry",
    "cvv",
    "cardholder_name",
    "billing_postcode",
];

/// The field kinds the provider-page fixture renders (ADR 0010).
///
/// A real provider iframe asks for the three card essentials and nothing else,
/// and three is enough to prove that a ref-addressed fill reaches the frame.
pub const PROVIDER_FIELD_KINDS: [&str; 3] = ["card_number", "expiry", "cvv"];

/// Human-readable label for each field kind.
fn label(field_kind: &str) -> &'static str {
    match field_kind {
        "card_number" => "Card number",
        "expiry" => "Expiry (MM/YY)",
        "cvv" => "Security code",
        "cardholder_name" => "Name on card",
        "billing_postcode" => "Billing postcode",
        _ => "Field",
    }
}

/// Autocomplete hint for each field kind, so a browser (or Camofox) treats
/// the inputs like a real checkout form.
fn autocomplete(field_kind: &str) -> &'static str {
    match field_kind {
        "card_number" => "cc-number",
        "expiry" => "cc-exp",
        "cvv" => "cc-csc",
        "cardholder_name" => "cc-name",
        "billing_postcode" => "postal-code",
        _ => "off",
    }
}

/// The labelled input rows for `field_kinds`.
///
/// Every input carries a `<label for=…>` so its **accessible name** is the
/// human label. That is what the Camofox ref system resolves against
/// (`textbox "Card number" [e1]`), which is how a fill can reach a field
/// inside a cross-origin frame at all (ADR 0010).
fn field_rows(field_kinds: &[&str]) -> String {
    field_kinds
        .iter()
        .map(|field_kind| {
            format!(
                r#"      <p class="field">
        <label for="{id}">{label}</label>
        <input id="{id}" name="{id}" type="text" autocomplete="{autocomplete}" required>
      </p>"#,
                id = field_kind,
                label = label(field_kind),
                autocomplete = autocomplete(field_kind),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The checkout form, as served by `GET /checkout`.
///
/// `action` already carries the mode (and, for `short_hold`, the hold token
/// and TTL) as query parameters, so the form itself submits no hidden state
/// beyond the card fields.
///
/// When `iframe_src` is set the card fields move into a cross-origin payment
/// provider iframe and the main frame keeps no inputs at all — the fixture
/// that mirrors a Stripe-style checkout (ADR 0010).
pub fn checkout_form(
    mode: Mode,
    action: &str,
    hold_notice: Option<&str>,
    iframe_src: Option<&str>,
) -> String {
    let hold = hold_notice
        .map(|notice| format!(r#"    <p id="hold-notice">{notice}</p>"#))
        .unwrap_or_default();

    if let Some(src) = iframe_src {
        return format!(
            r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <title>Mock checkout — {mode}</title>
  </head>
  <body>
    <h1>Mock checkout</h1>
    <p id="mode">Mode: <strong>{mode}</strong></p>
{hold}
    <p id="provider-note">Card details are collected by our payment provider.</p>
    <iframe id="provider-frame" name="provider-frame" title="Payment provider" width="480" height="320" src="{src}"></iframe>
  </body>
</html>
"#
        );
    }

    let fields = field_rows(&FIELD_KINDS);

    format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <title>Mock checkout — {mode}</title>
  </head>
  <body>
    <h1>Mock checkout</h1>
    <p id="mode">Mode: <strong>{mode}</strong></p>
{hold}
    <form id="checkout" method="post" action="{action}">
{fields}
      <p class="submit">
        <button id="submit" type="submit">Pay now</button>
      </p>
    </form>
  </body>
</html>
"#
    )
}

/// The payment-provider page served inside the iframe (ADR 0010).
///
/// This is the cross-origin half of the fixture: its own origin, its own form,
/// its own `Authorize` button. A main-frame CSS selector cannot reach any of
/// it; a Camofox ref can. The action is relative, so it always posts back to
/// the origin that served the frame.
///
/// With `progressive` set it also mounts the progressive-reveal half of the
/// fixture (ADR 0010, second amendment): see [`progressive_fields`].
pub fn provider_form(mode: Mode, action: &str, progressive: bool) -> String {
    let fields = field_rows(&PROVIDER_FIELD_KINDS);
    let reveal = if progressive {
        progressive_fields()
    } else {
        String::new()
    };

    format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <title>Payment provider — {mode}</title>
  </head>
  <body>
    <h1>Payment provider</h1>
    <form id="provider" method="post" action="{action}">
{fields}
      <p class="submit">
        <button id="authorize" type="submit">Authorize</button>
      </p>{reveal}
    </form>
  </body>
</html>
"#
    )
}

/// The progressive-reveal half of the provider fixture (ADR 0010, second
/// amendment).
///
/// Three things a real progressive provider does, and a test needs:
///
/// * the billing-postcode input **does not exist** until the card number is
///   complete — its accessible name is exactly `Postcode`, which is what the
///   broker's recovery pass matches (not `ZIP`, not a placeholder);
/// * the input is `required`, so the browser itself refuses to submit the form
///   while it is empty. That is what makes `/stats` delta of one a proof that
///   the recovery fill landed — without the fixture ever extracting a value
///   (`crates/mock-checkout/src/routes.rs` never reads the body);
/// * the typed card is mirrored into a **static text node**, the way Square's
///   single-card element renders the formatted PAN into the a11y tree. It is
///   the reason the agent is forbidden from snapshotting a payment tab after
///   `request_payment`, and the node the ref-mask pass has to neutralise.
///
/// The postcode input and the mirror come **after** the `Authorize` button in
/// document order: mounting the field mid-tree would renumber the refs the
/// agent captured before the fill (`refs are snapshot-relative`, ADR 0010).
fn progressive_fields() -> String {
    r#"
      <p id="postcode-field" hidden>
        <label for="billing_postcode">Postcode</label>
        <input id="billing_postcode" name="billing_postcode" type="text" autocomplete="postal-code" required>
      </p>
      <p id="card-mirror"></p>
      <script>
        (function () {
          var card = document.getElementById('card_number');
          var field = document.getElementById('postcode-field');
          var mirror = document.getElementById('card-mirror');
          function sync() {
            var digits = card.value.replace(/[^0-9]/g, '');
            mirror.textContent = digits;
            if (digits.length >= 13) { field.hidden = false; }
          }
          card.addEventListener('input', sync);
          sync();
        })();
      </script>"#
    .to_string()
}

/// `success` result: an order reference.
pub fn order_confirmed(reference: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
  <head><meta charset="utf-8"><title>Order confirmed</title></head>
  <body>
    <h1>Order confirmed</h1>
    <p id="order-reference">Order reference: <strong>{reference}</strong></p>
  </body>
</html>
"#
    )
}

/// `declined` result: the card was refused, nothing was charged.
pub fn card_declined() -> String {
    r#"<!doctype html>
<html lang="en">
  <head><meta charset="utf-8"><title>Payment failed</title></head>
  <body>
    <h1>Payment failed</h1>
    <p id="card-declined">Your card was declined. No charge was made.</p>
  </body>
</html>
"#
    .to_string()
}

/// `ambiguous` result: a spinner that never resolves.
pub fn processing() -> String {
    r#"<!doctype html>
<html lang="en">
  <head><meta charset="utf-8"><title>Processing…</title></head>
  <body>
    <h1>Processing…</h1>
    <div id="processing-spinner" role="status">Processing your payment. Do not close this window.</div>
  </body>
</html>
"#
    .to_string()
}

/// `short_hold` result: the checkout session expired before submit.
pub fn checkout_expired(hold_seconds: u64) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
  <head><meta charset="utf-8"><title>Checkout expired</title></head>
  <body>
    <h1>Checkout session expired</h1>
    <p id="checkout-expired">This checkout expired after {hold_seconds} seconds. Nothing was submitted.</p>
  </body>
</html>
"#
    )
}

/// Fallback for a result page that should not happen.
pub fn internal_error(message: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
  <head><meta charset="utf-8"><title>Mock checkout error</title></head>
  <body>
    <h1>Mock checkout error</h1>
    <p id="mock-error">{message}</p>
  </body>
</html>
"#
    )
}
