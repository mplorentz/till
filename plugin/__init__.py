"""Hermes plugin: the till payment broker's three agent tools (spec §5).

The plugin is a thin authenticated HTTP client. It supplies selectors and a
cart summary; the broker owns all payment state and all card values, so nothing
this plugin sends, receives or prints can contain a card number, expiry or CVV
(AGENTS.md rule 6, spec §7).

Hermes plugins are a directory with ``plugin.yaml`` (``provides_tools``) plus
this module exposing ``register(ctx)``; tools register through
``PluginContext.register_tool()``.

Configuration is read from the plugin environment at registration time:

============================  ==========================================
``TILL_BROKER_URL``           Base URL of the broker, e.g. ``http://till:8080``.
``TILL_AGENT_API_KEY``        This agent's broker API key (ADR 0006).
============================  ==========================================

Both are required and there is no default for either: an unset value is a loud
registration failure, never a silently anonymous client (fail closed, ADR 0006).
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

from .client import (
    BrokerAuthError,
    BrokerClient,
    BrokerConfigError,
    BrokerError,
    BrokerUnavailableError,
    PaymentNotFoundError,
)
from .tools import (
    CARD_FIELD_KINDS,
    DEFAULT_WAIT_SECONDS,
    TOOL_SPECS,
    PaymentTools,
    ToolInputError,
    build_new_payment,
)

__all__ = [
    "register",
    "SKILL_TEXT",
    "TOOL_SPECS",
    "BrokerClient",
    "BrokerAuthError",
    "BrokerConfigError",
    "BrokerError",
    "BrokerUnavailableError",
    "CARD_FIELD_KINDS",
    "DEFAULT_WAIT_SECONDS",
    "PaymentNotFoundError",
    "PaymentTools",
    "ToolInputError",
    "build_new_payment",
]

#: This plugin's directory, and the canonical skill text inside it.
PLUGIN_DIR = Path(__file__).resolve().parent
SKILL_PATH = PLUGIN_DIR / "skill.md"

#: The skill text the agent must follow, loaded once from ``skill.md``. It
#: carries the US-3/US-4/US-5 retry rules verbatim; keeping them in one file
#: means the file, ``plugin.yaml`` and the registration can never disagree.
SKILL_TEXT = SKILL_PATH.read_text(encoding="utf-8")


def register(ctx: Any) -> None:
    """Register the three payment tools and the skill text with Hermes.

    Called once by the host. Raises [`BrokerConfigError`] when the plugin
    environment is incomplete, so a misconfigured plugin fails at load instead
    of sending unauthenticated traffic later.
    """
    client = BrokerClient.from_env()
    tools = PaymentTools(client)

    for spec in TOOL_SPECS:
        ctx.register_tool(
            name=spec["name"],
            description=spec["description"],
            parameters=spec["parameters"],
            handler=getattr(tools, spec["name"]),
        )

    _attach_skill_text(ctx)


def _attach_skill_text(ctx: Any) -> None:
    """Hand the skill text to the host, when it accepts plugin instructions.

    Best-effort by design: ``plugin.yaml`` already points at ``skill.md``, and a
    host that reads the manifest instead of the context loses nothing. A host
    that supports instructions gets them without a second copy of the text.
    """
    attach = getattr(ctx, "register_instructions", None)
    if callable(attach):
        attach(SKILL_TEXT)
