//! What a click may do (spec §6, US-9; ADR 0001, ADR 0003, ADR 0006).
//!
//! [`dispatch`] is the whole policy in one pure function: allowlist first, then
//! the state machine, then a [`ResponsePlan`]. The serenity glue at the bottom
//! does nothing but turn that plan into an API call, so every security-relevant
//! decision is testable without a Discord connection — and there is exactly one
//! place where "may this click do anything?" is answered.
//!
//! # The four answers
//!
//! * **denied** — the clicker is not on the allowlist. Nothing is read, nothing
//!   is written.
//! * **expired** — the engine said [`DecisionResult::Expired`]: the payment is
//!   terminal, or the hold elapsed. Nothing is filled or submitted (US-9).
//! * **refused** — the engine said [`DecisionResult::Refused`]: the click could
//!   not name a usable card. Distinct from expired because the human is told
//!   the truth (ADR 0007).
//! * **applied** — the transition was committed; the engine owns what happens
//!   next.
//!
//! Staleness is decided by *state*, never by message age: a month-old button is
//! inert because the row is terminal, which is why the handler must always ask
//! the engine rather than trust the message (ADR 0003).

use std::sync::Arc;

use broker::{DecisionResult, OrderReference, Outcome, OutcomeKind, PaymentEngine, PaymentId};
use serenity::all::{Context, EventHandler, Interaction, ModalInteraction};

use crate::api::{DiscordApi, InteractionRef};
use crate::config::DiscordConfig;
use crate::custom_id::{ComponentAction, parse};
use crate::message::ORDER_REFERENCE_INPUT;

/// The clicker is not an approver (spec §6, ADR 0003).
pub const DENIED: &str = "You are not an approver for this broker.";
/// The payment is terminal or the hold elapsed: nothing was filled or submitted
/// (US-9).
pub const EXPIRED: &str = "This request has expired — nothing was filled or submitted.";
/// The click could not name a usable card (ADR 0007).
pub const REFUSED: &str = "No usable card: none is registered, or the one you named is gone. \
                           Nothing was filled or submitted.";
/// Approve was applied; the fill is running.
pub const APPROVED: &str = "Approved. The broker is filling and submitting this payment now.";
/// Decline was applied.
pub const DECLINED: &str = "Declined. Nothing was filled or submitted.";
/// An outcome was recorded.
pub const RECORDED: &str = "Outcome recorded. Thank you.";
/// A `succeeded` outcome was recorded with the human's reference.
pub const ORDER_RECORDED: &str = "Recorded as order confirmed.";
/// The typed reference is not usable; the payment is still awaiting review.
pub const ORDER_INVALID: &str = "That order reference is not usable (letters, digits, dot, \
                                 underscore or dash, up to 64 characters). The payment is still \
                                 awaiting review.";

/// One component click, as the handler sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Click {
    /// The Discord user who clicked.
    pub user_id: u64,
    /// The component's `custom_id`.
    pub custom_id: String,
}

impl Click {
    /// Build a click from the two fields Discord hands us.
    #[must_use]
    pub fn new(user_id: u64, custom_id: impl Into<String>) -> Self {
        Self {
            user_id,
            custom_id: custom_id.into(),
        }
    }
}

/// What the gateway should answer with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsePlan {
    /// Reply ephemerally with this text.
    Ephemeral(&'static str),
    /// Open the order-reference modal for this payment.
    OpenOrderModal(PaymentId),
    /// Nothing to say: a foreign `custom_id`, or a click we must not answer.
    Ignore,
}

/// Everything a click needs: the engine (the authority) and the allowlist.
#[derive(Debug, Clone)]
pub struct GatewayState {
    engine: PaymentEngine,
    config: DiscordConfig,
}

impl GatewayState {
    /// Assemble the state from the engine and the deployment config.
    #[must_use]
    pub fn new(engine: PaymentEngine, config: DiscordConfig) -> Self {
        Self { engine, config }
    }

    /// The engine the clicks drive.
    #[must_use]
    pub fn engine(&self) -> &PaymentEngine {
        &self.engine
    }

    /// The configured channel and allowlist.
    #[must_use]
    pub fn config(&self) -> &DiscordConfig {
        &self.config
    }
}

/// Decide what one component click may do.
#[must_use]
pub fn dispatch(state: &GatewayState, click: &Click) -> ResponsePlan {
    // 1. The allowlist comes first: a stranger's click reaches nothing, not
    //    even a state read.
    if !state.config.is_approver(click.user_id) {
        return ResponsePlan::Ephemeral(DENIED);
    }

    // 2. Then the grammar. A foreign id is ignored rather than guessed at.
    let Some(action) = parse(&click.custom_id) else {
        return ResponsePlan::Ignore;
    };

    match action {
        ComponentAction::Approve {
            payment_id,
            card_id,
        } => match state.engine.approve(payment_id, card_id) {
            Ok(DecisionResult::Applied) => ResponsePlan::Ephemeral(APPROVED),
            Ok(DecisionResult::Expired) => ResponsePlan::Ephemeral(EXPIRED),
            Ok(DecisionResult::Refused) => ResponsePlan::Ephemeral(REFUSED),
            // A store failure is not the human's fault and not a state
            // decision: tell them it expired rather than claim success.
            Err(_) => ResponsePlan::Ephemeral(EXPIRED),
        },
        ComponentAction::Decline { payment_id } => match state.engine.decline(payment_id) {
            Ok(DecisionResult::Applied) => ResponsePlan::Ephemeral(DECLINED),
            Ok(DecisionResult::Expired) => ResponsePlan::Ephemeral(EXPIRED),
            // `decline` never refuses; treat it as expired for the human.
            Ok(DecisionResult::Refused) | Err(_) => ResponsePlan::Ephemeral(EXPIRED),
        },
        ComponentAction::Outcome { payment_id, kind } => {
            if kind == OutcomeKind::Succeeded {
                // The reference is optional, so ask for it first (spec §6).
                return ResponsePlan::OpenOrderModal(payment_id);
            }
            let outcome = match kind {
                OutcomeKind::FailedNoCharge => Outcome::FailedNoCharge,
                OutcomeKind::Ambiguous => Outcome::Ambiguous,
                OutcomeKind::Succeeded => unreachable!("handled above"),
            };
            match state.engine.report_outcome(payment_id, outcome) {
                Ok(DecisionResult::Applied) => ResponsePlan::Ephemeral(RECORDED),
                Ok(_) | Err(_) => ResponsePlan::Ephemeral(EXPIRED),
            }
        }
        // The modal's own id is not a component action.
        ComponentAction::OrderReference { .. } => ResponsePlan::Ignore,
    }
}

