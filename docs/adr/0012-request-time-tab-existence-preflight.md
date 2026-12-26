# ADR 0012 — Request-time tab-existence preflight

- **Status:** Accepted
- **Date:** 2026-12-21
- **Bead:** till-2ly (request-time tab-existence preflight)
- **Spec:** §5 (`POST /payments` contract), §7 (Camofox interaction rules);
  AGENTS.md rules 1, 2, 7; US-1, US-6, US-13
- **Related:** ADR 0004 (approval TTL clamped to the tab-inactivity window),
  ADR 0005 (fill-channel boundary), ADR 0010 (Camofox refs), ADR 0008/0009
  (port extension, engine-owned captures)

## Context

A client-agent run on 2026-12-21 (`POST /payments`, Test #1 with a sentinel
`tab_id`) surfaced an ordering defect that no security rule caught, because
nothing leaked: the broker accepted a payment for a tab that **did not exist**,
captured and posted the approval to the human, and only failed at Approve time
— `aborted_before_submit` / `pre_submit_error`, after a fill that could never
have worked.

Containment held throughout: no card value left the broker and no click was
issued. What was spent was the one thing the flow cannot refund — the human's
single Approve click, on a payment that was never fillable.

Two facts make this reachable in normal operation, not just with a bogus id:

- Camofox reaps an idle tab after five minutes (`TAB_INACTIVITY_SECONDS`,
  `engine.rs`), and the approval TTL is clamped to the same window (ADR 0004).
  A payment created near the end of a tab's life has an approval window that
  outlives its tab.
- An agent that drove the checkout minutes ago, or that reused an id, has no
  way to learn the tab is gone: nothing in the create response depends on the
  tab existing.

The deferred question — "re-verify the tab immediately before the fill" — is a
different problem (the approval-window race, still deferred). This ADR is about
**request-time validation**: the tab is known dead *when the request arrives*.

## Considered options

- *(a) Leave it: the fill fails and the payment closes `aborted_before_submit`.*
  Rejected. It is safe but wasteful in exactly the resource that is scarce: the
  human's attention and their one Approve click. It also teaches the agent
  nothing at the moment it could still fix the problem.
- *(b) Reject whenever the preflight does not prove existence.* Rejected, and
  it is the dangerous one: a camofox restart, a timeout, or an upstream shape
  change would then make **every** payment fail to be created. A payment broker
  that stops accepting payments because the browser hiccuped is a worse defect
  than the one being fixed.
- *(c) Preflight on request, reject only on a **positive** not-found, and treat
  "could not tell" as proceed.* Chosen.
- *(d) Make the agent poll camofox itself.* Rejected: the agent already can, but
  the broker owns the `userId` binding and the tab group (spike Q3, ADR 0010),
  so the check belongs on the side that knows which tabs are its own.

## Decision

**1. `POST /payments` preflights the tab, after static validation and before
persistence.**

`PaymentEngine::create_payment` asks `CamofoxPort::tab_exists(tab_id)` and
rejects with `EngineError::Invalid(TAB_NOT_FOUND)` — HTTP 400, the static
message `tab not found — re-drive the checkout` — when, and only when, the port
answers `Ok(false)`.

The port's three answers carry the design:

| Answer | Meaning | Create path |
|---|---|---|
| `Ok(true)` | the tab is in a listing we understood | proceed |
| `Ok(false)` | a well-formed listing **without** the id | reject (400) |
| `Err(PortError)` | transport failure, non-2xx, unreadable listing | **proceed** |

`PortError` is payload-free by construction, so "could not tell" cannot ride the
error type; it rides the `bool`. That is why `Ok(false)` may only be returned
for a listing the client actually parsed, and why an unreadable listing is
`CamofoxError::Response` rather than an empty `Vec` upstream in
`CamofoxClient::list_tabs`.

**2. The preflight is digit-free and adds no egress.**

It is one `GET /tabs?userId=<broker user>` — the spike's re-verify primitive,
already measured (`{"running":true,"tabs":[…]}`; the listing is scoped by
`userId`, and an unscoped or foreign listing is `[]`). The request carries a
`userId` and nothing else; the response is tab ids and urls. No card value, no
`screenshot`, no `evaluate`, and nothing from the fill sequence is involved.
One extra call per create sits far inside camofox's 20 req/min per-user budget
(spike Q5).

**3. The preflight sits *after* the idempotency fast path.**

A replay of an accepted request must keep answering with the original payment id
(US-13). If the check ran first, a payment whose tab died while it was open
would turn a legitimate `200 / created:false` replay into a fresh `400`, i.e.
the dedupe index would appear to lose the payment. So the order is: validate →
`cards()` → idempotency fast path → **preflight** → insert.

**4. The rejection is a normal API error; the plugin contract is unchanged.**

`EngineError::Invalid` already maps to `ApiError::bad_request` in `http.rs`, so
no HTTP-layer change is needed, no new status code appears, and the message is a
compile-time constant — the agent's own strings are never echoed (AGENTS.md
rule 1). The agent sees an ordinary 400 from `POST /payments`; the plugin's wire
contract (endpoints, bodies, the tool surface) is untouched.

## Consequences

- **The human's click is not spent on a dead tab.** A request whose tab is gone
  fails immediately and cheaply, and the agent learns at the moment it can still
  act — re-snapshot, re-drive the checkout, ask again — instead of after an
  approval round trip.
- **A camofox blip cannot brick payment creation.** The fail-open rule is the
  point of the design, not a lenient default: `Err` proceeds and today's
  fill-time semantics (`aborted_before_submit` / `pre_submit_error`) stand.
- **Request-time validation is not the deferred fill-time re-verify.** The
  approval-window race — a tab reaped *between* approval and fill — is
  untouched by this ADR and still open. This check only sees the world as it is
  when the request arrives.
- **One extra round trip on the create path**, bounded by the client's 30 s
  request timeout. A camofox that is merely slow therefore delays creation by
  up to that bound before proceeding (fail-open), which is the same latency the
  approval-time capture already imposes at the next step.
- **An empty listing is a real answer.** A user with no tabs at all is a
  positive not-found and is rejected — correct for a broker whose tabs are
  always created by the agent that then asks to pay on one.
- **Rejected requests consume no idempotency key.** Nothing is persisted before
  the rejection, so the key stays free for the retry the skill rule tells the
  agent to make — with a *new* idempotency intent, since a refused request never
  became one.
- **Stale payments left by the old behaviour still just time out.** An agent
  that had already created a payment for a tab which then died keeps that
  payment in `pending_approval` until `approval_timeout`; nothing was filled or
  submitted, so it is harmless. `plugin/skill.md` now says so, and
  `plugin/tests/test_skill.py` locks the wording.

## References

- Bead till-2ly; client-agent finding 2026-12-21 (sentinel `tab_id`,
  `aborted_before_submit` after a wasted Approve click).
- `docs/findings/camofox-spike.md` — `GET /tabs` scoping and shape, and the
  re-verify recommendation; Q5 for the per-user request budget.
- `crates/broker/src/ports.rs` (`CamofoxPort::tab_exists`),
  `crates/broker/src/engine.rs` (`create_payment`, `TAB_NOT_FOUND`),
  `crates/camofox-client/src/client.rs` (`list_tabs`, `extract_tab_ids`),
  `crates/camofox-client/src/fill.rs` (`CamofoxFillEngine::tab_exists`),
  `plugin/skill.md` (the recovery rule).
- ADR 0004 — the approval TTL is clamped to the tab-inactivity window, which is
  why idle-reap is reachable mid-approval.
