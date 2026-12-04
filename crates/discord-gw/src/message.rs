//! The two messages the human sees (spec §6, US-6, US-10).
//!
//! Both are pure builders: they turn a port request into a serenity
//! [`CreateMessage`] and touch nothing else. The screenshot is *not* attached
//! here — it arrives from the artifact store as [`crate::api::Artifact`] — which
//! keeps "what the message says" testable without Discord, a browser or a file
//! (ADR 0009).
//!
//! # Card data
//!
//! Nothing in either message may carry a card value (AGENTS.md rule 1, US-14).
//! The only card-shaped text is [`CardSummary`]'s pet name and last four, which
//! is PCI-permissible display data and is what lets the human confirm or pick
//! the card (ADR 0007).

use broker::{ApprovalRequest, CardSummary, Cart, ResultReviewRequest};
use serenity::all::{ButtonStyle, CreateActionRow, CreateButton, CreateEmbed, CreateMessage};

use crate::custom_id::{ComponentAction, order_modal_id};

/// Discord allows at most five buttons in one action row.
const BUTTONS_PER_ROW: usize = 5;

/// Discord's cap on a single embed field value.
const FIELD_VALUE_LIMIT: usize = 1024;

/// The approval message: cart, hold expiry, card listing, buttons (US-6).
pub fn approval_message(request: &ApprovalRequest<'_>) -> CreateMessage {
    let payment_id = request.payment_id;
    let mut embed = cart_embed(request.cart)
        .title("Approve this payment?")
        .field(
            "Hold expires",
            format!(
                "<t:{}:R> — nothing is charged unless you approve",
                request.approval_deadline
            ),
            false,
        )
        .field("Cards", card_listing(request.cards), false)
        .field("Payment", format!("`{payment_id}`"), false);

    // The screenshot is attached by the caller; naming it here is what tells
    // the human what they are looking at.
    embed = embed.footer(serenity::all::CreateEmbedFooter::new(
        "Check the total and the page above before approving.",
    ));

    let mut buttons = approve_buttons(request);
    buttons.push(
        CreateButton::new(ComponentAction::Decline { payment_id }.encode())
            .label("Decline")
            .style(ButtonStyle::Danger),
    );

    CreateMessage::new()
        .content("A payment is waiting for your approval.")
        .embed(embed)
        .components(rows(buttons))
}

/// The result-review message: masked post-submit screenshot and the three
/// outcome buttons (US-10, US-11).
pub fn result_review_message(request: &ResultReviewRequest<'_>) -> CreateMessage {
    let payment_id = request.payment_id;
    let embed = cart_embed(request.cart)
        .title("What happened with this payment?")
        .description(
            "The payment was submitted. Classify the result from the page above — \
             this is not a second approval.",
        )
        .field("Payment", format!("`{payment_id}`"), false);

    let buttons = vec![
        CreateButton::new(
            ComponentAction::Outcome {
                payment_id,
                kind: broker::OutcomeKind::Succeeded,
            }
            .encode(),
        )
        .label("Order confirmed")
        .style(ButtonStyle::Success),
        CreateButton::new(
            ComponentAction::Outcome {
                payment_id,
                kind: broker::OutcomeKind::FailedNoCharge,
            }
            .encode(),
        )
        .label("Failed — no order/charge")
        .style(ButtonStyle::Secondary),
        CreateButton::new(
            ComponentAction::Outcome {
                payment_id,
                kind: broker::OutcomeKind::Ambiguous,
            }
            .encode(),
        )
        .label("Outcome unclear")
        .style(ButtonStyle::Secondary),
    ];

    CreateMessage::new()
        .content("Payment submitted — please classify the result.")
        .embed(embed)
        .components(rows(buttons))
}

/// The order-reference modal (opened by "Order confirmed").
pub fn order_modal(payment_id: broker::PaymentId) -> serenity::all::CreateModal {
    serenity::all::CreateModal::new(order_modal_id(payment_id), "Order reference").components(vec![
        serenity::all::CreateActionRow::InputText(
            serenity::all::CreateInputText::new(
                serenity::all::InputTextStyle::Short,
                "Order reference (optional)",
                ORDER_REFERENCE_INPUT,
            )
            .required(false)
            .max_length(u16::try_from(broker::OrderReference::MAX_LEN).unwrap_or(64)),
        ),
    ])
}

/// The `custom_id` of the modal's single text input.
pub const ORDER_REFERENCE_INPUT: &str = "order_reference";

/// The cart summary both messages carry: merchant, items, total.
fn cart_embed(cart: &Cart) -> CreateEmbed {
    let items = if cart.items.is_empty() {
        "—".to_string()
    } else {
        cart.items
            .iter()
            .map(|item| {
                let quantity = item.quantity.map(|q| format!(" ×{q}")).unwrap_or_default();
                match &item.unit_price {
                    Some(price) => format!("{}{quantity} — {price}", item.name),
                    None => format!("{}{quantity}", item.name),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    CreateEmbed::new()
        .field("Merchant", truncate(&cart.merchant_origin), true)
        .field(
            "Total",
            truncate(&format!("{} {}", cart.total, cart.currency)),
            true,
        )
        .field("Items", truncate(&items), false)
}

/// One Approve button per card when several are registered, otherwise a single
/// Approve the engine auto-selects (spec §6, ADR 0007).
fn approve_buttons(request: &ApprovalRequest<'_>) -> Vec<CreateButton> {
    let payment_id = request.payment_id;
    match request.cards {
        [] => vec![
            CreateButton::new(
                ComponentAction::Approve {
                    payment_id,
                    card_id: None,
                }
                .encode(),
            )
            .label("Approve")
            .style(ButtonStyle::Success),
        ],
        [only] => vec![
            CreateButton::new(
                ComponentAction::Approve {
                    payment_id,
                    card_id: None,
                }
                .encode(),
            )
            .label(format!("Approve {}", card_label(only)))
            .style(ButtonStyle::Success),
        ],
        many => many
            .iter()
            .take(BUTTONS_PER_ROW * 4)
            .map(|card| {
                CreateButton::new(
                    ComponentAction::Approve {
                        payment_id,
                        card_id: Some(card.card_id),
                    }
                    .encode(),
                )
                .label(format!("Approve {}", card_label(card)))
                .style(ButtonStyle::Success)
            })
            .collect(),
    }
}

/// Pet name + last four: display data, never a card value (ADR 0007).
fn card_label(card: &CardSummary) -> String {
    format!("{} (•••• {})", card.pet_name, card.last4)
}

/// The card listing, or the truthful reason there is nothing to approve.
fn card_listing(cards: &[CardSummary]) -> String {
    if cards.is_empty() {
        return "No card is registered — `till-card add` first. Nothing can be filled.".to_string();
    }
    cards
        .iter()
        .map(|card| format!("• {}", card_label(card)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Chunk buttons into action rows, respecting Discord's five-per-row limit.
fn rows(buttons: Vec<CreateButton>) -> Vec<CreateActionRow> {
    buttons
        .chunks(BUTTONS_PER_ROW)
        .map(|chunk| CreateActionRow::Buttons(chunk.to_vec()))
        .collect()
}

/// Cap agent-supplied text at Discord's field limit so a malformed cart cannot
/// make the approval message unsendable.
fn truncate(value: &str) -> String {
    if value.chars().count() <= FIELD_VALUE_LIMIT {
        return value.to_string();
    }
    value
        .chars()
        .take(FIELD_VALUE_LIMIT - 1)
        .collect::<String>()
        + "…"
}
