# ADR 0010 — Addressing provider-iframe fields by Camofox ref

- **Status:** Accepted
- **Date:** 2026-11-29
- **Bead:** till-55w (fill payment-provider iframe fields via camofox refs)
- **Spec:** §5 (`request_payment` field spec), §7 (Camofox interaction rules),
  §9 (mock checkout); AGENTS.md rules 1, 2, 4, 6, 7; US-10, US-14
- **Amends:** ADR 0005 (fill-channel security boundary — the masking path now
  also emits `/type`; the egress and bus properties are unchanged)
- **Related:** ADR 0008 (Camofox port extension), ADR 0009 (engine-owned
  captures)

## Context

Real checkouts (Moshtix, Ticketek, Eventfinda) do not host their card fields on
the merchant page. They host them in a **cross-origin payment-provider iframe**
— Stripe Elements and its peers — and the same is true of the pay button on
many of them.

That broke the design's addressing assumption. `request_payment` names each
field with a CSS selector, and `/type` in selector mode resolves that selector
with `page.locator` on the **main frame**. A selector cannot reach across an
origin boundary at all: the iframe's DOM is not the merchant document. The
control run in the bead's live fixture confirmed the failure — a selector fill
could not touch the iframe field — while camofox's ref system could.

Camofox's `buildRefs` descends into child frames and assigns refs by role and
accessible name, so an agent that has taken an aria snapshot sees
`textbox "Card number" [e1]` and can address that input as `e1`. Verified live
against a cross-origin fixture (two sibling containers on `camofox_default`,
different origins): `/type` with `ref=e1` filled the iframe textbox, `/click`
with `ref=e2` hit the iframe's `Authorize` button, and the provider received
exactly the typed value.

Two questions followed, and both are decisions rather than mechanics:

1. **What is the wire contract?** A field must not be addressable two ways at
   once, or the broker has to guess which the agent meant.
2. **How is an iframe field masked before the result screenshot?** US-10 and
   AGENTS.md rule 4 require masking before any image leaves the broker, and the
   existing mask is an `evaluate` expression that runs in the main frame. It
   cannot cross the same origin boundary that the fill could not cross.

## Considered options

**Addressing**

- *(a) Keep selectors only and refuse iframe checkouts.* Rejected: it makes the
  mock shop the only thing till can ever buy, which is the bead's whole
  motivation.
- *(b) Let the agent send either a selector or a ref, with exactly one required
  per element.* Chosen. It keeps the existing merchant-page contract intact
  (selector-only payments are byte-identical on the wire), and the XOR rule
  makes "which one did you mean" a validation error rather than a silent
  preference.
- *(c) A tagged union (`{"kind": "ref", "value": "e1"}`).* Rejected for now: a
  larger wire change for no additional safety, and it would have to be mirrored
  in the Python plugin's hand-written JSON schema for no benefit.

**Masking**

- *(a) Do nothing and rely on the provider replacing its form after submit.*
  Rejected: true of most providers, but it is an assumption about a third
  party, and US-10 is a broker obligation.
- *(b) Refuse to capture a result screenshot for ref-only payments.* Rejected:
  it would make every real iframe checkout unreviewable, i.e. unusable.
- *(c) Re-use the fill primitive: `/type` the ref with a fixed, broker-owned
  placeholder before the capture.* Chosen. `/type` **replaces** a field's
  content (operator-verified at the plan gate, 2026-11-29), so the pixels show
  the placeholder; the placeholder is a literal in broker code, not card data;
  and on camofox ≥ 1.16 the `/type` bus payload is length-only, so the mask is
  bus-clean for the same reason the fill is.
- *(d) Extend `evaluate` to reach child frames.* Not available: cross-origin
  frame access is forbidden by the browser, not by camofox.

## Decision

**1. `FieldSpec` and the submit button carry an optional `ref`, exclusive with
the selector.**

- `FieldSpec { selector: String, field_kind, ref: Option<String> }` — `selector`
  defaults to `""` so a ref-only entry decodes, and `ref` is
  `skip_serializing_if = "Option::is_none"` so selector-only payments keep their
  existing wire shape.
- `NewPayment` carries one `submit: FieldTarget` (either `{"selector": …}` or
  `{"ref": …}` on the wire — a sum type, not a both/neither pair; PR #11
  review). `PaymentView` keeps the flat `submit_selector`/`submit_ref` echo
  for the agent's convenience.