/// Decide what an order-reference modal submission may do.
#[must_use]
pub fn dispatch_order_reference(
    state: &GatewayState,
    user_id: u64,
    payment_id: PaymentId,
    reference: &str,
) -> ResponsePlan {
    if !state.config.is_approver(user_id) {
        return ResponsePlan::Ephemeral(DENIED);
    }

    let reference = match OrderReference::parse(reference) {
        Ok(reference) => Some(reference),
        // An empty box means "no reference", which is allowed; anything else
        // that does not validate is refused so the human can correct it.
        Err(_) if reference.trim().is_empty() => None,
        Err(_) => return ResponsePlan::Ephemeral(ORDER_INVALID),
    };

    match state.engine.report_outcome(
        payment_id,
        Outcome::Succeeded {
            order_reference: reference,
        },
    ) {
        Ok(DecisionResult::Applied) => ResponsePlan::Ephemeral(ORDER_RECORDED),
        Ok(_) | Err(_) => ResponsePlan::Ephemeral(EXPIRED),
    }
}

/// The serenity glue: read the interaction, ask [`dispatch`], apply the plan.
///
/// Deliberately thin. The engine's decision calls are synchronous (the fill is
/// spawned), so the reply fits inside Discord's three-second acknowledgement
/// window without a deferral (ADR 0003).
pub struct Handler<P> {
    state: Arc<GatewayState>,
    api: Arc<P>,
}
impl<P> Handler<P> {
    /// Assemble the handler around the shared state and Discord client.
    #[must_use]
    pub fn new(state: Arc<GatewayState>, api: Arc<P>) -> Self {
        Self { state, api }
    }
}

#[serenity::async_trait]
impl<P: DiscordApi + 'static> EventHandler for Handler<P> {
    async fn interaction_create(&self, _ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Component(component) => {
                let click = Click::new(
                    user_id(component.member.as_ref(), &component.user),
                    component.data.custom_id.clone(),
                );
                let plan = dispatch(&self.state, &click);
                let interaction_ref =
                    InteractionRef::new(component.id.get(), component.token.clone());
                apply(&*self.api, interaction_ref, plan).await;
            }
            Interaction::Modal(modal) => {
                let plan = self.modal_plan(&modal);
                let interaction_ref = InteractionRef::new(modal.id.get(), modal.token.clone());
                apply(&*self.api, interaction_ref, plan).await;
            }
            // No command framework: nothing else is a supported interaction
            // (ADR 0003). `Interaction` is non-exhaustive, so the catch-all is
            // required and is deliberately a no-op.
            _ => {}
        }
    }
}

impl<P> Handler<P> {
    /// Turn a modal submission into a plan, pulling the typed reference out of
    /// the single text input this crate puts there.
    fn modal_plan(&self, modal: &ModalInteraction) -> ResponsePlan {
        let Some(ComponentAction::OrderReference { payment_id }) = parse(&modal.data.custom_id)
        else {
            return ResponsePlan::Ignore;
        };
        let reference = order_reference_input(modal);
        dispatch_order_reference(
            &self.state,
            user_id(modal.member.as_ref(), &modal.user),
            payment_id,
            &reference,
        )
    }
}

/// Apply one plan through the Discord client.
async fn apply<P: DiscordApi + 'static>(api: &P, interaction: InteractionRef, plan: ResponsePlan) {
    let result = match plan {
        ResponsePlan::Ephemeral(text) => api.reply_ephemeral(interaction, text).await,
        ResponsePlan::OpenOrderModal(payment_id) => {
            api.open_order_modal(interaction, payment_id).await
        }
        ResponsePlan::Ignore => return,
    };
    if result.is_err() {
        // Payload-free, like every other gateway failure (AGENTS.md rule 1).
        eprintln!("discord-gw: answering an interaction failed");
    }
}

/// The invoking user's id.
///
/// In a guild Discord sends the user inside `member`; in a DM the top-level
/// `user` is populated. Both are consulted so the allowlist check cannot be
/// bypassed by the shape of the interaction.
fn user_id(member: Option<&serenity::all::Member>, user: &serenity::all::User) -> u64 {
    member
        .map(|member| member.user.id.get())
        .unwrap_or_else(|| user.id.get())
}

/// The order-reference text the human typed, or `""` when they left it blank.
fn order_reference_input(modal: &ModalInteraction) -> String {
    for row in &modal.data.components {
        for component in &row.components {
            if let serenity::all::ActionRowComponent::InputText(input) = component
                && input.custom_id == ORDER_REFERENCE_INPUT
            {
                return input.value.clone().unwrap_or_default();
            }
        }
    }
    String::new()
}
