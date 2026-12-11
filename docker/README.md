# Deployment (bead till-8)

Docker packaging for the test host (host names are deliberately unspecified in
this repo). Three services, one compose network:

| Service | What it is | Ports |
|---|---|---|
| `broker` (`till`) | `till-bot` — agent HTTP API + Discord gateway (ADR 0006), plus the `till-card` CLI | 8080 |
| `camofox` | the browser the broker drives (ADR 0005) | 9377 |
| `mock-checkout` (`till-mock`) | the 4-mode mock checkout site + `/stats` (SPEC §9) | 9390 (shop), 9391 (provider) |

## Files

- `Dockerfile` — one builder, two runtime targets (`broker`, `mock-checkout`).
  Release build, `--locked`, non-root users, `/data` volumes.
- `docker-compose.yml` — the stack. Everything is co-networked, so the
  container→host firewall between camofox and the host (spike note 1) never
  comes into play: the browser reaches the mock at `http://mock-checkout:9390`,
  the broker reaches the browser at `http://camofox:9377`.
- `env.example` — the committed shape of the secrets file.

**Secrets live in `docker/.env` only** — Discord bot token, per-agent API keys,
the camofox user id. They are passed with `env_file`, never as `ARG`/`ENV` in
an image, and `.env` is gitignored. `docker image inspect` must never show them.

## Deploy to the Mini

```console
cp docker/env.example docker/.env      # then fill it in; never commit it
docker compose -f docker/docker-compose.yml build
docker compose -f docker/docker-compose.yml up -d
docker compose -f docker/docker-compose.yml ps
```

Register a card — prompted, no echo, never as an argument (ADR 0007):

```console
docker exec -it till till-card add
docker exec -it till till-card list
```

Smoke the mock site from the host:

```console
./script/mock-checkout-curl.sh
```

### What the broker needs from ops

- **camofox ≥ 1.16.** Its `/type` plugin-bus payload is length-only (upstream
  #9436), which is what makes fill-via-`/type` bus-clean. On 1.13.0 the fill,
  submit-once and masking behaviour is correct, but nothing exercises bus
  redaction — an HTTP-side test cannot observe the in-container bus on any
  version (spike note 4).
- **Playwright tracing OFF for payment tabs.** Traces write fill values to disk
  in plaintext (spike finding A).
- **The broker shares the agent's `userId`** until camofox ships per-principal
  auth and tab leasing (ADR 0005 Tier 2).

## The e2e matrix (`script/e2e`)

`script/e2e` runs the live acceptance suite from the host against this stack:
all four mock modes, the crash-during-`submitting` recovery, the idempotent
retry, the late-approve rejection and the provider-iframe fill. It then audits
the stack's logs, database and screenshots for card-shaped digits.

```console
TILL_CAMOFOX_URL=http://localhost:9377 \
TILL_CAMOFOX_USER_ID=jamie \
TILL_MOCK_CHECKOUT_URL=http://mock-checkout:9390 \
TILL_MOCK_CHECKOUT_PROVIDER_URL=http://mock-checkout:9391 \
TILL_MOCK_CHECKOUT_STATS_URL=http://localhost:9390 \
  ./script/e2e
```

Two vantages, deliberately: the browser must be navigated to a name the
*camofox container* resolves (`mock-checkout`), while the host-side test reads
`/stats` from the published port (`localhost:9390`).

## Card vault (bead till-7q6)

There is no card secret to provision: the broker generates its own `age`
identity on first use and keeps it **in the data volume** (ADR 0002 as amended
2026-11-21, `age-identity.txt`, mode `0600`, path from `TILL_AGE_IDENTITY` or
next to `TILL_DB`). Generate once, when absent — deleting it makes every
stored card undecryptable. Losing the volume means re-entering the cards.

Card values are never accepted as arguments. The card is stored as ciphertext
plus its pet name and last four; the human picks it at approval time in
Discord.

## Camofox client (bead till-ipx)

The broker drives the browser through `crates/camofox-client`, configured from
the environment:

| Variable | Meaning |
|---|---|
| `TILL_CAMOFOX_URL` | Base URL of the camofox instance. Set by the compose file to `http://camofox:9377`; the `http://localhost:9377` default is for local development only. |
| `TILL_CAMOFOX_USER_ID` | The `userId` the broker acts as. **Must be the agent's** `userId`: tabs are strictly `userId`-scoped with no transfer API (spike Q3, ADR 0005). There is no default — guessing would address the wrong tabs. |
| `TILL_CAMOFOX_ACCESS_KEY` | Optional access key for the camofox access-key middleware (ADR 0005 Tier 1). Unset on a stock local instance. |
| `TILL_CAMOFOX_SESSION_KEY` | Tab group; defaults to `till-payments` (spike finding D). |
| `TILL_ARTIFACTS_DIR` | Directory for masked screenshots, one file per `(payment_id, kind)`, written `0600` (ADR 0008). On the broker's volume, readable by the Discord gateway. |

## Redaction audit

`script/redaction-audit <paths…>` greps logs, database files and dumps for
card-shaped digit runs (13–19 digits). On a hit it names only the offending
files — never the matched text, which may be the card — and a scanner error is
a failure, not a clean result. `script/checks` runs it over the test suite's own
output in CI (including when the suite fails); `script/e2e` runs it over the
harness output, this stack's container logs and the database after the live
matrix. It complements `script/no-card-digits`, which audits committed source.