- The engine enforces **exactly one** of the pair, per field and for the submit
  button (`engine::exactly_one_target`). Blank counts as absent, so
  `{"selector": "", "ref": "e1"}` is a ref field and
  `{"selector": "#cvv", "ref": "e1"}` is rejected rather than silently
  preferring one. The error text is static (AGENTS.md rule 1).
- The ref rides the **existing** endpoints: `/type` takes `{ref, text}` or
  `{selector, text}`, `/click` likewise. No new route, no new egress, and the
  one-pass/no-retry rule (ADR 0005 Decision 2.1) is untouched.
- `CamofoxClient::type_into_ref` is `pub(crate)`, exactly like `type_into`: the
  fill engine remains the only code that can reach `/type`, so "card digits
  leave through one method" stays structural. `click_ref` is public because
  `/click` carries no card data.
- Persistence: `payments.submit_ref TEXT` (schema v4, additive `ALTER TABLE`,
  same shape as v2's `chosen_card`). Existing rows read as "no ref".

**2. Ref-addressed fields are masked through `/type` before the capture.**

`capture_masked_result` still performs the mandatory `evaluate` clear for every
**selector** field (unchanged, main frame), then issues one `/type` per **ref**
field carrying `MASK_PLACEHOLDER` — a fixed `"•"`-run constant owned by the fill
engine — and only then captures.

- A failing ref mask is **tolerated**: after a submit the provider has usually
  replaced its form, so there is nothing left to mask. Failing the capture
  instead would break every real Stripe-style checkout.
- A failing `evaluate` clear is still fatal, as before.
- `selectors()` returns only selector-bearing fields, so the mask expression
  never names a ref it cannot reach; refs never enter a `DigitFreeExpression`,
  so the hostile-selector argument in `js.rs` is unaffected.

**3. The mock checkout gains a provider-iframe fixture, not a fifth mode.**

`GET /checkout?mode=<mode>&layout=iframe&provider=<origin>` renders the shop
page with a cross-origin iframe and no main-frame inputs;
`GET /provider` is the provider page (labelled fields → accessible names → refs,
plus its own `Authorize` button) and `POST /provider/submit` counts into the
**same** `/stats` counter. Keeping this orthogonal to the four spec §9 modes
preserves the mode taxonomy and the `by_mode` statistics; an iframe checkout can
still succeed, decline, hang or expire.

The end-to-end test serves this router on two origins over one shared
`AppState` and drives the payment with hardcoded refs `e1`…`e4`, matching the
`buildRefs` ordering verified in the fixture. A drift in that ordering breaks
the test, not the product.

## Consequences

- **Real checkouts become reachable.** The fill and the submit can address an
  input inside a cross-origin provider frame, which is where every real card
  form lives. Without this, the mock shop is the only thing till can buy.
- **The security boundary is unchanged in kind.** One egress (`/type`), one
  capture method, no card data in `evaluate`, no card data in the ref (a ref is
  a snapshot label like `e1`, not a value), and the mask placeholder is a broker
  constant. The residual ADR 0005 exposure — the agent's `userId` can read the
  payment tab during the fill→submit window — is neither widened nor narrowed.
- **The mask of an iframe field is best-effort by construction.** If a provider
  keeps its form on screen after submit *and* the ref mask fails, the result
  screenshot could still show typed digits. That combination is not reachable
  with the fixture, and closing it properly needs ref-based clearing upstream;
  it is recorded here rather than hidden behind a silent assumption.
- **Refs are snapshot-relative.** They are only valid for the DOM the agent
  snapshotted; a page that re-renders between the snapshot and the fill can
  invalidate them. The fill then fails as any failed `/type` does — pre-submit,
  `aborted_before_submit`, never a partial submit.
- **Schema v4 is additive.** No backfill, no rewrite of `fields_json`; old
  payments and old agents keep working, and a selector-only payment is
  wire-identical to before.

## Amendment (2026-12-21): ref fields ride `/type` in keyboard mode

Production incident: two `failed_no_charge` attempts against a live Square
store — camofox reported every `/type` and the submit click as successful,
the human (over VNC and in the result screenshot) saw the card field empty
with "please enter a card number". The broker had stored and resolved the
agent's refs exactly; the failure was one layer down.

Payment-provider super-inputs (Square's single-card element, Stripe Elements —
precisely the inputs refs exist to reach) maintain their internal state from
**real key events** and ignore programmatic value writes: Playwright's
`fill()` sets the DOM value and reports success while the provider's state
machine registers nothing. Verified on a keyboard-only fixture against the
live 1.19 container both ways: `mode=fill` → provider state empty;
`mode=keyboard` (focus + `page.keyboard.type`, char-by-char) → provider state
carries the digits.

**Decision:** ref-addressed fields always use `/type` `mode=keyboard`
(selector-addressed main-frame fields keep `fill` — faster, and ordinary
inputs have no key-event state machine). Consequence for the mask: keyboard
mode appends rather than replaces, so the ref-field mask presses a
broker-owned select-all (`ControlOrMeta+a` via `/tabs/:id/press`, digit-free
constant) before typing the placeholder, keeping "masked before every
screenshot that leaves the broker" true even when the digits registered.

## Second amendment (2026-12-21): progressive-reveal recovery fill, and the PAN in the a11y tree

Two findings from the live Square build, one decision and one constraint.

### Finding 1 — the postcode field does not exist at request time

Square's single-card element mounts its billing-postcode input only after a
Luhn-valid PAN is complete. The live snapshot before the fill has
`textbox "Card number" [e28]`, `textbox "MM/YY" [e29]`, `textbox "CVV" [e30]`
— and no postcode; the postcode (`textbox "Postcode" [e31]`) appears only
after the card number is typed. Probed and confirmed: not on focus, not after
an invalid submit.

An agent's snapshot refs exist only for what exists, so the agent **cannot**
address that field at request time. The broker has to fill it later, itself.

### Decision — a recovery pass inside the fill engine

`CamofoxFillEngine::fill_fields` runs an extra pass after the declared-field
pass (which is what triggers the provider to mount the field):

- **Scope guard.** The pass runs only when *no* declared field is
  `billing_postcode`. A declared postcode is untouched by it, and a declared
  field's failure keeps the existing abort semantics — a half-typed form never
  submits.
- **Matching is iframe-scoped, by section membership only.** The engine takes
  its own snapshot and looks for a `textbox` node **nested inside an `iframe`
  section** whose accessible name is exactly `Postcode`
  (case-insensitive, trimmed) — Square's verbatim name, not `ZIP`, not
  `Billing ZIP code`, not a placeholder. A main-frame "enter your ZIP" promo
  field can never match. The frame's own aria name (`single-card-<hex>`)
  regenerates on every load and is never consulted.
- **Every match is filled** (operator decision at the plan gate, 2026-12-21;
  first-match-only was the pre-gate draft). A progressive provider may mount
  more than one postcode-named input across frames, the match is
  iframe-scoped, the value is the card's billing postcode — the AVS-correct
  zip for that card — and every filled ref is masked before any screenshot
  leaves the broker. The reverse substitution stays banned: the **vaulted
  billing** postcode is used, never a shipping postal, because AVS checks the
  zip against the card's billing address and a substituted shipping zip
  produces mismatch declines.
- **Timing is bounded.** One snapshot, a short settle, one re-snapshot, then
  give up (`RecoveryConfig`, default 2 attempts, 500 ms apart). The submit
  button's `disabled` state is a **weak gate** — it clears as soon as the PAN
  is plausible — so nothing waits on it.
- **Failure is never fatal.** A match-miss, a snapshot that cannot be taken, or
  a `/type` that fails on one match: the pass logs nothing and proceeds to the
  submit click. Square's click-time validation is the judge, and its in-frame
  alert lines ("Enter a valid card number.") surface to the human in the
  result-review screenshot — click-then-read-alerts is the failure taxonomy.
  Aborting a fully typed form over a best-effort postcode would trade a
  recoverable decline for a dead fill. (There is no logging framework in this
  workspace — no crate depends on `tracing` or `log`, and `CamofoxError` is
  payload-free by design — so "log the outcome" is satisfied by the wire
  transcript itself plus the tests that lock it; adding a dependency for one
  static line is not warranted under AGENTS.md rule 5.)
- **Same egress.** The recovered value rides the existing `/type`
  `mode=keyboard` primitive for a ref target, so a postcode leaves the broker
  through exactly the method card digits do, with the same length-only bus
  payload on camofox ≥ 1.16. `evaluate` stays digit-free-only and is not used
  by the pass at all.

### Finding 2 — Square renders the formatted PAN into the a11y tree

After the fill, the live snapshot carries the real card number as **static
text**: `- text: <the formatted PAN>`, alongside the input's own value. That is
the privacy finding this amendment records.

**Constraints that follow (all implemented):**

- **The broker never persists a11y text.** The only snapshot call in the
  broker is `CamofoxClient::aria_snapshot`, which is `pub(crate)` — the fill
  engine's recovery pass is its only caller. The text is parsed for refs and
dropped in the same function; the matcher returns **refs only**, never a name,
  a value or a slice of the text, and nothing stores, logs or returns it
  (AGENTS.md rule 1, US-14). The `/snapshot` request itself is digit-free: the
  only data it carries is a `userId`.
- **Masking neutralises the a11y text node by construction.** The ref-mask pass
  is select-all + the broker's placeholder over the card input; the static
  `text` node a provider derives from that input follows the input's content,
  so the a11y text no longer shows digits after the mask. Independently, the
  result screenshot captures **styled pixels**, which show the placeholder, so
  the review image was never a leak either way. The wire-level tests assert the
  select-all + placeholder pair lands before the screenshot for every masked
  ref, including the ones the recovery pass filled.
- **Fields the broker filled itself are masked too.** `capture_masked_result`
  only receives the agent's *declared* fields, so the engine keeps a
  per-payment record of the refs the recovery pass filled and compounds them
  into the mask before the capture; the record is consumed there and on
  containment, so an aborted fill cannot leave a stale entry behind.
- **The agent must never snapshot after `request_payment`.** Pre-request
  snapshots are safe (no card value has been typed); a post-fill one would put
  the card number straight into the agent's context. `plugin/skill.md` now says
  so as a hard rule — the existing pause-tab-churn rule bans tab churn, not
  reads — and `plugin/tests/test_skill.py` locks the wording.

**Residual exposure (recorded, not hidden):** camofox also emits
`tab:snapshot` on the plugin event bus with the full snapshot text
(`server.js:3237` on 1.13.0; spike Q3). Post-fill that event can therefore
carry the formatted PAN on the bus even though `/type` is length-only on
camofox ≥ 1.16. This is a property of upstream snapshot emission, not of this
broker — the recovery pass neither subscribes to the bus nor can suppress the
event, and it exists in the same tier as the accepted ADR 0005 residual (an
agent sharing the `userId` can already read the payment tab during the
fill→submit window). Closing it needs upstream redaction of `tab:snapshot`;
until then the snapshot count per payment is bounded (one, plus at most one
retry) and the exposure window is exactly the fill it is part of.

**Refs are snapshot-relative, which a reveal exploits.** Mounting a field
mid-tree can renumber refs captured before the fill, so the recovery pass
always re-snapshots and uses the **fresh** ref, never the agent's numbering.
For a progressive checkout, address the submit button by selector where the
page allows it, or by a ref the reveal cannot shift.

### Consequences

- A progressive Square-style checkout is now fillable end to end with no port,
  wire, schema or tool-contract change: the same `POST /payments` shape, the
  same two egresses (`/type`, and the screenshot behind the mask).
- One extra `GET /tabs/:id/snapshot` (two on a miss) per payment that declares
  no postcode. Against camofox's 20 req/min per-user budget that is well inside
  a fill burst (about a dozen calls, spike Q5).
- The fixture (`mock-checkout`) gained a progressive provider layout: a
  `Postcode`-named input that appears only once the card number is complete,
  `required` so the browser itself refuses to submit it empty, plus a static
  text node mirroring the typed card. Placed after the `Authorize` button so
  mounting it cannot renumber the refs the agent resolved pre-fill.

## References

- Bead till-55w; live cross-origin fixture verification, 2026-11-29.
- Bead till-gbk; live Square single-card verification, 2026-12-21 (second
  amendment: the progressive postcode reveal and the PAN in the a11y tree).
- `docs/findings/camofox-spike.md` — `/type` and `/click` shapes, spike Q2/Q5;
  Q3 for snapshot values-verbatim and the `tab:snapshot` bus emission.
- ADR 0005 — fill-channel boundary, Decision 2.1 (one pass), Decision 3
  (`/type`, never `evaluate`).
- `crates/camofox-client/src/fill.rs` (`MASK_PLACEHOLDER`, `selectors`, `refs`,
  `RecoveryConfig`, `recover_postcode`),
  `crates/camofox-client/src/snapshot.rs` (`find_postcode_refs`),
  `crates/camofox-client/src/client.rs` (`type_into_ref`, `click_ref`,
  `aria_snapshot`),
  `crates/broker/src/engine.rs` (`exactly_one_target`),
  `crates/broker/src/store.rs` (schema v4),
  `crates/mock-checkout/src/pages.rs` (`provider_form`, `progressive_fields`).
