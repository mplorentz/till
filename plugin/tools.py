"""The three tools the plugin registers (spec §5), bound to one broker client.

Tool names and argument lists are fixed by the converged design and the spec:

* ``request_payment(cart, tab_id, fields, submit_selector, idempotency_key)
  -> payment_id``
* ``wait_for_payment(payment_id, timeout_seconds) -> status``
* ``get_payment(payment_id) -> status``

# Security boundary

``request_payment`` has no card parameter and never will (spec §5). ``fields``
names *where* a value goes — a CSS selector plus a ``field_kind`` — never
*what* the value is: the broker resolves card values from its vault at fill
time and only after a human approval (spec §7; AGENTS.md rules 6–7). Anything
that looks like an attempt to smuggle a value through ``fields`` is rejected
here rather than forwarded, so the plugin cannot become a fill channel even by
mistake.
"""

from __future__ import annotations

from typing import Any, Mapping, Sequence

from .client import (
    BrokerClient,
    BrokerUnavailableError,
)

#: The only ``field_kind`` values the broker accepts — the wire names of
#: ``FieldKind`` in ``crates/broker/src/payment.rs`` (spec §5).
CARD_FIELD_KINDS: tuple[str, ...] = (
    "card_number",
    "expiry",
    "cvv",
    "cardholder_name",
    "billing_postcode",
)

#: A ``fields[]`` entry may carry *only* these keys (plus ``field_kind``).
#: ``selector`` addresses a main-frame input; ``ref`` addresses one inside a
#: provider iframe (ADR 0010). A ``value`` key is the thing this plugin must
#: never send (AGENTS.md rule 6).
_FIELD_KEYS = frozenset({"selector", "ref", "field_kind"})

#: ``CartItem`` keys (``crates/broker/src/payment.rs``).
_CART_ITEM_KEYS = frozenset({"name", "quantity", "unit_price"})

#: ``Cart`` keys that must be present (``crates/broker/src/payment.rs``).
_CART_REQUIRED_KEYS = ("merchant_origin", "items", "total", "currency")

#: Default long-poll budget handed to the broker when the agent names none.
#: Short enough to keep the agent's turn responsive, and the agent re-invokes
#: rather than sleeping (D7, ADR 0004).
DEFAULT_WAIT_SECONDS = 60


class ToolInputError(Exception):
    """A tool was called with arguments the broker would not accept.

    Raised before any request is sent, so a rejected call never reaches the
    broker. The message is safe to show: it quotes the caller's own argument
    *names*, never anything resolved from the card vault (which the plugin
    cannot see).
    """


def build_new_payment(
    *,
    cart: Mapping[str, Any],
    tab_id: str,
    fields: Sequence[Mapping[str, Any]],
    submit_selector: str | None = None,
    idempotency_key: str | None = None,
    submit_ref: str | None = None,
) -> dict[str, Any]:
    """Assemble the ``POST /payments`` body (``NewPayment``, spec §5).

    The result has exactly the broker's five keys — ``idempotency_key``,
    ``tab_id``, ``cart``, ``fields`` — plus ``submit`` as one nested
    ``{"selector": ...}`` / ``{"ref": ...}`` address (the broker's Either)
    when the pay button lives inside a provider iframe (ADR 0010). Every
    ``fields`` entry carries only ``field_kind`` and exactly one of ``selector``
    or ``ref``.

    # Errors

    Raises [`ToolInputError`] for a missing/blank argument, an unknown
    ``field_kind``, a ``fields`` entry that carries anything besides a
    selector/ref and a kind, or a submit button addressed zero or two ways.
    """
    idempotency_key = _require_text("idempotency_key", idempotency_key)
    tab_id = _require_text("tab_id", tab_id)

    has_selector = submit_selector not in (None, "")
    has_ref = submit_ref not in (None, "")
    if has_selector == has_ref:
        raise ToolInputError(
            "`request_payment` needs exactly one of `submit_selector` or `submit_ref`"
        )

    body: dict[str, Any] = {
        "idempotency_key": idempotency_key,
        "tab_id": tab_id,
        "cart": _normalize_cart(cart),
        "fields": _normalize_fields(fields),
    }
    # Wire form: one nested one-key object, {"submit": {"selector": ...}} or
    # {"submit": {"ref": ...}} — the broker's Either (review, PR #11).
    if has_selector:
        body["submit"] = {"selector": _require_text("submit_selector", submit_selector)}
    else:
        body["submit"] = {"ref": _require_text("submit_ref", submit_ref)}
    return body


def _require_text(name: str, value: Any) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ToolInputError(f"`{name}` must be a non-empty string")
    return value.strip()


