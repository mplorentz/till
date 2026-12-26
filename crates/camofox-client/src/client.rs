//! Typed client for the Camofox browser REST API (`POST /tabs`, `GET /tabs`,
//! `/type`, `/click`, `/evaluate`, `/navigate`, `/screenshot`; per-userId).
//!
//! Endpoint shapes were measured against a live instance in the Phase-0 spike
//! (docs/findings/camofox-spike.md, `GET /openapi.json`); the few the spike did
//! not exercise are noted at their method.
//!
//! # The rules this module keeps (ADR 0005, AGENTS.md rules 1 and 6)
//!
//! * **Card digits leave through one method only.** [`CamofoxClient::type_into`]
//!   is `pub(crate)`: the fill engine calls it, and nothing else can. Its ref
//!   ref form (ADR 0010) is `pub(crate)` for the
//!   same reason and hits the same endpoint.
//! * **`evaluate` takes a [`DigitFreeExpression`].** It has no public
//!   constructor outside [`crate::js`], whose builders embed selectors and no
//!   values — so the fill path cannot ask for an `evaluate` fill even by
//!   mistake.
//! * **Nothing is logged and no response body is echoed.** [`CamofoxError`] is a
//!   payload-free enum; a failed request can never put a card value, or a
//!   merchant page's content, into a broker log line.
//! * **Tracing is never enabled.** The client has no tracing endpoint call at
//!   all; Playwright tracing must stay off for payment tabs because traces
//!   write fill values to disk in plaintext (spike finding A).
//! * **`/wait` is never called.** It ignores its selector and can click consent
//!   dialogs (spike finding C), which near a submit button is unacceptable.
//!
//! # Rate limits
//!
//! A stock instance allows 20 requests/minute per user. A full
//! fill→submit→settle→mask→screenshot burst is about a dozen calls over ~2 s
//! (spike Q5), so no pacing is needed here.

use std::time::Duration;

use broker::FieldTarget;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use secrecy::ExposeSecret;
use serde_json::{Value, json};

use crate::config::CamofoxConfig;
use crate::js::DigitFreeExpression;

/// Upper bound on any single request. Camofox has no server-side timeout on
/// `evaluate` or `navigate` (the latter destroys the session on its own 30 s
/// timeout), so the client keeps its own.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Anything the client can refuse. Deliberately payload-free: a response body
/// is a merchant page's content, and an error string is a place card data must
/// never appear (AGENTS.md rule 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CamofoxError {
    /// The request could not be sent or did not complete.
    #[error("camofox is unreachable")]
    Transport,
    /// Camofox answered with a non-success status.
    #[error("camofox refused the request")]
    Status,
    /// The response was not the shape this client understands.
    #[error("camofox returned an unusable response")]
    Response,
    /// The target URL is one `/navigate` will not accept.
    #[error("camofox will not navigate to that url")]
    Url,
    /// The page never settled inside the configured bound.
    #[error("the page did not settle")]
    SettleTimeout,
}

/// A typed Camofox REST client bound to one `userId`.
///
/// Cloning is cheap: the inner `reqwest::Client` pools connections.
#[derive(Debug, Clone)]
pub struct CamofoxClient {
    http: reqwest::Client,
    config: CamofoxConfig,
}

impl CamofoxClient {
    /// Build a client for the configured instance.
    ///
    /// # Errors
    ///
    /// [`CamofoxError::Transport`] if the HTTP client cannot be built (a TLS
    /// backend or system-configuration failure; this client is plain-HTTP).
    pub fn new(config: CamofoxConfig) -> Result<Self, CamofoxError> {
        let mut headers = HeaderMap::new();
        if let Some(key) = config.access_key() {
            let value =
                HeaderValue::from_str(key.expose_secret()).map_err(|_| CamofoxError::Response)?;
            headers.insert(AUTHORIZATION, value);
        }
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .default_headers(headers)
            .build()
            .map_err(|_| CamofoxError::Transport)?;
        Ok(Self { http, config })
    }

    /// The configuration this client was built with.
    #[must_use]
    pub fn config(&self) -> &CamofoxConfig {
        &self.config
    }

