# Jamie-side Hermes plugin (bead till-7 / till-wmb)

A thin Python Hermes plugin (not Rust) exposing three tools as an authenticated
HTTP client to the till broker. Card values never enter this process: the
plugin supplies **selectors or refs** and a cart summary, and the broker
supplies the values after a human approves (docs/SPEC.md §5, §7).

## Layout

| Path | What it is |
|---|---|
| `plugin.yaml` | Manifest: `provides_tools`, `entrypoint`, `skill`, required env |
| `__init__.py` | `register(ctx)` — reads the env, builds the client, registers the tools |
| `client.py` | The whole network surface: three calls, one bearer token, stdlib `urllib` |
| `tools.py` | The three tools, their JSON schemas, and `POST /payments` body validation |
| `skill.md` | The skill text the agent follows — **carries the US-3/4/5 retry rules verbatim** |
| `tests/` | Stdlib `unittest` suite against a mock broker (`tests/mock_broker.py`) |

## Tools (spec §5)

- `request_payment(cart, tab_id, fields, submit_selector | submit_ref,
   idempotency_key) -> payment_id`
- `wait_for_payment(payment_id, timeout_seconds) -> status` — one bounded
  long-poll per call; the agent re-invokes, it never sleeps (D7, ADR 0004)
- `get_payment(payment_id) -> status` — immediate read, for restart recovery
  (D11)

`fields` entries are `{selector | ref, field_kind}` with
`field_kind ∈ {card_number, expiry, cvv, cardholder_name, billing_postcode}`.
Each entry addresses one input exactly once: a main-frame CSS `selector`, or a
Camofox `ref` from the agent's aria snapshot (`e1` for
`textbox "Card number" [e1]`) when the field lives inside a cross-origin
payment-provider iframe (ADR 0010). `submit_selector` and `submit_ref` are the
same choice for the pay button. Anything else — including a `value` key — is
rejected before a request is sent.

## Skill rules the plugin's instructions must encode (US-3/4/5)

- On `ambiguous`: tell the user the payment may have gone through; **never**
  auto-retry.
- On `approval_timeout` / `aborted_before_submit`: offer to restart the
  checkout from the event page.
- On `declined`: hard stop; no retry without a new explicit instruction.

The text lives in `skill.md` and is asserted verbatim by
`tests/test_skill.py`, so it cannot drift from the spec.

## Configuration (plugin env)

| Variable | Meaning |
|---|---|
| `TILL_BROKER_URL` | Base URL of the broker, e.g. `http://till:8080`. No default — the plugin refuses to guess an address. |
| `TILL_AGENT_API_KEY` | This agent's broker API key (`TILL_AGENT_KEYS` on the broker side, ADR 0006). No default. |

Both are read at **registration** time and both are required: a missing value
raises `BrokerConfigError` and registers nothing, mirroring the broker's own
fail-closed key set. The client sends `Authorization: Bearer <key>` and nothing
in a request body claims an identity.

## Tests

```bash
python3 -m unittest discover -s plugin -t .   # also part of ./script/checks
```

Stdlib `unittest` and `http.server` only — no pytest, no `requests`, no new
dependency for a component this small (AGENTS.md rule 5). The mock broker
implements the real routes and wire shapes from `crates/broker/src/http.rs`.

## Loading into a local hermes instance

1. Export the two variables above for the agent's hermes process:
   `TILL_BROKER_URL=... TILL_AGENT_API_KEY=...`.
2. Make this directory available to hermes as a plugin (copy or symlink
   `plugin/` into the instance's plugin directory, or add its parent to the
   plugin search path), keeping `plugin.yaml` at the plugin root.
3. Restart / reload the hermes instance and confirm `request_payment`,
   `wait_for_payment` and `get_payment` appear as available tools and that the
   skill text is attached to the plugin.
4. With a broker running, call `get_payment` with a bogus id: a clean "no such
   payment" proves auth and wiring without creating a payment.

This is a manual step (third acceptance criterion) — the exact plugin directory
and manifest keys belong to the hermes host, not to this repo.
