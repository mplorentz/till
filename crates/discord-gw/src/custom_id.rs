//! The `custom_id` grammar: how a click says which payment it is about
//! (spec §6, ADR 0003, ADR 0006).
//!
//! A button carries data, never policy: the id names a payment (and, for the
//! per-card Approve buttons, the card the human picked), and the *broker* — via
//! the engine — decides whether that click may do anything. That is what makes
//! a button in a month-old message inert instead of dangerous: the row's state
//! is the authority (ADR 0001, ADR 0003).
//!
//! # Grammar
//!
//! ```text
//! till:approve:<payment_id>            single-card Approve (engine auto-selects)
//! till:approve:<payment_id>:<card_id>  per-card Approve (the human chose)
//! till:decline:<payment_id>
//! till:result:<payment_id>:<outcome>   outcome classification (spec §6)
//! till:order:<payment_id>              the order-reference modal's id
//! ```
//!
//! `<outcome>` is one of `succeeded`, `failed_no_charge`, `ambiguous`. Discord
//! caps a `custom_id` at 100 characters; the longest form above is
//! `13 + 36 + 1 + 36 = 86`, so the cap holds by construction and
//! [`ComponentAction::encode`] asserts it in debug builds.

use broker::{CardId, OutcomeKind, PaymentId};

/// The namespace every id this crate mints starts with.
pub const PREFIX: &str = "till";

/// Discord's limit on a component `custom_id`.
pub const MAX_CUSTOM_ID_LEN: usize = 100;

/// What one component interaction asks the broker to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentAction {
    /// The human authorized this payment, optionally naming the card to pay
    /// with (ADR 0007).
    Approve {
        /// Which payment.
        payment_id: PaymentId,
        /// The chosen card, when the message offered more than one.
        card_id: Option<CardId>,
    },
    /// The human refused this payment (US-8).
    Decline {
        /// Which payment.
        payment_id: PaymentId,
    },
    /// The human classified the post-submit result (US-10, US-11).
    Outcome {
        /// Which payment.
        payment_id: PaymentId,
        /// Which of the three buttons.
        kind: OutcomeKind,
    },
    /// The modal asking for an optional order reference. Not a component, but
    /// it travels in the same grammar so one parser covers both.
    OrderReference {
        /// Which payment.
        payment_id: PaymentId,
    },
}

impl ComponentAction {
    /// The `custom_id` string for this action.
    #[must_use]
    pub fn encode(self) -> String {
        let encoded = match self {
            Self::Approve {
                payment_id,
                card_id: None,
            } => format!("{PREFIX}:approve:{payment_id}"),
            Self::Approve {
                payment_id,
                card_id: Some(card_id),
            } => format!("{PREFIX}:approve:{payment_id}:{card_id}"),
            Self::Decline { payment_id } => format!("{PREFIX}:decline:{payment_id}"),
            Self::Outcome { payment_id, kind } => {
                format!("{PREFIX}:result:{payment_id}:{}", outcome_token(kind))
            }
            Self::OrderReference { payment_id } => format!("{PREFIX}:order:{payment_id}"),
        };
        debug_assert!(
            encoded.len() <= MAX_CUSTOM_ID_LEN,
            "custom_id exceeds Discord's limit: {encoded}"
        );
        encoded
    }
}

/// Parse a `custom_id` back into an action.
///
/// Returns `None` for anything this crate did not mint: a foreign id is
/// ignored, never guessed at (ADR 0003: the handler is a state-machine
/// dispatch, not a command parser).
#[must_use]
pub fn parse(custom_id: &str) -> Option<ComponentAction> {
    if custom_id.len() > MAX_CUSTOM_ID_LEN {
        return None;
    }
    let mut parts = custom_id.split(':');
    if parts.next()? != PREFIX {
        return None;
    }
    let verb = parts.next()?;
    let payment_id: PaymentId = parts.next()?.parse().ok()?;

    match verb {
        "approve" => {
            let card_id = match parts.next() {
                Some(raw) => Some(raw.parse::<CardId>().ok()?),
                None => None,
            };
            no_more(parts)?;
            Some(ComponentAction::Approve {
                payment_id,
                card_id,
            })
        }
        "decline" => {
            no_more(parts)?;
            Some(ComponentAction::Decline { payment_id })
        }
        "result" => {
            let kind = outcome_from_token(parts.next()?)?;
            no_more(parts)?;
            Some(ComponentAction::Outcome { payment_id, kind })
        }
        "order" => {
            no_more(parts)?;
            Some(ComponentAction::OrderReference { payment_id })
        }
        _ => None,
    }
}