def _normalize_cart(cart: Any) -> dict[str, Any]:
    """Keep only the cart keys the broker's ``Cart`` defines."""
    if not isinstance(cart, Mapping):
        raise ToolInputError(
            "`cart` must be an object: {merchant_origin, items[], total, currency}"
        )
    missing = [key for key in _CART_REQUIRED_KEYS if key not in cart]
    if missing:
        raise ToolInputError(f"`cart` is missing {missing}")
    extra = sorted(set(cart) - set(_CART_REQUIRED_KEYS))
    if extra:
        raise ToolInputError(f"`cart` carries unknown keys {extra}")

    items = cart["items"]
    if not isinstance(items, Sequence) or isinstance(items, (str, bytes)):
        raise ToolInputError("`cart.items` must be a list")
    if not items:
        raise ToolInputError("`cart.items` must not be empty")

    normalized_items = []
    for index, item in enumerate(items):
        if not isinstance(item, Mapping):
            raise ToolInputError(f"`cart.items[{index}]` must be an object")
        extra_item = sorted(set(item) - _CART_ITEM_KEYS)
        if extra_item:
            raise ToolInputError(f"`cart.items[{index}]` carries unknown keys {extra_item}")
        normalized_items.append(
            {
                key: item[key]
                for key in ("name", "quantity", "unit_price")
                if item.get(key) is not None
            }
        )

    return {
        "merchant_origin": _require_text("cart.merchant_origin", cart["merchant_origin"]),
        "items": normalized_items,
        "total": _require_text("cart.total", cart["total"]),
        "currency": _require_text("cart.currency", cart["currency"]),
    }


def _normalize_fields(fields: Any) -> list[dict[str, str]]:
    """Validate ``fields`` as selector-or-ref/kind triples, and nothing else.

    Each entry addresses one input exactly once: a main-frame CSS ``selector``,
    or a Camofox ``ref`` copied from the agent's aria snapshot (`e1` in
    ``textbox "Card number" [e1]``) when the field lives inside a
    cross-origin payment-provider iframe (ADR 0010). A ``value`` key is the
    thing this plugin must never send (AGENTS.md rule 6).
    """
    if not isinstance(fields, Sequence) or isinstance(fields, (str, bytes)):
        raise ToolInputError(
            "`fields` must be a list of {selector | ref, field_kind} objects"
        )
    if not fields:
        raise ToolInputError("`fields` must not be empty")

    normalized: list[dict[str, str]] = []
    for index, spec in enumerate(fields):
        if not isinstance(spec, Mapping):
            raise ToolInputError(
                f"`fields[{index}]` must be an object with `field_kind` and "
                "exactly one of `selector` or `ref`"
            )
        extra = sorted(set(spec) - _FIELD_KEYS)
        if extra:
            raise ToolInputError(
                f"`fields[{index}]` carries {extra}; the plugin sends selectors and "
                "refs only — the broker supplies the value (spec §5, §7)"
            )
        kind = spec.get("field_kind")
        if kind not in CARD_FIELD_KINDS:
            raise ToolInputError(
                f"`fields[{index}].field_kind` must be one of {list(CARD_FIELD_KINDS)}"
            )
        entry: dict[str, str] = {"field_kind": kind}
        has_selector = spec.get("selector") not in (None, "")
        has_ref = spec.get("ref") not in (None, "")
        if has_selector == has_ref:
            raise ToolInputError(
                f"`fields[{index}]` needs exactly one of `selector` or `ref`"
            )
        if has_selector:
            entry["selector"] = _require_text(
                f"fields[{index}].selector", spec.get("selector")
            )
        else:
            entry["ref"] = _require_text(f"fields[{index}].ref", spec.get("ref"))
        normalized.append(entry)
    return normalized


class PaymentTools:
    """The three tools, bound to one authenticated [`BrokerClient`]."""

    def __init__(self, client: BrokerClient) -> None:
        self._client = client

    @classmethod
    def from_env(cls) -> "PaymentTools":
        """Build the tools from the plugin environment (see [`BrokerClient.from_env`])."""
        return cls(BrokerClient.from_env())

    def request_payment(
        self,
        cart: Mapping[str, Any],
        tab_id: str,
        fields: Sequence[Mapping[str, Any]],
        submit_selector: str | None = None,
        idempotency_key: str | None = None,
        submit_ref: str | None = None,
    ) -> str:
        """Ask the broker for a payment and return its ``payment_id``.

        Returns synchronously: the broker captures a screenshot and posts the
        approval request to the human as soon as it has the cart (US-1, US-6).
        The payment is not submitted until a human clicks Approve (spec §7).

        The pay button is addressed by ``submit_selector`` (main frame) or by
        ``submit_ref`` (inside a provider iframe) — exactly one.
        """
        body = build_new_payment(
            cart=cart,
            tab_id=tab_id,
            fields=fields,
            submit_selector=submit_selector,
            submit_ref=submit_ref,
            idempotency_key=idempotency_key,
        )
        created = self._client.create_payment(body)
        payment_id = created.get("payment_id")
        if not isinstance(payment_id, str) or not payment_id:
            raise BrokerUnavailableError("the broker's reply carried no payment id")
        return payment_id

    def wait_for_payment(
        self, payment_id: str, timeout_seconds: int = DEFAULT_WAIT_SECONDS
    ) -> dict[str, Any]:
        """Long-poll once for the payment's status (US-2).

        Returns the broker's status view — ``state`` is the status, and the
        terminal values are ``succeeded``, ``failed_no_charge``, ``ambiguous``,
        ``declined``, ``approval_timeout`` and ``aborted_before_submit``. A
        non-terminal ``state`` means "re-invoke this tool", not "sleep".
        """
        return self._client.wait_payment(
            _require_text("payment_id", payment_id), timeout_seconds
        )

    def get_payment(self, payment_id: str) -> dict[str, Any]:
        """Read the status without blocking — the restart-recovery path (D11)."""
        return self._client.get_payment(_require_text("payment_id", payment_id))