    /// `POST /tabs` — mint a tab for this `userId`, optionally pointed at `url`.
    ///
    /// The tab is created under the broker's configured `userId`, which must be
    /// the agent's (spike Q3): tabs are not transferable.
    ///
    /// # Errors
    ///
    /// [`CamofoxError`] if the request fails, is refused, or answers without a
    /// tab id.
    pub async fn create_tab(&self, url: Option<&str>) -> Result<String, CamofoxError> {
        let mut body = json!({
            "userId": self.config.user_id(),
            // Required by camofox (all versions seen: 1.13.0 and v1.19.0
            // source) and our isolation lever: the payment tab lives in its
            // own group so the agent's tab churn cannot recycle it (spike D).
            "sessionKey": self.config.session_key(),
        });
        if let Some(url) = url {
            body["url"] = json!(url);
        }
        let response = self
            .http
            .post(self.endpoint("/tabs"))
            .json(&body)
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        let value = self.success_json(response).await?;
        extract_tab_id(&value).ok_or(CamofoxError::Response)
    }

    /// `POST /tabs/:id/type` — the **fill primitive** (ADR 0005 Decision 3).
    ///
    /// On camofox ≥ 1.16 the plugin-bus payload for this route is length-only
    /// (upstream #9436), so the typed value never reaches a bus subscriber. The
    /// response body is never echoed: only `{"ok":true}` is expected.
    ///
    /// `pub(crate)`: [`crate::fill`] is the only caller, which is what keeps
    /// "card digits leave the broker exactly once, through the fill path"
    /// structural rather than a convention.
    ///
    /// A ref target rides the same `/type` endpoint for a field inside a
    /// cross-origin provider iframe (ADR 0010) — the address is a sum type,
    /// so there is no both/neither form to get wrong (PR #11 review).
    ///
    /// A ref target also rides it in **keyboard mode**: payment-provider
    /// super-inputs (Square's single-card element, Stripe Elements — the exact
    /// inputs a ref exists for) maintain their internal state from real key
    /// events and ignore programmatic value writes, so `fill()` "succeeds"
    /// while the provider registers an empty card (verified live against a
    /// keyboard-only fixture on camofox 1.19, 2026-12-21; the production
    /// incident: two `failed_no_charge` Square attempts with `"please enter a
    /// card number"`). Keyboard mode focuses the resolved element and types
    /// char-by-char (`page.keyboard.type`), which those inputs accept.
    /// Selector-addressed main-frame fields keep `fill()`: it is faster, and
    /// ordinary form inputs have no key-event state machine to satisfy.
    pub(crate) async fn type_into(
        &self,
        tab_id: &str,
        target: &FieldTarget,
        text: &str,
    ) -> Result<(), CamofoxError> {
        let mut body = json!({
            "userId": self.config.user_id(),
            "text": text,
        });
        match target {
            FieldTarget::Ref(r#ref) => {
                body["ref"] = json!(r#ref);
                body["mode"] = json!("keyboard");
            }
            FieldTarget::Selector(selector) => body["selector"] = json!(selector),
        }
        let response = self
            .http
            .post(self.endpoint(&format!("/tabs/{tab_id}/type")))
            .json(&body)
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        self.expect_ok(response).await
    }

    /// `POST /tabs/:id/evaluate` — **digit-free operations only**.
    ///
    /// The expression is published on the plugin event bus along with its
    /// result (spike Q2), which is why the parameter type cannot carry a card
    /// value: [`DigitFreeExpression`]'s constructors are all in [`crate::js`].
    ///
    /// # Errors
    ///
    /// [`CamofoxError`] on transport failure, refusal, or an unreadable body.
    pub async fn evaluate_digit_free(
        &self,
        tab_id: &str,
        expression: &DigitFreeExpression,
    ) -> Result<Value, CamofoxError> {
        let body = json!({
            "userId": self.config.user_id(),
            "expression": expression.as_str(),
        });
        let response = self
            .http
            .post(self.endpoint(&format!("/tabs/{tab_id}/evaluate")))
            .json(&body)
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        let value = self.success_json(response).await?;
        value.get("result").cloned().ok_or(CamofoxError::Response)
    }

    /// `GET /tabs` — the tab ids this `userId` currently owns (ADR 0012).
    ///
    /// The broker's request-time preflight uses this to answer "does this tab
    /// still exist?" before persisting a payment. The spike measured the shape
    /// (`docs/findings/camofox-spike.md`: `{"running":true,"tabs":[...]}`,
    /// scoped by `userId` — an unscoped or foreign listing is `[]`) and that a
    /// listing entry carries `tabId` (a few builds say `tab_id`, so both are
    /// accepted, as for [`CamofoxClient::create_tab`]).
    ///
    /// The request is digit-free — it carries a `userId` and nothing else — and
    /// the response is tab ids and urls, so this can be a plain public call.
    ///
    /// # Errors
    ///
    /// [`CamofoxError`] if the request fails, is refused, or the listing is not
    /// the shape this client understands. An unreadable listing is an error
    /// rather than an empty list on purpose: the caller treats an error as
    /// "could not tell" (and proceeds), while an empty list would read as
    /// "positively not found" (and reject the payment).
    pub async fn list_tabs(&self) -> Result<Vec<String>, CamofoxError> {
        let response = self
            .http
            .get(self.endpoint("/tabs"))
            .query(&[("userId", self.config.user_id())])
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        let value = self.success_json(response).await?;
        extract_tab_ids(&value).ok_or(CamofoxError::Response)
    }

    /// `GET /tabs/:id/snapshot` — the tab's accessibility snapshot, as text.
    ///
    /// This is the one call that reads the aria tree the agent reads, and the
    /// response is **not** digit-free even though the request is: camofox
    /// renders input values verbatim, and a progressive provider also renders
    /// the formatted PAN as static text (the live Square build emits
    /// `- text: <the real PAN>` after a fill; ADR 0010 second amendment).
    ///
    /// Hence `pub(crate)` with the same reasoning as
    /// [`CamofoxClient::type_into`]: the fill engine's postcode-recovery pass
    /// is the only caller. It parses a ref out of the text and drops the
    /// buffer — no a11y text is stored, logged, returned or persisted
    /// anywhere (AGENTS.md rule 1, US-14). The response body never reaches an
    /// error message either: [`CamofoxError`] stays payload-free.
    pub(crate) async fn aria_snapshot(&self, tab_id: &str) -> Result<String, CamofoxError> {
        let response = self
            .http
            .get(self.endpoint(&format!("/tabs/{tab_id}/snapshot")))
            .query(&[("userId", self.config.user_id())])
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        let value = self.success_json(response).await?;
        value
            .get("snapshot")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(CamofoxError::Response)
    }

    /// `POST /tabs/:id/press` — one keyboard combination, digit-free keys only.
    ///
    /// `pub(crate)` with the same reasoning as [`CamofoxClient::type_into`]: the
    /// only call is the ref-field mask (select-all before the placeholder), and
    /// the key string is a broker-owned constant — a card value can never ride
    /// this route structurally, the same way it cannot ride `evaluate`.
    pub(crate) async fn press(&self, tab_id: &str, key: &str) -> Result<(), CamofoxError> {
        let body = json!({
            "userId": self.config.user_id(),
            "key": key,
        });
        let response = self
            .http
            .post(self.endpoint(&format!("/tabs/{tab_id}/press")))
            .json(&body)
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        self.expect_ok(response).await
    }

    /// `POST /tabs/:id/click` — click one element, addressed by selector or
    /// ref (a provider-iframe button, ADR 0010) — one sum-typed address, no
    /// both/neither form (PR #11 review).
    ///
    /// # Errors
    ///
    /// [`CamofoxError`] on transport failure, refusal, or an unreadable body.
    pub async fn click(&self, tab_id: &str, target: &FieldTarget) -> Result<(), CamofoxError> {
        let mut body = json!({"userId": self.config.user_id()});
        match target {
            FieldTarget::Ref(r#ref) => body["ref"] = json!(r#ref),
            FieldTarget::Selector(selector) => body["selector"] = json!(selector),
        }
        let response = self
            .http
            .post(self.endpoint(&format!("/tabs/{tab_id}/click")))
            .json(&body)
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        self.expect_ok(response).await
    }

    /// `POST /tabs/:id/navigate` — go to an `http(s)` URL.
    ///
    /// `about:blank` is refused locally instead of being sent: camofox rejects
    /// it server-side (spike finding B), and the blank-out must use
    /// [`crate::js::navigate_to_blank`] through `evaluate` anyway. Refusing
    /// here keeps the one legal blank-out path the obvious one.
    ///
    /// # Errors
    ///
    /// [`CamofoxError::Url`] for a non-`http(s)` target, otherwise
    /// [`CamofoxError`] as for any request.
    pub async fn navigate(&self, tab_id: &str, url: &str) -> Result<(), CamofoxError> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(CamofoxError::Url);
        }
        let body = json!({
            "userId": self.config.user_id(),
            "url": url,
        });
        let response = self
            .http
            .post(self.endpoint(&format!("/tabs/{tab_id}/navigate")))
            .json(&body)
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        self.expect_ok(response).await
    }

