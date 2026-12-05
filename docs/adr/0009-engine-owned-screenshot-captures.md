# ADR 0009 — The engine owns both screenshot captures

- **Status:** Accepted
- **Date:** 2026-11-22
- **Bead:** till-q1k (Discord gateway: approval + result-review buttons)
- **Spec:** §6 (approval & result-review UX), §7 (Camofox interaction rules);
  AGENTS.md rules 1, 4, 6, 7; US-6, US-10, US-14
- **Amends:** ADR 0008 (who writes `ArtifactKind::Approval`, and the "the
  screenshot is the gateway's business" doctrine in `broker::ports`)
- **Supersedes:** the screenshot division recorded in the till-q1k bead note
  (2026-11-21), items (1) and (2) — see §Decision 4
- **Related:** ADR 0003 (serenity, framework-free), ADR 0006 (in-process
  decisions), ADR 0007 (approval-time card choice)

## Context

The converged design for this bead recorded a screenshot division that the code
had already outgrown:

> the engine is image-free by design (`ports.rs` doc: "the screenshot is the
> gateway's business") — so `discord-gw` captures BOTH screenshots itself via
> `camofox-client`. … (1) `ApprovalRequest`/`ResultReviewRequest` do NOT carry
> `tab_id` — the port needs a small extension so the gateway knows which tab to
> screenshot …

Two facts made that reading stale before implementation started:

1. **ADR 0008 (accepted 2026-11-22) already moved the result capture into the
   engine.** `engine.rs` calls `CamofoxPort::capture_masked_result` after the
   confirmed submit and writes the bytes to `ScreenshotStore` under
   `ArtifactKind::Result`; `ResultReviewRequest` deliberately carries no pixels
   and no `tab_id`, because the artifact path *is* the handoff contract.
2. **AGENTS.md rule 4 is structural only because that port method has one
   caller.** `capture_masked_result` fuses "clear the payment fields" to "return
   pixels", so the only way an image can leave the broker is through a method
   that has already masked it. A second pixel-egress path in the gateway — a
   second caller of `CamofoxClient::screenshot` — would put that guarantee back
   under review instead of under the type system.

So the bead note's premise ("the engine is image-free") was half-true: the
engine has been the pixel *driver* since ADR 0008. What was left of the old
doctrine was the approval screenshot, and the `tab_id` port extension the note
proposed to add for it.

At the plan gate the operator asked the direct question — *why don't we make the
engine screenshot-aware?* — and this ADR records the answer that was adopted.

## Considered options

- **A. Keep the bead note's division** (gateway captures both; extend
  `ApprovalRequest`/`ResultReviewRequest` with `tab_id`, and `ApprovalRequest`
  with the field selectors so the gateway could mask before capturing).
  Rejected: two capture paths to audit for rule 4, a `CamofoxPort` shared into a
  second crate, a widened `DiscordPort` surface, and a screenshot round-trip
  inside the gateway's message build for no benefit.
- **B. The engine captures both; the gateway reads artifacts by path**
  (chosen). One capture site, one masking site, one handoff mechanism, and a
  gateway whose entire coupling to the browser is "read a file named after the
  payment".
- **C. Return pixels through `DiscordPort`** (a `screenshot: Vec<u8>` field on
  the request types). Rejected in ADR 0008 and still rejected: it makes the
  engine transport images through a trait that never needs to understand them,
  and it turns a `Copy` struct of ids into an allocation.

## Decision

1. **The engine captures both screenshots.** The approval-time checkout page
   (US-6) is captured in `PaymentEngine::create_payment`, at the instant the
   design names ("at approval-request time, not by the agent"), through the same
   fused `CamofoxPort::capture_masked_result` the result capture uses. Both
   captures land in `ScreenshotStore` keyed by `(payment_id, kind)`:
   `<dir>/<payment_id>-approval.png` and `<dir>/<payment_id>-result.png`.

2. **`capture_masked_result` remains the single pixel egress.** Because the
   approval capture reuses it, "mask or clear the payment fields before every
   screenshot that leaves the broker" (AGENTS.md rule 4, US-10) still has
   exactly one call path to audit, and the gateway cannot capture at all.

3. **The Discord gateway is image-free *and* Camofox-free.** `discord-gw` reads
   the artifact by path and uploads the bytes; it never holds a `CamofoxPort`,
   never sees a `tab_id`, and has no Camofox dependency in its library code (the
   `till-bot` binary builds the fill engine and hands it to the payment engine
   only).

4. **The port types are not extended.** `ApprovalRequest` and
   `ResultReviewRequest` keep their shape (`payment_id`, cart, deadline, card
   listing); no `tab_id` and no field selectors cross the Discord boundary. This
   supersedes items (1) and (2) of the bead note: the "gap" it describes is
   closed by removing the need, not by widening the port.

5. **Capture failures degrade, they do not fail the payment.** A failed approval
   capture logs a payload-free line and the message is posted without a picture
   (US-6: a gateway failure must never cost the human the buttons). A failed
   result capture leaves the payment `awaiting_result_review` and unillustrated,
   as ADR 0008 already decided.

6. **`ArtifactKind::Approval`'s writer is the engine**, resolving the ambiguity
   ADR 0008 left when it introduced the kind "so the gateway has one seam".

## Consequences

**Good**

- One capture path, one masking site: rule 4 is enforced by type shape, not by
  two crates remembering to clear fields.
- The gateway narrows to messages: no browser client, no `tab_id`, no port
  extension, and a test suite that needs no Camofox double to prove what the
  human sees.
- Both screenshots now share one handoff contract (a path keyed by payment id),
  so "what did the human actually see" is answerable for the approval message
  too, not just the result.

**Bad / accepted costs**

- `POST /payments` gains one evaluate + one screenshot round-trip (best-effort,
  bounded by the client's 30 s request timeout, and skipped entirely on the
  idempotency dedupe path, which returns before the capture).
- The engine loses the "image-free" label. It never transported pixels over
  `DiscordPort` and still does not; what it gains is capture *timing*
  responsibility for both kinds. `broker::ports`' module doc is rewritten to say
  so: capture is the engine's business, presentation is the gateway's.
- The bead note's stated division is superseded; that supersession is recorded
  here rather than left to be rediscovered from a diff.

**Verified deviation (serenity version).** ADR 0003 pinned "serenity 0.13.x" but
recorded that the version was never checked, because the spike host had no
crates.io access. At implementation time `serenity@0.13` does not exist; 0.12.5
is the newest published release. The gateway is implemented against 0.12.5 —
framework-free, as ADR 0003 requires — and the pin is recorded in
`crates/discord-gw/Cargo.toml`.

## References

- `docs/SPEC.md` §6 (approval and result-review UX), §7 (Camofox rules)
- AGENTS.md rules 1, 4, 6, 7
- ADR 0001 (state is the authority for a click), ADR 0003 (serenity, no command
  framework), ADR 0006 (decisions reach the engine in-process), ADR 0007
  (approval-time card choice), ADR 0008 (the artifact handoff this extends)
