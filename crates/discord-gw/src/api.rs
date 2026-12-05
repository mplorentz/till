//! The Discord seam: everything this crate asks Discord to do, behind a trait.
//!
//! serenity's `Context`/`Http` cannot be constructed in a test, and the
//! acceptance criteria require the allowlist and stale-click paths to be tested
//! against *mocked* serenity types. So the crate is split in two:
//!
//! * [`DiscordApi`] — three calls: post a channel message (optionally with an
//!   attachment), answer an interaction ephemerally, open the order-reference
//!   modal. Production is [`SerenityApi`]; tests record instead.
//! * [`crate::handler::dispatch`] — the decision, a pure function over a
//!   [`Click`] and the engine, returning a [`crate::handler::ResponsePlan`].
//!
//! That split is also the security shape: the only code that can talk to
//! Discord is this module, and it can only say what a `ResponsePlan` allows.

use std::fmt;
use std::sync::Arc;

use broker::{BoxFuture, PaymentId};
use secrecy::ExposeSecret;
use serenity::all::{
    ChannelId, CreateAttachment, CreateInteractionResponse, CreateInteractionResponseMessage,
    CreateMessage, Http, InteractionId,
};

use crate::message::order_modal;

/// A file to upload with a message.
///
/// The gateway reads a masked PNG off the broker's artifact store and hands the
/// bytes here; nothing in this crate can produce pixels itself (ADR 0009).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The filename Discord shows, e.g. `checkout.png`.
    pub filename: String,
    /// The image bytes, exactly as the broker stored them.
    pub bytes: Vec<u8>,
}

/// Anything Discord can refuse. Payload-free by construction, so a failure can
/// never become a log line with page content in it (AGENTS.md rule 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("discord is unavailable")]
pub struct GatewayError;

/// Identifies one interaction to answer.
///
/// A plain-data stand-in for serenity's `ComponentInteraction`/`ModalInteraction`:
/// the id and token are all a reply needs, and both are constructible in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionRef {
    /// The interaction id.
    pub id: u64,
    /// The interaction token (a short-lived capability to answer this click).
    pub token: String,
}

impl InteractionRef {
    /// Build a reference from the two fields Discord hands us.
    #[must_use]
    pub fn new(id: u64, token: impl Into<String>) -> Self {
        Self {
            id,
            token: token.into(),
        }
    }
}

/// What the gateway may ask Discord to do (spec §6).
pub trait DiscordApi: Send + Sync + fmt::Debug {
    /// Post a message to a channel, with an optional attachment.
    fn post_message(
        &self,
        channel_id: u64,
        message: CreateMessage,
        artifact: Option<Artifact>,
    ) -> BoxFuture<'_, Result<(), GatewayError>>;

    /// Answer one interaction with text only the clicker sees.
    fn reply_ephemeral(
        &self,
        interaction: InteractionRef,
        text: &'static str,
    ) -> BoxFuture<'_, Result<(), GatewayError>>;

    /// Open the order-reference modal on one interaction.
    fn open_order_modal(
        &self,
        interaction: InteractionRef,
        payment_id: PaymentId,
    ) -> BoxFuture<'_, Result<(), GatewayError>>;
}

/// Delegate through an `Arc`, so one client can be shared by the gateway (which
/// posts) and the handler (which answers clicks).
impl<A: DiscordApi + ?Sized> DiscordApi for Arc<A> {
    fn post_message(
        &self,
        channel_id: u64,
        message: CreateMessage,
        artifact: Option<Artifact>,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        (**self).post_message(channel_id, message, artifact)
    }

    fn reply_ephemeral(
        &self,
        interaction: InteractionRef,
        text: &'static str,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        (**self).reply_ephemeral(interaction, text)
    }

    fn open_order_modal(
        &self,
        interaction: InteractionRef,
        payment_id: PaymentId,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        (**self).open_order_modal(interaction, payment_id)
    }
}

/// The production [`DiscordApi`]: serenity's HTTP client.
#[derive(Debug, Clone)]
pub struct SerenityApi {
    http: Arc<Http>,
}

impl SerenityApi {
    /// Wrap a serenity HTTP client.
    #[must_use]
    pub fn new(http: Arc<Http>) -> Self {
        Self { http }
    }

    /// Build the client for a bot token.
    ///
    /// The token is used once, here, and never stored in this type.
    #[must_use]
    pub fn with_token(token: &secrecy::SecretString) -> Self {
        Self::new(Arc::new(Http::new(token.expose_secret())))
    }

    /// The client underneath, for the binary that also starts the gateway.
    #[must_use]
    pub fn http(&self) -> &Arc<Http> {
        &self.http
    }
}

impl DiscordApi for SerenityApi {
    fn post_message(
        &self,
        channel_id: u64,
        message: CreateMessage,
        artifact: Option<Artifact>,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        Box::pin(async move {
            let message = match artifact {
                Some(Artifact { filename, bytes }) => {
                    message.add_file(CreateAttachment::bytes(bytes, filename))
                }
                None => message,
            };
            ChannelId::new(channel_id)
                .send_message(self.http.as_ref(), message)
                .await
                .map(|_| ())
                .map_err(|_| GatewayError)
        })
    }

    fn reply_ephemeral(
        &self,
        interaction: InteractionRef,
        text: &'static str,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        Box::pin(async move {
            let response = CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(text)
                    .ephemeral(true),
            );
            self.http
                .create_interaction_response(
                    InteractionId::new(interaction.id),
                    &interaction.token,
                    &response,
                    Vec::new(),
                )
                .await
                .map_err(|_| GatewayError)
        })
    }

    fn open_order_modal(
        &self,
        interaction: InteractionRef,
        payment_id: PaymentId,
    ) -> BoxFuture<'_, Result<(), GatewayError>> {
        Box::pin(async move {
            let response = CreateInteractionResponse::Modal(order_modal(payment_id));
            self.http
                .create_interaction_response(
                    InteractionId::new(interaction.id),
                    &interaction.token,
                    &response,
                    Vec::new(),
                )
                .await
                .map_err(|_| GatewayError)
        })
    }
}
