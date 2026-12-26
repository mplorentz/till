"""The skill text encodes the three retry rules verbatim (acceptance criterion 2).

The rules are the safety-critical part of this plugin: US-3 (never auto-retry an
ambiguous payment), US-4 (a pre-submit failure is recoverable, offer a restart),
US-5 (a declined payment is a hard stop). They are asserted against the shipped
``skill.md`` and against the text the plugin hands the host, so the file and the
registration cannot drift apart.
"""

from __future__ import annotations

import unittest

import plugin

#: The phrases that must appear verbatim, per docs/SPEC.md US-3/4/5 and the
#: converged design in bead till-wmb.
REQUIRED_PHRASES = (
    # US-3 — the user must be told the money may have moved.
    "the payment may have gone through — please check your\nstatement / the merchant before we try again.",
    "NEVER auto-retry.",
    # US-4 — a pre-submit stop is restartable from the event page.
    "`approval_timeout` / `aborted_before_submit` — nothing was submitted",
    "Offer to restart the\ncheckout from the event page",
    # US-5 — a decline is final until the user says otherwise.
    "`declined` — hard stop",
    "Do not retry without an explicit new instruction from the\nuser.",
)


def normalize(text: str) -> str:
    """Collapse wrapped lines so a phrase match does not depend on line width."""
    return " ".join(text.split())


class SkillTextTest(unittest.TestCase):
    def setUp(self) -> None:
        self.text = normalize(plugin.SKILL_TEXT)

    def test_skill_encodes_three_retry_rules_verbatim(self) -> None:
        missing = [
            phrase
            for phrase in REQUIRED_PHRASES
            if normalize(phrase) not in self.text
        ]
        self.assertEqual(missing, [], f"skill.md is missing {missing}")

    def test_skill_text_is_the_shipped_file(self) -> None:
        self.assertEqual(plugin.SKILL_TEXT, plugin.SKILL_PATH.read_text(encoding="utf-8"))

    def test_skill_forbids_sleeping_polls_and_field_values(self) -> None:
        self.assertIn("not *sleep*", self.text)
        self.assertIn("never pass a value into", self.text.lower())

    def test_skill_pauses_tab_churn_while_payment_is_open(self) -> None:
        # Spike finding D: the payment tab lives in the agent's tab group;
        # the browser recycles oldest tabs per group when the limit is hit.
        self.assertIn("leave the browser alone", self.text)
        self.assertIn("payment is open", self.text)

    def test_skill_forbids_aria_snapshots_after_request_payment(self) -> None:
        # ADR 0010 (second amendment): a progressive provider renders the
        # formatted card number back into the accessibility tree as static
        # text, so a post-fill snapshot would put a card value into the agent's
        # context. The pause-tab-churn rule bans churn, not reads — this rule
        # bans the read.
        self.assertIn("Never take an aria snapshot", self.text)
        self.assertIn("after calling `request_payment`", self.text)
        self.assertIn("Snapshot once, before `request_payment`", self.text)
        # The pre-request snapshot stays legal — it is how iframe refs are found.
        self.assertIn("Take your aria snapshot immediately before calling", self.text)

    def test_skill_has_the_tab_not_found_recovery_rule(self) -> None:
        # ADR 0012: the broker rejects a payment whose tab is already gone with
        # a 400 before storing anything. The agent has to know that this is a
        # dead tab (not a transient error) and how to recover: re-snapshot,
        # re-drive the checkout, ask again under a NEW idempotency key — while
        # the abandoned payment just times out harmlessly.
        self.assertIn("tab not found", self.text)
        self.assertIn("re-drive the checkout", self.text)
        self.assertIn("before storing anything", self.text)
        self.assertIn("no payment was created", self.text)
        self.assertIn("Re-snapshot", self.text)
        self.assertIn("drive a fresh tab to the checkout-confirm", self.text)
        self.assertIn("new** `idempotency_key`", self.text)
        self.assertIn("stays `pending_approval`", self.text)
        self.assertIn("`approval_timeout`, which is harmless", self.text)


if __name__ == "__main__":
    unittest.main()
