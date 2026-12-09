"""Thin authenticated HTTP client for the till broker's agent API (spec §5).

This module is the plugin's entire network surface: three calls, one bearer
token, standard library only (AGENTS.md rule 5 — no new dependencies for the
component that talks to the broker).

# Security boundary

The plugin never sees card values (spec §5, §7; AGENTS.md rule 6). Nothing here
can acquire one: the request bodies it builds carry selectors and cart
metadata, and the broker's reply is a ``PaymentView``
(``crates/broker/src/payment.rs``), a type with no field that could carry a
PAN, expiry or CVV. Because of that this module logs nothing at all — not the
request body, not the response body, not the URL — so there is no path by
which anything card-shaped could reach a log even if the boundary were
violated upstream.

# Endpoints

The three routes are the broker's, exactly (``crates/broker/src/http.rs``):

* ``POST /payments``                → create or dedupe (US-1, US-13)
* ``GET /payments/{id}``            → immediate read (US-2 recovery, D11)
* ``GET /payments/{id}/wait?timeout=`` → one bounded long-poll (ADR 0004)
"""

from __future__ import annotations

import json
import os
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from typing import Any, Mapping, Optional

#: Broker base URL, e.g. ``http://till:8080``. Required: there is no default,
#: because guessing an address is how a request reaches the wrong host.
BROKER_URL_ENV_VAR = "TILL_BROKER_URL"

#: This agent's broker API key (ADR 0006). Required: the plugin fails closed.
AGENT_API_KEY_ENV_VAR = "TILL_AGENT_API_KEY"

#: Socket budget in seconds for the connect/read of an ordinary request. A
#: long-poll extends its own read budget by the caller's timeout (see
#: [`BrokerClient.wait_payment`]).
DEFAULT_TIMEOUT_SECONDS = 30.0

#: Slack added to a long-poll's read budget so the broker's own bound is always
#: the one that expires first.
_LONG_POLL_GRACE_SECONDS = 10.0


class BrokerError(Exception):
    """A broker call failed.

    Every message is static text chosen here, never broker-supplied detail, so
    an error string is always safe to show to the agent and to the user.
    """


class BrokerConfigError(BrokerError):
    """The plugin is misconfigured; nothing was sent (fail closed, ADR 0006)."""


class BrokerAuthError(BrokerError):
    """The broker rejected the plugin's API key (HTTP 401)."""


class PaymentNotFoundError(BrokerError):
    """The broker has no such payment for this agent (HTTP 404).

    A payment id belonging to another agent reads the same way by design
    (ADR 0006): "another agent's id" and "a bad id" are indistinguishable.
    """


class BrokerUnavailableError(BrokerError):
    """The broker could not be reached, or answered something unusable."""