    /// `GET /tabs/:id/screenshot` — the page as PNG bytes.
    ///
    /// Callers must have cleared the payment fields first; [`crate::fill`] only
    /// captures through the fused mask-then-capture method, so this is not the
    /// path a result screenshot takes (US-10).
    ///
    /// # Errors
    ///
    /// [`CamofoxError`] on transport failure, refusal, or an empty body.
    pub async fn screenshot(&self, tab_id: &str) -> Result<Vec<u8>, CamofoxError> {
        let response = self
            .http
            .get(self.endpoint(&format!("/tabs/{tab_id}/screenshot")))
            .query(&[("userId", self.config.user_id())])
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        if !response.status().is_success() {
            return Err(CamofoxError::Status);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        if bytes.is_empty() {
            return Err(CamofoxError::Response);
        }
        Ok(bytes.to_vec())
    }

    /// `GET /` — is the instance up and connected to a browser?
    ///
    /// Used by deployment checks, not by the payment path.
    ///
    /// # Errors
    ///
    /// [`CamofoxError`] if the instance is unreachable or refuses the request.
    pub async fn health(&self) -> Result<(), CamofoxError> {
        let response = self
            .http
            .get(self.endpoint("/"))
            .send()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        self.expect_ok(response).await
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.config.base_url())
    }

