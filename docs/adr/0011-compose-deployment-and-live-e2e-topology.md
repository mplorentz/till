# ADR 0011 — Compose deployment and the live E2E topology

- **Status:** Accepted
- **Date:** 2026-11-30
- **Bead:** till-u8p (E2E matrix, crash recovery, Docker packaging + Mini
  deployment); closes SPEC §13 step 7
- **Spec:** §9 (mock checkout site), §13 (implementation order); AGENTS.md
  rules 1, 3, 4; US-10, US-12, US-13, US-14
- **Related:** ADR 0002 (age identity, as amended 2026-11-21), ADR 0005
  (camofox boundary), ADR 0008/0009 (artifacts, engine-owned captures),
  ADR 0010 (provider-iframe fixture)

## Context

The live acceptance suite existed but could not actually run against the
deployed camofox. Three verified facts forced a topology decision:

1. The camofox container cannot reach the host on **any** port — not the host's
   LAN address, not camofox's own published `9377`, and not the docker bridge
   gateway. Inbound host→container works; container→host does not.
2. Consequently anything the browser must load has to be reachable from *inside*
   the camofox container. The verified working pattern is a sibling container on
   the same compose network, addressed by container name or IP.
3. The existing suite stood the mock checkout up **in-process on localhost**,
   which the camofox container therefore cannot navigate to. Its `#[ignore]`
   tests would have failed on the test host as written.

The spec's mock site already anticipated the shape ("two ports, one shared
state") for the provider-iframe fixture, but only in-process — the container
case had no way to serve two origins over one counter.

## Decision

**Deploy as one compose network, and make the harness's two vantages explicit
env knobs.**

1. `docker/docker-compose.yml` runs `broker` + `camofox` + `mock-checkout` as
   siblings on one compose network. The browser reaches the mock at
   `http://mock-checkout:9390`; the broker reaches the browser at
   `http://camofox:9377`. There is no firewall story because nothing crosses
   the container→host boundary.
2. The mock site gains an optional second listener (`MOCK_CHECKOUT_PROVIDER_BIND`)
   in the same process over the same `AppState`, so the provider-iframe fixture
   keeps one counter across two origins when containerized. This is the
   in-process fixture's guarantee, moved into the image rather than reinvented.
3. The live suite resolves the mock through three optional variables:
   `TILL_MOCK_CHECKOUT_URL` (browser vantage — what a tab is navigated to),
   `TILL_MOCK_CHECKOUT_PROVIDER_URL` (browser vantage, provider origin), and
   `TILL_MOCK_CHECKOUT_STATS_URL` (host vantage — where the test reads
   `/stats`). Unset means the in-process mock, so a dev machine is unchanged.
4. Because the containerized counter is shared by the whole suite, every
   `/stats` assertion is a **delta from the test's own baseline**, and
   `script/e2e` runs the suite with `--test-threads=1`.
5. Crash-during-`submitting` (US-12) is exercised live by a **port script**, not
   a fake: `ParkedClickCamofox` delegates every call to the real fill engine and
   parks after the real click has landed, which is exactly "the latch is
   committed, the click went out, the broker never learned". The mock's counter
   proves the click happened once and the recovered broker does not click again.
6. The redaction audit is layered: `script/no-card-digits` audits committed
   source (unchanged); `script/redaction-audit` audits runtime output — logs,
   the SQLite database and its WAL, counter files, captured harness output. It
   names only the offending files (never the matched text, which may be the
   card) and fails closed: a scanner error is a failure, and the audit runs
   even when the suite it is auditing has failed. `script/checks` runs it over
   the test suite's own output in CI; `script/e2e` runs it over the harness
   output, the live stack's container logs and the database.

## Consequences

- Deployment is a `docker compose up` on the Mini with a gitignored env file;
  no secret is ever an image layer, and `docker image inspect` shows none.
- The suite is order-independent but not parallel-safe in the containerized
  configuration; `script/e2e` owns that constraint rather than each test.
- `TILL_CAMOFOX_URL` is now supplied by the compose file (service name), so the
  docker-bridge address in earlier notes is only relevant to the old ad-hoc
  setup.
- The camofox image tag stays a deployment fact (`TILL_CAMOFOX_IMAGE`), not a
  repo constant — consistent with SPEC D4's "host details deliberately
  unspecified".
- No age passphrase exists to provision: ADR 0002 as amended keeps the identity
  as a generated file on the broker's volume. The bead description's mention of
  an "age passphrase" in the env file is superseded by that amendment; adding
  one would be a separate ADR 0002 change.
