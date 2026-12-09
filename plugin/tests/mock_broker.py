"""A stdlib mock of the broker's agent API, for the plugin's tests.

It implements the three real routes with the real wire shapes
(``crates/broker/src/http.rs``), enforces the bearer key the way ADR 0006
describes, and records every request so tests can assert on exactly what the
plugin put on the wire — including that it never put a card value anywhere.

Standard library only (``http.server``), like the plugin itself: no new test
dependency for a component this small (AGENTS.md rule 5).
"""

from __future__ import annotations

import json
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Optional
from urllib.parse import parse_qs, urlsplit

DEFAULT_AGENT_KEY = "test-agent-key"

#: A payment's state before anything is submitted (``PaymentState``,
#: ``crates/broker/src/state.rs``).
PENDING_APPROVAL = "pending_approval"


class RecordedRequest:
    """One request the mock broker received."""

    def __init__(
        self,
        method: str,
        path: str,
        query: dict[str, list[str]],
        headers: Any,
        body: Optional[dict[str, Any]],
    ) -> None:
        self.method = method
        self.path = path
        self.query = query
        self.headers = headers
        self.body = body

    @property
    def bearer(self) -> Optional[str]:
        """The decoded ``Authorization: Bearer`` value, if any."""
        raw = self.headers.get("Authorization")
        if not raw or not raw.startswith("Bearer "):
            return None
        return raw[len("Bearer ") :]

    def __repr__(self) -> str:  # pragma: no cover - debugging aid
        return f"RecordedRequest({self.method} {self.path} body={self.body!r})"


class MockBroker:
    """A running mock broker. Use as a context manager."""

    def __init__(self, api_key: str = DEFAULT_AGENT_KEY) -> None:
        self.api_key = api_key
        self.requests: list[RecordedRequest] = []
        self._payments: dict[str, dict[str, Any]] = {}
        self._idempotency: dict[str, str] = {}
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(self))
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    # -- lifecycle ---------------------------------------------------------

    def __enter__(self) -> "MockBroker":
        self._thread.start()
        return self

    def __exit__(self, *exc_info: Any) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    @property
    def base_url(self) -> str:
        """The URL to point the plugin at."""
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    # -- inspection --------------------------------------------------------

    def set_state(self, payment_id: str, state: str) -> None:
        """Force a payment's state, so tests can exercise terminal branches."""
        self._payments[payment_id]["state"] = state

    def view(self, payment_id: str) -> dict[str, Any]:
        """The stored ``PaymentView`` for a payment."""
        return dict(self._payments[payment_id])

    @property
    def payment_count(self) -> int:
        """How many payments exist — proves idempotency did not duplicate one."""
        return len(self._payments)

    # -- routing -----------------------------------------------------------

    def handle(self, method: str, raw_path: str, headers: Any, raw_body: bytes) -> tuple[int, dict[str, Any]]:
        """Service one request and return ``(status, json_body)``."""
        split = urlsplit(raw_path)
        query = parse_qs(split.query)
        body = None
        if raw_body:
            try:
                body = json.loads(raw_body)
            except json.JSONDecodeError:
                return 400, {"error": {"code": "invalid_request", "message": "bad json"}}

        self.requests.append(RecordedRequest(method, split.path, query, headers, body))

        if headers.get("Authorization") != f"Bearer {self.api_key}":
            return 401, {
                "error": {
                    "code": "unauthorized",
                    "message": "a valid agent API key is required",
                }
            }

        segments = [chunk for chunk in split.path.split("/") if chunk]
        if method == "POST" and segments == ["payments"]:
            return self._create(body or {})
        if method == "GET" and len(segments) == 2 and segments[0] == "payments":
            payment_id = segments[1]
            if payment_id not in self._payments:
                return 404, {"error": {"code": "not_found", "message": "no such payment"}}
            return 200, self.view(payment_id)
        if (
            method == "GET"
            and len(segments) == 3
            and segments[0] == "payments"
            and segments[2] == "wait"
        ):
            payment_id = segments[1]
            if payment_id not in self._payments:
                return 404, {"error": {"code": "not_found", "message": "no such payment"}}
            # ADR 0004: a wait answers with the current state, 200 even when the
            # budget elapsed without a change.
            return 200, self.view(payment_id)
        return 404, {"error": {"code": "not_found", "message": "no such route"}}

    def _create(self, body: dict[str, Any]) -> tuple[int, dict[str, Any]]:
        key = body.get("idempotency_key")
        if key in self._idempotency:
            payment_id = self._idempotency[key]
            return 200, {
                "payment_id": payment_id,
                "created": False,
                "state": self._payments[payment_id]["state"],
            }

        payment_id = str(uuid.uuid4())
        self._payments[payment_id] = {
            "payment_id": payment_id,
            "state": PENDING_APPROVAL,
            "cart": body.get("cart", {}),
            "fields": body.get("fields", []),
            "submit_selector": body.get("submit_selector", ""),
            "submit_ref": body.get("submit_ref"),
            "tab_id": body.get("tab_id", ""),
            "approval_deadline": 0,
            "created_at": 0,
            "updated_at": 0,
        }
        self._idempotency[key] = payment_id
        return 201, {
            "payment_id": payment_id,
            "created": True,
            "state": PENDING_APPROVAL,
        }


def _make_handler(broker: MockBroker) -> type[BaseHTTPRequestHandler]:
    """Build a request handler bound to one [`MockBroker`]."""

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self) -> None:  # noqa: N802 - stdlib naming
            self._dispatch("POST")

        def do_GET(self) -> None:  # noqa: N802 - stdlib naming
            self._dispatch("GET")

        def _dispatch(self, method: str) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            raw_body = self.rfile.read(length) if length else b""
            status, payload = broker.handle(method, self.path, self.headers, raw_body)
            encoded = json.dumps(payload).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def log_message(self, *args: Any) -> None:
            """Stay silent: a test log should not echo request paths."""

    return Handler