    /// Accept only a 2xx whose body is a JSON object, without echoing it.
    async fn success_json(&self, response: reqwest::Response) -> Result<Value, CamofoxError> {
        if !response.status().is_success() {
            return Err(CamofoxError::Status);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| CamofoxError::Transport)?;
        serde_json::from_slice(&bytes).map_err(|_| CamofoxError::Response)
    }

    /// Accept only a 2xx. The body is dropped unread: nothing it could contain
    /// (a merchant page fragment, an echo of what was typed) may reach a caller.
    async fn expect_ok(&self, response: reqwest::Response) -> Result<(), CamofoxError> {
        if response.status().is_success() {
            Ok(())
        } else {
            Err(CamofoxError::Status)
        }
    }
}

/// Pull the tab id out of a `POST /tabs` body.
///
/// The spike's transcript shows `tabId`; a couple of camofox builds answer with
/// `tab_id`, so both are accepted rather than pinning one spelling.
fn extract_tab_id(value: &Value) -> Option<String> {
    tab_id_of(value).filter(|tab_id| !tab_id.is_empty())
}

/// The `tabId`/`tab_id` of one value, if it has one.
fn tab_id_of(value: &Value) -> Option<String> {
    value
        .get("tabId")
        .or_else(|| value.get("tab_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Pull every tab id out of a `GET /tabs` body.
///
/// `None` means "this is not a listing I understand" — no `tabs` array, or an
/// entry with no id in either spelling. That is deliberately *not* an empty
/// list: the caller must be able to tell "could not tell" (proceed with
/// creation) from "positively not found" (reject), and only the latter may
/// become a 400 (ADR 0012). Entries may be bare id strings or objects.
fn extract_tab_ids(value: &Value) -> Option<Vec<String>> {
    let tabs = value.get("tabs")?.as_array()?;
    let mut ids = Vec::with_capacity(tabs.len());
    for tab in tabs {
        let id = match tab {
            Value::String(id) => id.clone(),
            other => tab_id_of(other)?,
        };
        if !id.is_empty() {
            ids.push(id);
        }
    }
    Some(ids)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{extract_tab_id, extract_tab_ids};

    #[test]
    fn tab_id_is_read_from_either_spelling() {
        assert_eq!(
            extract_tab_id(&json!({"ok": true, "tabId": "abc"})),
            Some("abc".to_string())
        );
        assert_eq!(
            extract_tab_id(&json!({"ok": true, "tab_id": "def"})),
            Some("def".to_string())
        );
        assert_eq!(extract_tab_id(&json!({"ok": true})), None);
        assert_eq!(extract_tab_id(&json!({"tabId": ""})), None);
    }

    #[test]
    fn listing_ids_are_read_from_either_spelling() {
        let listing = json!({
            "running": true,
            "tabs": [
                {"tabId": "abc", "url": "https://example.test"},
                {"tab_id": "def"},
                "ghi",
            ],
        });
        assert_eq!(
            extract_tab_ids(&listing),
            Some(vec![
                "abc".to_string(),
                "def".to_string(),
                "ghi".to_string()
            ])
        );
        // An empty listing is a real answer: this user owns no tabs.
        assert_eq!(
            extract_tab_ids(&json!({"running": true, "tabs": []})),
            Some(vec![])
        );
    }

    #[test]
    fn an_unreadable_listing_is_none_not_empty() {
        // No `tabs` array at all, or an entry with no id: the caller must be
        // able to call this "could not tell" rather than "not found", so that
        // a shape change upstream can never start rejecting payments.
        assert_eq!(extract_tab_ids(&json!({"running": true})), None);
        assert_eq!(extract_tab_ids(&json!({"tabs": "nope"})), None);
        assert_eq!(extract_tab_ids(&json!({"tabs": [{"url": "x"}]})), None);
    }
}
