"""The plugin registers three tools against a mock broker (acceptance criterion 1).

Each test drives the *registered handler* — the callable Hermes would invoke —
against [`MockBroker`], and then asserts both the tool's return value and what
actually reached the wire.
"""

from __future__ import annotations

import os
import unittest
from unittest import mock

import plugin
from plugin.client import AGENT_API_KEY_ENV_VAR, BROKER_URL_ENV_VAR

from .mock_broker import DEFAULT_AGENT_KEY, PENDING_APPROVAL, MockBroker

CART = {
    "merchant_origin": "https://shop.example",
    "items": [{"name": "Standing ticket", "quantity": 2, "unit_price": "45.00"}],
    "total": "90.00",
    "currency": "AUD",
}

# Selectors only — a `fields` entry names where a value goes, never the value.
FIELDS = [
    {"selector": "#card-number", "field_kind": "card_number"},
    {"selector": "#card-expiry", "field_kind": "expiry"},
    {"selector": "#card-cvc", "field_kind": "cvv"},
]

SUBMIT_SELECTOR = "#pay-now"
IDEMPOTENCY_KEY = "cart-42-attempt-1"
TAB_ID = "tab-7"


class FakeContext:
    """The ``PluginContext`` surface the plugin uses, recorded for assertions.

    Mirrors the running host's signature (hermes_cli/plugins_context.py:270,
    verified against hermes-jamie 2026-12-21): register_tool(name, toolset,
    schema, handler, ...) and register_skill(name, path, description, ...).
    """

    def __init__(self) -> None:
        self.tools: dict[str, dict] = {}
        self.skills: list[dict] = []

    def register_tool(self, name, toolset, schema, handler, **_ignored) -> None:
        self.tools[name] = {
            "toolset": toolset,
            "schema": schema,
            "handler": handler,
        }

    def register_skill(self, name, path, description="", **_ignored) -> None:
        self.skills.append({"name": name, "path": path, "description": description})


class RegisterTest(unittest.TestCase):
    """`register(ctx)` against a live mock broker."""

    def setUp(self) -> None:
        self.broker = MockBroker()
        self.broker.__enter__()
        self.addCleanup(self.broker.__exit__)
        self.ctx = FakeContext()
        environ = {
            BROKER_URL_ENV_VAR: self.broker.base_url,
            AGENT_API_KEY_ENV_VAR: DEFAULT_AGENT_KEY,
        }
        patcher = mock.patch.dict(os.environ, environ, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)
        plugin.register(self.ctx)

    def request_payment(self, **overrides):
        """Call the registered `request_payment` handler with the fixture cart."""
        arguments = {
            "cart": CART,
            "tab_id": TAB_ID,
            "fields": FIELDS,
            "submit_selector": SUBMIT_SELECTOR,
            "idempotency_key": IDEMPOTENCY_KEY,
        }
        arguments.update(overrides)
        return self.ctx.tools["request_payment"]["handler"](**arguments)

    def test_register_registers_exactly_three_tools(self) -> None:
        self.assertEqual(
            set(self.ctx.tools),
            {"request_payment", "wait_for_payment", "get_payment"},
        )

    def test_tools_register_in_the_payments_toolset(self) -> None:
        for spec in self.ctx.tools.values():
            self.assertEqual(spec["toolset"], "payments")
            # The host contract: the whole spec dict (name/description/
            # parameters) rides in schema=, not as separate kwargs.
            self.assertIn("parameters", spec["schema"])
            self.assertIn("description", spec["schema"])

    def test_skill_registers_by_path_and_the_file_exists(self) -> None:
        # The retry rules are load-bearing: the skill must be registered, and
        # its path must point at the shipped file.
        self.assertEqual(len(self.ctx.skills), 1)
        skill = self.ctx.skills[0]
        self.assertEqual(skill["name"], "payments")
        self.assertTrue(skill["path"].exists(), f"missing {skill['path']}")
        self.assertIn("NEVER auto-retry", skill["path"].read_text(encoding="utf-8"))

    def test_request_payment_returns_payment_id(self) -> None:
        payment_id = self.request_payment()
        self.assertEqual(payment_id, self.broker.view(payment_id)["payment_id"])

    def test_request_payment_body_carries_selectors_and_no_card_values(self) -> None:
        self.request_payment()
        body = self.broker.requests[0].body
        self.assertEqual(
            set(body),
            {"idempotency_key", "tab_id", "cart", "fields", "submit"},
        )
        self.assertEqual(
            [set(field) for field in body["fields"]],
            [{"selector", "field_kind"} for _ in FIELDS],
        )

    def test_request_payment_sends_bearer_key(self) -> None:
        self.request_payment()
        self.assertEqual(self.broker.requests[0].bearer, DEFAULT_AGENT_KEY)

    def test_wait_for_payment_is_one_long_poll_not_a_loop(self) -> None:
        payment_id = self.request_payment()
        del self.broker.requests[:]
        status = self.ctx.tools["wait_for_payment"]["handler"](
            payment_id=payment_id, timeout_seconds=25
        )
        self.assertEqual(len(self.broker.requests), 1)
        self.assertEqual(self.broker.requests[0].query["timeout"], ["25"])
        self.assertEqual(status["state"], PENDING_APPROVAL)

    def test_wait_for_payment_reports_a_terminal_state(self) -> None:
        payment_id = self.request_payment()
        self.broker.set_state(payment_id, "ambiguous")
        status = self.ctx.tools["wait_for_payment"]["handler"](
            payment_id=payment_id, timeout_seconds=5
        )
        self.assertEqual(status["state"], "ambiguous")

    def test_get_payment_is_immediate_read(self) -> None:
        payment_id = self.request_payment()
        del self.broker.requests[:]
        status = self.ctx.tools["get_payment"]["handler"](payment_id=payment_id)
        self.assertEqual(len(self.broker.requests), 1)
        self.assertEqual(self.broker.requests[0].path, f"/payments/{payment_id}")
        self.assertEqual(status["payment_id"], payment_id)

    def test_idempotency_key_dedupes_without_creating_a_second_payment(self) -> None:
        first = self.request_payment()
        second = self.request_payment()
        self.assertEqual(first, second)
        self.assertEqual(self.broker.payment_count, 1)

    def test_request_payment_carries_refs_for_a_provider_iframe(self) -> None:
        # The Stripe-style shape: fields and the pay button all live inside the
        # cross-origin provider iframe, so the agent reports refs (ADR 0010).
        self.request_payment(
            fields=[
                {"ref": "e1", "field_kind": "card_number"},
                {"ref": "e2", "field_kind": "expiry"},
                {"ref": "e3", "field_kind": "cvv"},
            ],
            submit_selector=None,
            submit_ref="e4",
        )
        body = self.broker.requests[0].body
        self.assertEqual(
            set(body),
            {"idempotency_key", "tab_id", "cart", "fields", "submit"},
        )
        self.assertEqual(
            body["fields"],
            [
                {"field_kind": "card_number", "ref": "e1"},
                {"field_kind": "expiry", "ref": "e2"},
                {"field_kind": "cvv", "ref": "e3"},
            ],
        )
        self.assertEqual(body["submit"], {"ref": "e4"})


if __name__ == "__main__":
    unittest.main()