/// The modal id for a payment's order-reference prompt.
#[must_use]
pub fn order_modal_id(payment_id: PaymentId) -> String {
    ComponentAction::OrderReference { payment_id }.encode()
}

/// Reject a trailing segment: a longer id is not one of ours.
fn no_more<'a>(mut parts: impl Iterator<Item = &'a str>) -> Option<()> {
    match parts.next() {
        None => Some(()),
        Some(_) => None,
    }
}

fn outcome_token(kind: OutcomeKind) -> &'static str {
    match kind {
        OutcomeKind::Succeeded => "succeeded",
        OutcomeKind::FailedNoCharge => "failed_no_charge",
        OutcomeKind::Ambiguous => "ambiguous",
    }
}

fn outcome_from_token(token: &str) -> Option<OutcomeKind> {
    Some(match token {
        "succeeded" => OutcomeKind::Succeeded,
        "failed_no_charge" => OutcomeKind::FailedNoCharge,
        "ambiguous" => OutcomeKind::Ambiguous,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use broker::{CardId, OutcomeKind, PaymentId};

    use super::{ComponentAction, MAX_CUSTOM_ID_LEN, order_modal_id, parse};

    #[test]
    fn custom_id_round_trips_every_action() {
        let payment_id = PaymentId::new();
        let card_id = CardId::new();
        let actions = [
            ComponentAction::Approve {
                payment_id,
                card_id: None,
            },
            ComponentAction::Approve {
                payment_id,
                card_id: Some(card_id),
            },
            ComponentAction::Decline { payment_id },
            ComponentAction::Outcome {
                payment_id,
                kind: OutcomeKind::Succeeded,
            },
            ComponentAction::Outcome {
                payment_id,
                kind: OutcomeKind::FailedNoCharge,
            },
            ComponentAction::Outcome {
                payment_id,
                kind: OutcomeKind::Ambiguous,
            },
            ComponentAction::OrderReference { payment_id },
        ];
        for action in actions {
            let encoded = action.encode();
            assert!(
                encoded.len() <= MAX_CUSTOM_ID_LEN,
                "custom_id must fit Discord's limit: {encoded}"
            );
            assert_eq!(parse(&encoded), Some(action), "round trip: {encoded}");
        }
    }

    #[test]
    fn custom_id_rejects_foreign_and_truncated() {
        let payment_id = PaymentId::new();
        let valid = ComponentAction::Decline { payment_id }.encode();

        assert_eq!(parse("something:decline:abc"), None, "foreign namespace");
        assert_eq!(parse("till:decline"), None, "no payment id");
        assert_eq!(
            parse(&format!("till:decline:{}", payment_id)),
            Some(ComponentAction::Decline { payment_id })
        );
        assert_eq!(
            parse(&format!("{valid}:extra")),
            None,
            "a trailing segment is not one of ours"
        );
        assert_eq!(
            parse(&format!("till:result:{payment_id}:not-an-outcome")),
            None,
            "an unknown outcome must not become a guessable action"
        );
        assert_eq!(
            parse(&format!("till:approve:{payment_id}:not-a-card")),
            None,
            "an unparseable card id is not silently dropped"
        );
        assert_eq!(parse(&"x".repeat(MAX_CUSTOM_ID_LEN + 1)), None);
    }

    #[test]
    fn modal_id_is_the_order_action() {
        let payment_id = PaymentId::new();
        assert_eq!(
            parse(&order_modal_id(payment_id)),
            Some(ComponentAction::OrderReference { payment_id })
        );
    }
}
