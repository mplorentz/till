"""Client behaviour the rest of the system relies on: fail closed, no smuggling."""

from __future__ import annotations

import os
import unittest
from unittest import mock

from plugin.client import (
    AGENT_API_KEY_ENV_VAR,
    BROKER_URL_ENV_VAR,
    BrokerClient,
    BrokerConfigError,
    PaymentNotFoundError,
)
from plugin.tools import CARD_FIELD_KINDS, ToolInputError, build_new_payment

from .mock_broker import DEFAULT_AGENT_KEY, MockBroker


class ConfigurationTest(unittest.TestCase):
    """A misconfigured plugin must refuse to send anything (ADR 0006)."""

    def test_missing_env_fails_closed(self) -> None:
        with mock.patch.dict(os.environ, {BROKER_URL_ENV_VAR: "http://broker.test"}, clear=True):
            with self.assertRaises(BrokerConfigError) as caught:
                BrokerClient.from_env()
        self.assertIn(AGENT_API_KEY_ENV_VAR, str(caught.exception))

    def test_missing_broker_url_fails_closed(self) -> None:
        with mock.patch.dict(os.environ, {AGENT_API_KEY_ENV_VAR: DEFAULT_AGENT_KEY}, clear=True):
            with self.assertRaises(BrokerConfigError) as caught:
                BrokerClient.from_env()
        self.assertIn(BROKER_URL_ENV_VAR, str(caught.exception))

    def test_registration_without_a_key_sends_nothing(self) -> None:
        with MockBroker() as broker:
            environ = {BROKER_URL_ENV_VAR: broker.base_url}
            with mock.patch.dict(os.environ, environ, clear=True):
                with self.assertRaises(BrokerConfigError):
                    BrokerClient.from_env()
            self.assertEqual(broker.requests, [])


class ErrorMappingTest(unittest.TestCase):
    """HTTP failures become stable, safe plugin errors."""

    def setUp(self) -> None:
        self.broker = MockBroker()
        self.broker.__enter__()
        self.addCleanup(self.broker.__exit__)
        self.client = BrokerClient(base_url=self.broker.base_url, api_key=DEFAULT_AGENT_KEY)

    def test_404_is_not_found(self) -> None:
        with self.assertRaises(PaymentNotFoundError) as caught:
            self.client.get_payment("not-a-payment")
        self.assertIn("no such payment", str(caught.exception))


class FieldSmugglingTest(unittest.TestCase):
    """`fields` may only ever carry a selector and a kind (spec §5, §7)."""

    BASE = {
        "cart": {
            "merchant_origin": "https://shop.example",
            "items": [{"name": "Standing ticket"}],
            "total": "45.00",
            "currency": "AUD",
        },
        "tab_id": "tab-7",
        "idempotency_key": "cart-42-attempt-1",
    }

    def test_field_value_is_rejected_before_any_request(self) -> None:
        with self.assertRaises(ToolInputError):
            build_new_payment(
                **self.BASE,
                fields=[{"selector": "#card-number", "field_kind": "card_number", "value": "x"}],
            )

    def test_unknown_field_kind_is_rejected(self) -> None:
        with self.assertRaises(ToolInputError) as caught:
            build_new_payment(
                **self.BASE,
                submit_selector="#pay-now",
                fields=[{"selector": "#nickname", "field_kind": "nickname"}],
            )
        self.assertIn("field_kind", str(caught.exception))

    def test_accepted_field_kinds_match_the_broker(self) -> None:
        self.assertEqual(
            CARD_FIELD_KINDS,
            ("card_number", "expiry", "cvv", "cardholder_name", "billing_postcode"),
        )


class RefAddressingTest(unittest.TestCase):
    """A field or button may be addressed by ref instead of selector (ADR 0010)."""

    BASE = {
        "cart": {
            "merchant_origin": "https://shop.example",
            "items": [{"name": "Standing ticket"}],
            "total": "45.00",
            "currency": "AUD",
        },
        "tab_id": "tab-7",
        "idempotency_key": "cart-42-attempt-1",
    }

    def test_ref_field_is_forwarded_and_selector_omitted(self) -> None:
        body = build_new_payment(
            **self.BASE,
            submit_selector="#pay-now",
            fields=[{"ref": "e1", "field_kind": "card_number"}],
        )
        self.assertEqual(body["fields"], [{"field_kind": "card_number", "ref": "e1"}])
        self.assertNotIn("selector", body["fields"][0])

    def test_submit_ref_is_forwarded_instead_of_selector(self) -> None:
        body = build_new_payment(
            **self.BASE,
            submit_ref="e4",
            fields=[{"ref": "e1", "field_kind": "card_number"}],
        )
        self.assertEqual(body["submit"], {"ref": "e4"})
        self.assertNotIn("submit_selector", body)

    def test_field_with_both_selector_and_ref_is_rejected(self) -> None:
        with self.assertRaises(ToolInputError):
            build_new_payment(
                **self.BASE,
                submit_selector="#pay-now",
                fields=[{"selector": "#card", "ref": "e1", "field_kind": "card_number"}],
            )

    def test_field_with_neither_selector_nor_ref_is_rejected(self) -> None:
        with self.assertRaises(ToolInputError) as caught:
            build_new_payment(
                **self.BASE,
                submit_selector="#pay-now",
                fields=[{"field_kind": "card_number"}],
            )
        self.assertIn("selector", str(caught.exception))

    def test_submit_needs_exactly_one_address(self) -> None:
        fields = [{"selector": "#card", "field_kind": "card_number"}]
        with self.assertRaises(ToolInputError):
            build_new_payment(**self.BASE, fields=fields)  # neither
        with self.assertRaises(ToolInputError):
            build_new_payment(
                **self.BASE, fields=fields, submit_selector="#pay", submit_ref="e4"
            )


if __name__ == "__main__":
    unittest.main()
