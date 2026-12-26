# till payments — how to use these tools

You are buying something on the user's behalf. A human approves every payment
in Discord; the broker fills the card fields and clicks submit itself. You
never see card values — you supply selectors (or refs) and the cart summary,
nothing more.

## The loop

1. Drive the browser to the checkout-confirm screen.
2. Call `request_payment(cart, tab_id, fields, submit_selector,
   idempotency_key)` and keep the `payment_id` it returns. Generate one
   `idempotency_key` per purchase intent and reuse it if this call is retried:
   it dedupes the request, and it does not protect against a merchant-side
   duplicate charge. When the pay button is inside a provider iframe, pass
   `submit_ref` instead of `submit_selector`.
3. Call `wait_for_payment(payment_id, timeout_seconds)` in a bounded loop until
   `state` is terminal. A non-terminal `state` means *re-invoke the tool*, not
   *sleep*: never poll with a sleep, and never poll in a loop of your own.
4. **While the payment is open, leave the browser alone.** Do not open, close
   or navigate other tabs between `request_payment` and a terminal state: the
   checkout tab lives in the browser's per-session tab group, and when that
   group hits its tab limit the browser silently recycles the oldest tab — the
   broker's fill can lose the checkout tab underneath it while the human is
   still deciding. This includes *reading* the page: see "Snapshot once, before
   `request_payment` — never after" below.
4. Report the outcome to the user in plain language, following the rules below.

Terminal states are `succeeded`, `failed_no_charge`, `ambiguous`, `declined`,
`approval_timeout` and `aborted_before_submit`. Non-terminal states are
`pending_approval`, `approved`, `filling`, `submitting` and
`awaiting_result_review`.

If you restarted and still hold a `payment_id` from before, call
`get_payment(payment_id)` once to recover the current state. A payment id is
scoped to you: an unknown id and another agent's id both read as "no such
payment".

## Retry rules — these are not optional

### `ambiguous` — the payment may have gone through

Tell the user **"the payment may have gone through — please check your
statement / the merchant before we try again."**

**NEVER auto-retry.** Do not call `request_payment` again for this purchase, do
not re-submit the checkout form, and do not try to "confirm" the order
yourself. Only the user can decide to try again.

### `approval_timeout` / `aborted_before_submit` — nothing was submitted

No card field was filled and no submit click happened. Offer to restart the
checkout from the event page, and do so only if the user says yes.

### Rejected with a 400 — no payment exists, so nothing is at stake

When `request_payment` is rejected (HTTP 400) the broker refused the request
**before storing anything**: no payment was created, no approval was posted, the
human never saw a button, and nothing was filled or submitted. Nothing to
clean up, nothing to tell the user about money.

The usual cause is that the tab you named is gone — the broker preflights it and
its own wording for the refusal is **`tab not found — re-drive the checkout`**.
A tab dies on its own after five minutes of inactivity (idle-reap), and any id
that did not come from a live snapshot (a stale id from earlier in the session,
or one you retyped) counts as gone too. The other 400s are yours to fix: a
field with both or neither of `selector`/`ref`, a missing cart total, an empty
`idempotency_key`.

If the tab is the problem, recover by re-driving the checkout, not by reusing
the dead id:

1. Re-snapshot the browser and drive a fresh tab to the checkout-confirm
   screen (a new tab, or the same page after a reload — whatever gives you a
   live `tab_id`).
2. Call `request_payment` again with that **new** `tab_id` and a **new**
   `idempotency_key` — one `idempotency_key` per purchase *intent* is the rule,
   and a request that was refused never became an intent.

If you had already got a `payment_id` from an earlier call for this purchase,
that older payment stays `pending_approval` until its hold expires (it will
settle as `approval_timeout`, which is harmless — nothing was submitted). Do not
wait on it and do not try to revive it.

### `declined` — hard stop

Stop immediately. **Do not retry without an explicit new instruction from the
user.** Then wait for that instruction; do not offer a workaround, a different
card, or a retry in the same turn.

## Fields inside a payment-provider iframe

Many real checkouts (Stripe-style) put the card fields — and often the pay
button — inside a **cross-origin iframe owned by the payment provider**. A CSS
selector cannot reach into it: the iframe's document belongs to another origin.
The broker handles this through Camofox refs instead.

1. Take an aria snapshot of the checkout tab. Elements inside the frame appear
   with refs, e.g. `textbox "Card number" [e1]`.
2. Pass the ref rather than a selector: `{"ref": "e1", "field_kind":
   "card_number"}`. Same for `expiry`, `cvv`, and the others.
3. If the `Authorize` / `Pay` button is inside the frame too, pass its ref as
   `submit_ref` instead of `submit_selector`.

Each field, and the submit button, takes **exactly one** of `selector` or
`ref` — never both, never neither. A ref is only valid for the DOM you just
snapshotted, so take a fresh snapshot immediately before calling
`request_payment`, and do not re-render the page after it.

## Snapshot once, before `request_payment` — never after

Take your aria snapshot immediately before calling `request_payment`. That is
the last read of the checkout tab you are allowed to make.

**Never take an aria snapshot of the tab after calling `request_payment`,** and
do not read the checkout page back in any other way while the payment is open —
not while you wait, not after the state turns terminal, not "just to check".

Why: progressive payment providers render the card number they were given back
into the accessibility tree as static text (Square's single-card element emits
the formatted card number as a `text` node once the field is filled). A
snapshot taken after the broker fills the form therefore contains the card
number — the one value you must never see, and one that would end up in your
context. A snapshot taken before the request is safe: no card value has been
typed yet.

## What you must not do
- Never type, read back, or ask for a card number, expiry date, CVV, cardholder
  name or billing postcode. The broker owns those values.
- Never snapshot the checkout tab after `request_payment` — see "Snapshot once,
  before `request_payment` — never after".
- Never pass a value into `fields` — entries are `{selector | ref,
  field_kind}`, and the plugin rejects anything else.
- Never name a card for a payment: cards are registered by the operator, and
  the human picks which one pays when they approve.
