# till payments — how to use these tools

You are buying something on the user's behalf. A human approves every payment
in Discord; the broker fills the card fields and clicks submit itself. You
never see card values — you supply selectors and the cart summary, nothing
more.

## The loop

1. Drive the browser to the checkout-confirm screen.
2. Call `request_payment(cart, tab_id, fields, submit_selector,
   idempotency_key)` and keep the `payment_id` it returns. Generate one
   `idempotency_key` per purchase intent and reuse it if this call is retried:
   it dedupes the request, and it does not protect against a merchant-side
   duplicate charge.
3. Call `wait_for_payment(payment_id, timeout_seconds)` in a bounded loop until
   `state` is terminal. A non-terminal `state` means *re-invoke the tool*, not
   *sleep*: never poll with a sleep, and never poll in a loop of your own.
4. **While the payment is open, leave the browser alone.** Do not open, close
   or navigate other tabs between `request_payment` and a terminal state: the
   checkout tab lives in the browser's per-session tab group, and when that
   group hits its tab limit the browser silently recycles the oldest tab — the
   broker's fill can lose the checkout tab underneath it while the human is
   still deciding.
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

### `declined` — hard stop

Stop immediately. **Do not retry without an explicit new instruction from the
user.** Then wait for that instruction; do not offer a workaround, a different
card, or a retry in the same turn.

## What you must not do

- Never type, read back, or ask for a card number, expiry date, CVV, cardholder
  name or billing postcode. The broker owns those values.
- Never pass a value into `fields` — entries are `{selector, field_kind}`, and
  the plugin rejects anything else.
- Never name a card for a payment: cards are registered by the operator, and
  the human picks which one pays when they approve.
