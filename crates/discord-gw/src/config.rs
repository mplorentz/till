//! Where the bot posts and who may click (spec §6, D1/D9; ADR 0003, ADR 0006).
//!
//! Three things come from the deployment, and all three fail closed:
//!
//! * the bot token (`TILL_DISCORD_TOKEN`) — a container secret; a compromise is
//!   equivalent to the broker itself (ADR 0003);
//! * the approval channel (`TILL_DISCORD_CHANNEL`);
//! * the approver allowlist (`TILL_DISCORD_APPROVERS`), comma-separated Discord
//!   user ids. An empty allowlist is a startup error, never "everyone may
//!   approve": the click is the only thing that authorizes card data to move
//!   (AGENTS.md rule 7), so a misconfiguration must be noisy, not permissive
//!   (the same posture ADR 0006 takes for agent keys).
//!
//! The token never appears in `Debug`, in a log line, or in an error message.

use std::collections::BTreeSet;
use std::fmt;

use secrecy::{ExposeSecret, SecretString};

/// Environment variable holding the bot token.
pub const TOKEN_ENV_VAR: &str = "TILL_DISCORD_TOKEN";

/// Environment variable holding the approval channel id.
pub const CHANNEL_ENV_VAR: &str = "TILL_DISCORD_CHANNEL";

/// Environment variable holding the approver allowlist (comma-separated ids).
pub const APPROVERS_ENV_VAR: &str = "TILL_DISCORD_APPROVERS";

/// Anything wrong with the configuration. Static text only: no configured value
/// is echoed into an error (AGENTS.md rule 1, applied to the token).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// No bot token was configured.
    #[error("the discord bot token is not configured")]
    Token,
    /// No approval channel was configured, or it is not a numeric id.
    #[error("the discord approval channel id is not configured")]
    Channel,
    /// The allowlist is empty or contains something that is not a user id.
    #[error("the discord approver allowlist is empty or malformed")]
    Approvers,
}

/// Everything the gateway needs to post and to authorize a click.
#[derive(Clone)]
pub struct DiscordConfig {
    token: SecretString,
    channel_id: u64,
    approvers: BTreeSet<u64>,
}

impl DiscordConfig {
    /// Build a configuration, refusing an empty allowlist.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Token`] for a blank token, [`ConfigError::Channel`] for a
    /// zero channel id, [`ConfigError::Approvers`] for an empty allowlist.
    pub fn new(
        token: impl Into<String>,
        channel_id: u64,
        approvers: impl IntoIterator<Item = u64>,
    ) -> Result<Self, ConfigError> {
        let token = token.into();
        if token.trim().is_empty() {
            return Err(ConfigError::Token);
        }
        if channel_id == 0 {
            return Err(ConfigError::Channel);
        }
        let approvers: BTreeSet<u64> = approvers.into_iter().collect();
        if approvers.is_empty() {
            return Err(ConfigError::Approvers);
        }
        Ok(Self {
            token: SecretString::from(token),
            channel_id,
            approvers,
        })
    }

    /// Read the deployment's configuration from the environment.
    ///
    /// # Errors
    ///
    /// [`ConfigError`] as for [`Self::new`], plus a malformed channel id.
    pub fn from_env() -> Result<Self, ConfigError> {
        let token = std::env::var(TOKEN_ENV_VAR).unwrap_or_default();
        let channel_id = std::env::var(CHANNEL_ENV_VAR)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or(ConfigError::Channel)?
            .trim()
            .parse::<u64>()
            .map_err(|_| ConfigError::Channel)?;
        let approvers = parse_approvers(&std::env::var(APPROVERS_ENV_VAR).unwrap_or_default())?;
        Self::new(token, channel_id, approvers)
    }

    /// The bot token. Exposed only to the code that builds the serenity client.
    #[must_use]
    pub fn token(&self) -> &SecretString {
        &self.token
    }

    /// The channel both message types are posted to.
    #[must_use]
    pub fn channel_id(&self) -> u64 {
        self.channel_id
    }

    /// Whether this Discord user may drive the state machine.
    ///
    /// A click from anyone else is answered ephemerally and reaches nothing
    /// (spec §6, ADR 0003).
    #[must_use]
    pub fn is_approver(&self, user_id: u64) -> bool {
        self.approvers.contains(&user_id)
    }

    /// The configured approvers, for diagnostics that name no secret.
    #[must_use]
    pub fn approvers(&self) -> &BTreeSet<u64> {
        &self.approvers
    }
}

impl fmt::Debug for DiscordConfig {
    /// Prints the channel and the approver count — never the token.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DiscordConfig")
            .field("channel_id", &self.channel_id)
            .field("approvers", &self.approvers)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// Parse `id,id,id` into a set, refusing anything that is not a user id.
fn parse_approvers(spec: &str) -> Result<Vec<u64>, ConfigError> {
    let mut ids = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        ids.push(part.parse::<u64>().map_err(|_| ConfigError::Approvers)?);
    }
    if ids.is_empty() {
        return Err(ConfigError::Approvers);
    }
    Ok(ids)
}

/// The token, for the one caller that builds the serenity client.
///
/// Kept as a free function so no other code has to name [`ExposeSecret`].
#[must_use]
pub fn expose_token(config: &DiscordConfig) -> &str {
    config.token().expose_secret()
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, DiscordConfig, parse_approvers};

    #[test]
    fn approvers_fail_closed_when_unset() {
        assert_eq!(
            DiscordConfig::new("token", 7, Vec::<u64>::new()).map(|_| ()),
            Err(ConfigError::Approvers),
            "an empty allowlist must not mean \"everyone may approve\""
        );
        assert_eq!(
            parse_approvers("  ,  ").map(|_| ()),
            Err(ConfigError::Approvers),
            "whitespace is not an approver"
        );
        assert_eq!(
            parse_approvers("12,not-a-snowflake").map(|_| ()),
            Err(ConfigError::Approvers),
            "a malformed id must not be skipped silently"
        );
    }

    #[test]
    fn approvers_parse_comma_separated_and_trim() -> Result<(), ConfigError> {
        assert_eq!(
            parse_approvers(" 1 , 2 ,, 3 ").map_err(|_| ConfigError::Approvers)?,
            vec![1, 2, 3]
        );
        let config = DiscordConfig::new("token", 7, [1, 2])?;
        assert!(config.is_approver(2), "a listed user may click");
        assert!(!config.is_approver(3), "an unlisted user may not");
        Ok(())
    }

    #[test]
    fn config_never_prints_the_token() -> Result<(), ConfigError> {
        let config = DiscordConfig::new("super-secret-bot-token", 7, [1])?;
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains("super-secret-bot-token"),
            "the bot token must not reach a log line: {rendered}"
        );
        Ok(())
    }
}