#: One entry per registered tool, in the order they are registered. ``handler``
#: is the same-named method on [`PaymentTools`]; the descriptions are what the
#: agent sees, so the retry rules live in ``skill.md`` rather than here.
TOOL_SPECS: tuple[dict[str, Any], ...] = (
    {
        "name": "request_payment",
        "description": (
            "Ask the till broker to pay for a cart the agent has driven to the "
            "checkout-confirm screen. Returns a payment_id synchronously. A human "
            "approves or declines in Discord, so nothing is filled or submitted "
            "yet. Supply field selectors (or refs from your aria snapshot for "
            "fields inside a payment-provider iframe) — never card values; the broker "
            "supplies them after approval."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "cart": {
                    "type": "object",
                    "description": "Cart summary shown to the human alongside a screenshot.",
                    "properties": {
                        "merchant_origin": {"type": "string"},
                        "items": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": {"type": "string"},
                                    "quantity": {"type": "integer", "minimum": 1},
                                    "unit_price": {"type": "string"},
                                },
                                "required": ["name"],
                                "additionalProperties": False,
                            },
                        },
                        "total": {"type": "string"},
                        "currency": {"type": "string"},
                    },
                    "required": ["merchant_origin", "items", "total", "currency"],
                    "additionalProperties": False,
                },
                "tab_id": {
                    "type": "string",
                    "description": "The Camofox tab on the checkout-confirm screen.",
                },
                "fields": {
                    "type": "array",
                    "description": (
                        "Where each card value goes. Each entry is a selector "
                        "(main frame) or a ref from your aria snapshot (inside a "
                        "payment-provider iframe) — exactly one, never a value."
                    ),
                    "items": {
                        "type": "object",
                        "properties": {
                            "selector": {
                                "type": "string",
                                "description": "CSS selector in the main frame.",
                            },
                            "ref": {
                                "type": "string",
                                "description": (
                                    "Camofox ref from the aria snapshot, e.g. 'e1' "
                                    "for `textbox \"Card number\" [e1]`. Use this "
                                    "when the field is inside a provider iframe."
                                ),
                            },
                            "field_kind": {
                                "type": "string",
                                "enum": list(CARD_FIELD_KINDS),
                            },
                        },
                        "required": ["field_kind"],
                        "additionalProperties": False,
                    },
                },
                "submit_selector": {
                    "type": "string",
                    "description": (
                        "The final pay button in the main frame. Clicked exactly "
                        "once. Supply either this or submit_ref."
                    ),
                },
                "submit_ref": {
                    "type": "string",
                    "description": (
                        "The final pay button as a Camofox ref, when it lives "
                        "inside the payment-provider iframe. Supply either this "
                        "or submit_selector."
                    ),
                },
                "idempotency_key": {
                    "type": "string",
                    "description": (
                        "Agent-generated key that dedupes this call. It does not "
                        "protect against merchant-side duplicate charges."
                    ),
                },
            },
            "required": [
                "cart",
                "tab_id",
                "fields",
                "idempotency_key",
            ],
            "additionalProperties": False,
        },
    },
    {
        "name": "wait_for_payment",
        "description": (
            "Long-poll the broker for a payment's status. Returns when the state "
            "changes or timeout_seconds elapses; a non-terminal state means "
            "re-invoke this tool. Do not sleep between calls."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "payment_id": {"type": "string"},
                "timeout_seconds": {
                    "type": "integer",
                    "minimum": 0,
                    "default": DEFAULT_WAIT_SECONDS,
                    "description": "How long the broker may hold this poll, in seconds.",
                },
            },
            "required": ["payment_id"],
            "additionalProperties": False,
        },
    },
    {
        "name": "get_payment",
        "description": (
            "Read a payment's status immediately, without waiting. Use this after "
            "a restart when you still hold a payment_id."
        ),
        "parameters": {
            "type": "object",
            "properties": {"payment_id": {"type": "string"}},
            "required": ["payment_id"],
            "additionalProperties": False,
        },
    },
)
