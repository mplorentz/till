//! Discord gateway for till: approval messages, result-review messages, button
//! interactions, approver allowlist, stale-click rejection (spec §6; D1, D9;
//! ADR 0003, ADR 0006, ADR 0007, ADR 0009).
//!
//! # What this crate is
//!
//! The human trust boundary. Everything the product promises about a human
//! decision passes through here: the Approve click is the only thing that
//! authorizes card data to move (AGENTS.md rule 7), so this crate is a security
//! component, not a notification helper.
//!
//! * [`message`] — the two messages (cart, hold expiry, buttons, outcome
//!   buttons). Pure builders; no I/O.
//! * [`custom_id`] — the click grammar. Buttons carry data, never policy.
//! * [`handler`] — [`handler::dispatch`]: allowlist → state machine → response.
//!   The whole policy in one pure function, tested against mocked interactions.
//! * [`gateway`] — the broker's `DiscordPort`: read the engine's masked
//!   artifact by path, post the message.
//! * [`api`] — the only code that talks to Discord, behind a trait so tests
//!   need no connection.
//! * [`config`] — channel, allowlist, token; all three fail closed.
//!
//! # Who owns the screenshot (ADR 0008, ADR 0009)
//!
//! The **engine**. Both captures — the approval-time checkout page (US-6) and
//! the masked post-submit page (US-10) — go through
//! `CamofoxPort::capture_masked_result`, the single method that returns pixels,
//! and land in the broker's artifact store keyed by payment id. This crate reads
//! the file and uploads it. It never touches Camofox, never sees a `tab_id`, and
//! cannot capture: masking-before-capture therefore has exactly one call path
//! to audit (AGENTS.md rule 4).
//!
//! # Card data
//!
//! Nothing in this crate ever holds a card value (AGENTS.md rule 1, US-14). The
//! only card-shaped text is a registered card's pet name and last four, which
//! is PCI-permissible display data and is what lets the human confirm or pick
//! the card (ADR 0007). Artifact bytes arrive already masked.

#![forbid(unsafe_code)]

pub mod api;
pub mod config;
pub mod custom_id;
pub mod gateway;
pub mod handler;
pub mod message;

pub use api::{Artifact, DiscordApi, GatewayError, InteractionRef, SerenityApi};
pub use config::{ConfigError, DiscordConfig};
pub use custom_id::{ComponentAction, order_modal_id, parse};
pub use gateway::DiscordGateway;
pub use handler::{Click, GatewayState, Handler, ResponsePlan, dispatch, dispatch_order_reference};
pub use message::{approval_message, order_modal, result_review_message};
