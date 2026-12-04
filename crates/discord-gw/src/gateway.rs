//! The broker's [`DiscordPort`]: post the approval message, then the
//! result-review message (spec §6).
//!
//! # The screenshot handoff (ADR 0008, ADR 0009)
//!
//! The engine captured and masked both screenshots and left them in the
//! broker's artifact store keyed by payment id. This crate's whole coupling to
//! that is a path: it reads `<dir>/<payment_id>-approval.png` (or `-result`)
//! and uploads the bytes. It never touches Camofox, never sees a `tab_id`, and
//! cannot produce pixels — so a missing capture degrades to an unillustrated
//! message rather than a failure that would strand the payment with no buttons
//! (US-6: a gateway failure must not fail the payment).
//!
//! # Card data
//!
//! The only card-shaped text that reaches Discord is pet name + last four,
//! which is display data (ADR 0007). The artifact bytes are already masked by
//! the engine before they were written (US-10, AGENTS.md rule 4).

use std::fmt;
use std::sync::Arc;

use broker::{
    ApprovalRequest, ArtifactKind, BoxFuture, DiscordPort, PortError, ResultReviewRequest,
    ScreenshotStore,
};

use crate::api::{Artifact, DiscordApi};
use crate::config::DiscordConfig;
use crate::message::{approval_message, result_review_message};

/// The filename Discord shows for each capture.
const APPROVAL_FILENAME: &str = "checkout.png";
/// The filename Discord shows for the post-submit capture.
const RESULT_FILENAME: &str = "result.png";

/// The production [`DiscordPort`]: builds a message, attaches the artifact the
/// engine left behind, and posts it.
pub struct DiscordGateway<P> {
    api: P,
    config: DiscordConfig,
    artifacts: Arc<ScreenshotStore>,
}

impl<P: fmt::Debug> fmt::Debug for DiscordGateway<P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DiscordGateway")
            .field("api", &self.api)
            .field("config", &self.config)
            .field("artifacts", &self.artifacts)
            .finish()
    }
}

impl<P: DiscordApi> DiscordGateway<P> {
    /// Assemble the gateway around a Discord client, the deployment config and
    /// the artifact directory the engine writes to.
    #[must_use]
    pub fn new(api: P, config: DiscordConfig, artifacts: Arc<ScreenshotStore>) -> Self {
        Self {
            api,
            config,
            artifacts,
        }
    }

    /// Read one artifact, if the capture happened.
    ///
    /// A failure is logged without a payload and yields `None`: the message
    /// still goes out (US-6), just without a picture.
    fn read_artifact(
        &self,
        payment_id: broker::PaymentId,
        kind: ArtifactKind,
        filename: &str,
    ) -> Option<Artifact> {
        let path = self.artifacts.path(payment_id, kind);
        match std::fs::read(&path) {
            Ok(bytes) => Some(Artifact {
                filename: filename.to_string(),
                bytes,
            }),
            Err(error) => {
                // The path is a payment id and a fixed suffix — no card data,
                // no page content (AGENTS.md rule 1).
                eprintln!(
                    "discord-gw: no {kind} artifact for {payment_id} ({error}); \
                     posting the message without a screenshot"
                );
                None
            }
        }
    }
}

impl<P: DiscordApi + 'static> DiscordPort for DiscordGateway<P> {
    fn request_approval(
        &self,
        request: ApprovalRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        let message = approval_message(&request);
        let artifact = self.read_artifact(
            request.payment_id,
            ArtifactKind::Approval,
            APPROVAL_FILENAME,
        );
        let channel_id = self.config.channel_id();
        Box::pin(async move {
            self.api
                .post_message(channel_id, message, artifact)
                .await
                .map_err(|_| PortError)
        })
    }

    fn request_result_review(
        &self,
        request: ResultReviewRequest<'_>,
    ) -> BoxFuture<'_, Result<(), PortError>> {
        let message = result_review_message(&request);
        let artifact =
            self.read_artifact(request.payment_id, ArtifactKind::Result, RESULT_FILENAME);
        let channel_id = self.config.channel_id();
        Box::pin(async move {
            self.api
                .post_message(channel_id, message, artifact)
                .await
                .map_err(|_| PortError)
        })
    }
}