@dataclass(frozen=True)
class BrokerClient:
    """An authenticated client for the broker's three agent endpoints."""

    base_url: str
    api_key: str
    timeout: float = DEFAULT_TIMEOUT_SECONDS

    def __post_init__(self) -> None:
        object.__setattr__(self, "base_url", self.base_url.strip().rstrip("/"))

    @classmethod
    def from_env(cls, environ: Optional[Mapping[str, str]] = None) -> "BrokerClient":
        """Build a client from the plugin environment.

        Read at registration time, not import time, so a missing key is a loud
        failure rather than a quietly anonymous client. An unset or empty value
        raises [`BrokerConfigError`] — fail closed, exactly like the broker's
        own key set (``crates/broker/src/auth.rs``, ADR 0006).

        # Errors

        Raises [`BrokerConfigError`] when either variable is missing, empty, or
        not an ``http(s)`` URL.
        """
        source = os.environ if environ is None else environ
        base_url = (source.get(BROKER_URL_ENV_VAR) or "").strip()
        api_key = (source.get(AGENT_API_KEY_ENV_VAR) or "").strip()

        if not base_url:
            raise BrokerConfigError(
                f"{BROKER_URL_ENV_VAR} is not set; the plugin refuses to guess "
                "the broker's address"
            )
        if not api_key:
            raise BrokerConfigError(
                f"{AGENT_API_KEY_ENV_VAR} is not set; the plugin fails closed "
                "rather than call the broker anonymously"
            )

        parsed = urllib.parse.urlsplit(base_url)
        if parsed.scheme not in ("http", "https") or not parsed.netloc:
            raise BrokerConfigError(f"{BROKER_URL_ENV_VAR} is not an http(s) URL")

        return cls(base_url=base_url, api_key=api_key)

    def create_payment(self, new_payment: Mapping[str, Any]) -> dict[str, Any]:
        """``POST /payments`` — create or dedupe.

        Returns the broker's ``CreateResponse``: ``{payment_id, created,
        state}``. ``created`` is ``False`` when the ``idempotency_key`` matched
        an existing payment, which is a success, not an error (US-13).
        """
        return self._request("POST", "/payments", body=dict(new_payment))

    def get_payment(self, payment_id: str) -> dict[str, Any]:
        """``GET /payments/{id}`` — the immediate, non-blocking read (D11)."""
        return self._request("GET", f"/payments/{_quote(payment_id)}")

    def wait_payment(self, payment_id: str, timeout_seconds: float) -> dict[str, Any]:
        """``GET /payments/{id}/wait?timeout=`` — exactly one bounded long-poll.

        One HTTP request per call. The bounded re-invoke loop belongs to the
        agent's skill, not to a sleep in here: the whole point of the long-poll
        is that the agent's turn never burns cycles waiting (D7, ADR 0004).

        An HTTP 200 is a *result*, never an error — including the timeout case,
        where the broker answers with the payment's current non-terminal state
        so the agent can decide to re-invoke. Only transport failures and
        non-2xx statuses raise.
        """
        budget = max(0.0, float(timeout_seconds))
        query = urllib.parse.urlencode({"timeout": int(budget)})
        return self._request(
            "GET",
            f"/payments/{_quote(payment_id)}/wait?{query}",
            read_timeout=self.timeout + budget + _LONG_POLL_GRACE_SECONDS,
        )

    def _request(
        self,
        method: str,
        path: str,
        *,
        body: Optional[Mapping[str, Any]] = None,
        read_timeout: Optional[float] = None,
    ) -> dict[str, Any]:
        """Perform one authenticated request and decode its JSON object body."""
        data = None if body is None else json.dumps(body).encode("utf-8")
        request = urllib.request.Request(
            f"{self.base_url}{path}", data=data, method=method
        )
        # One bearer token per agent. Nothing in the request body claims an
        # identity — the broker derives it from the key (ADR 0006).
        request.add_header("Authorization", f"Bearer {self.api_key}")
        request.add_header("Accept", "application/json")
        if data is not None:
            request.add_header("Content-Type", "application/json")

        try:
            with urllib.request.urlopen(
                request, timeout=read_timeout or self.timeout
            ) as response:
                payload = response.read()
        except urllib.error.HTTPError as error:
            raise _translate(error.code) from None
        except (urllib.error.URLError, OSError) as error:
            # The underlying reason can name a host or socket; none of it is
            # needed by the agent, so the message stays generic.
            raise BrokerUnavailableError(
                "the broker could not be reached; check that it is running and "
                f"that {BROKER_URL_ENV_VAR} points at it"
            ) from error

        if not payload:
            raise BrokerUnavailableError("the broker returned an empty response")
        try:
            decoded = json.loads(payload)
        except json.JSONDecodeError:
            raise BrokerUnavailableError(
                "the broker returned a malformed response"
            ) from None
        if not isinstance(decoded, dict):
            raise BrokerUnavailableError("the broker returned an unexpected response")
        return decoded


def _quote(payment_id: str) -> str:
    """Percent-encode a payment id for a path segment."""
    return urllib.parse.quote(str(payment_id), safe="")


def _translate(status: int) -> BrokerError:
    """Map an HTTP failure status to the plugin's error vocabulary."""
    if status == 401:
        return BrokerAuthError(
            "the broker rejected the plugin's API key; ask the operator to check "
            f"{AGENT_API_KEY_ENV_VAR}"
        )
    if status == 404:
        return PaymentNotFoundError(
            "no such payment — unknown id, or one created by another agent"
        )
    if status == 400:
        return BrokerError("the broker rejected the request as invalid")
    return BrokerUnavailableError(f"the broker answered HTTP {status}")
