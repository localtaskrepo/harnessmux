//! Why a turn failed, as a kind a caller can act on: wait for a usage limit's reset, ask the person to sign in, retry.
//!
//! The adapter's error data comes first (claude-agent-acp's `data.errorKind` and `data.rateLimit`, ACP's
//! `authRequired` code); the error text is the fallback for adapters that send none.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{EventBody, format_rfc3339};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// A usage or rate limit that resets (Claude's five-hour or weekly limit, Codex's usage limit, HTTP 429).
    RateLimited,
    /// Out of credits or quota, or a billing problem: no reset to wait for.
    Quota,
    /// The agent isn't signed in, or its sign-in was refused.
    AuthRequired,
    /// The provider is overloaded or failing (HTTP 529, 5xx).
    Overloaded,
    /// The conversation or the reply no longer fits the model's window.
    ContextExhausted,
    /// The connection to the agent or the provider was lost.
    Transport,
    #[default]
    Other,
}

impl FailureKind {
    /// Whether the same prompt can succeed later without anyone changing anything (after `resets_at` when there is
    /// one).
    pub fn retryable(self) -> bool {
        matches!(self, Self::RateLimited | Self::Overloaded | Self::Transport)
    }
}

/// A failed turn: the error text and what it means.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub error: String,
    pub kind: FailureKind,
    /// RFC 3339 UTC time when the limit resets, when the agent says.
    pub resets_at: Option<String>,
    pub retryable: bool,
}

impl Failure {
    pub fn new(error: impl Into<String>, kind: FailureKind) -> Self {
        Self { error: error.into(), kind, resets_at: None, retryable: kind.retryable() }
    }

    /// A failure known only by its text.
    pub fn from_text(error: impl Into<String>) -> Self {
        let error = error.into();
        let kind = kind_of_text(&error);
        let mut failure = Self::new(error, kind);
        if kind == FailureKind::RateLimited {
            failure.resets_at = resets_in_text(&failure.error, now_unix_secs());
        }
        failure
    }

    /// A JSON-RPC error (`{code, message, data}`) that failed an ACP request.
    pub fn from_acp_error(error: &Value) -> Self {
        let message = error.get("message").and_then(Value::as_str).unwrap_or_default();
        let data = error.get("data");
        // codex-acp puts the real reason in `data.message` under a generic "Internal error".
        let data_message = data.and_then(|data| data.as_str().or_else(|| data.get("message").and_then(Value::as_str)));
        let text = match data_message {
            Some(data) => data.to_string(),
            None if message.is_empty() => error.get("code").map(Value::to_string).unwrap_or_else(|| "the agent failed the turn".into()),
            None => message.to_string(),
        };
        let error_kind = data.and_then(|data| data.get("errorKind")).and_then(Value::as_str);
        let codex_info = data.and_then(|data| data.get("codexErrorInfo"));
        let code = error.get("code").and_then(Value::as_i64);
        let kind = if code == Some(AUTH_REQUIRED) {
            FailureKind::AuthRequired
        } else if error_kind == Some("authentication_failed") && is_forbidden(&text) {
            FailureKind::Other
        } else if error_kind == Some("rate_limit") && is_spend_limit_error(&text, data) {
            FailureKind::Quota
        } else if let Some(kind) = error_kind.and_then(kind_of_error_kind) {
            kind
        } else if code == Some(QUOTA_EXCEEDED) {
            // codex-acp 2.15.0's usage limit resets at its meter's `resetsAt`; a spend limit has no reset.
            match kind_of_text(&text) {
                _ if data.and_then(|data| data.get("resetsAt")).is_some() => FailureKind::RateLimited,
                FailureKind::Other => FailureKind::Quota,
                kind => kind,
            }
        } else {
            codex_info.and_then(kind_of_codex_error_info).unwrap_or_else(|| kind_of_text(&text))
        };
        let mut failure = Self::new(text, kind);
        if kind == FailureKind::RateLimited {
            // `data.resetsAt` first: claude-agent-acp's names the full window that resets last, its `rateLimit` only the
            // window that refused the request.
            failure.resets_at = data
                .and_then(|data| data.get("resetsAt"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| data.and_then(|data| data.get("rateLimit")).and_then(|limit| limit.get("resetsAt")).and_then(unix_time))
                .or_else(|| resets_in_text(&failure.error, now_unix_secs()));
        }
        if let Some(retryable) = data.and_then(|data| data.get("retryable")).and_then(Value::as_bool) {
            failure.retryable = retryable;
        }
        failure
    }
}

impl From<Failure> for EventBody {
    fn from(failure: Failure) -> Self {
        Self::TurnFailed { error: failure.error, kind: failure.kind, resets_at: failure.resets_at, retryable: failure.retryable }
    }
}

/// ACP's `authRequired` error code.
const AUTH_REQUIRED: i64 = -32_000;
/// ACP's quota-exceeded code: codex-acp 2.15.0 sends it for a usage or spend limit (`QuotaExceededError`),
/// claude-agent-acp from 0.117 on for a rejected rate limit, with `data.errorKind`.
const QUOTA_EXCEEDED: i64 = -32_003;

/// Whether Claude Code's `authentication_failed` text is a 403 that a sign-in doesn't fix (a firewall or a gateway's
/// access rule), as claude-agent-acp tells them apart: any but a revoked token's.
fn is_forbidden(text: &str) -> bool {
    text.contains("API Error: 403") && !text.to_lowercase().contains("revoked")
}

/// Whether an error Claude Code calls `rate_limit` is a spend limit or a disabled allocation that someone has to
/// change: its text says so, and no window of the plan resets. The `overage` window's own reset is the monthly one, up
/// to a month away, so it doesn't count: the limit is `Quota`, without a `resets_at`.
fn is_spend_limit_error(text: &str, data: Option<&Value>) -> bool {
    let limit = data.and_then(|data| data.get("rateLimit"));
    let window = limit.and_then(|limit| limit.get("rateLimitType")).and_then(Value::as_str);
    let plan_resets = window.is_some_and(|window| window != "overage") && limit.and_then(|limit| limit.get("resetsAt")).and_then(unix_time).is_some();
    !plan_resets && kind_of_limit(&lowercase(text)) == Some(FailureKind::Quota)
}

/// claude-agent-acp's `data.errorKind`: Claude Code's assistant message error, or the adapter's own.
fn kind_of_error_kind(error_kind: &str) -> Option<FailureKind> {
    Some(match error_kind {
        "rate_limit" => FailureKind::RateLimited,
        "billing_error" | "account_on_hold" => FailureKind::Quota,
        "authentication_failed" | "oauth_org_not_allowed" => FailureKind::AuthRequired,
        "overloaded" | "server_error" => FailureKind::Overloaded,
        "max_output_tokens" => FailureKind::ContextExhausted,
        "transport_lost" | "worker_shutdown" => FailureKind::Transport,
        "unknown" => return None,
        _ => FailureKind::Other,
    })
}

/// codex-acp's `data.codexErrorInfo`: Codex's error code, a string or `{"<code>": {"httpStatusCode": …}}`. The kinds
/// follow codex-acp 2.6.0's own categories, except that its usage limit (`quota_exhausted` there) resets at the time its
/// text names, so it is `RateLimited`. 2.15.0 sends no `codexErrorInfo`: a limit is `QUOTA_EXCEEDED`, else the text.
fn kind_of_codex_error_info(info: &Value) -> Option<FailureKind> {
    let (code, details) = match info {
        Value::String(code) => (code.as_str(), None),
        Value::Object(map) => map.iter().next().map(|(code, details)| (code.as_str(), Some(details)))?,
        _ => return None,
    };
    match details.and_then(|details| details.get("httpStatusCode")).and_then(Value::as_i64) {
        Some(429) => return Some(FailureKind::RateLimited),
        Some(401) => return Some(FailureKind::AuthRequired),
        _ => {}
    }
    Some(match code {
        "usageLimitExceeded" | "rateLimitExceeded" => FailureKind::RateLimited,
        "sessionBudgetExceeded" => FailureKind::Quota,
        "unauthorized" => FailureKind::AuthRequired,
        "serverOverloaded" | "internalServerError" => FailureKind::Overloaded,
        "contextWindowExceeded" => FailureKind::ContextExhausted,
        "httpConnectionFailed" | "responseStreamConnectionFailed" | "responseStreamDisconnected" | "responseTooManyFailedAttempts" => FailureKind::Transport,
        "other" => return None,
        _ => FailureKind::Other,
    })
}

/// Texts that name a kind, lowercase, checked in this order.
const TEXTS: &[(FailureKind, &[&str])] = &[
    (
        FailureKind::AuthRequired,
        &[
            "not logged in",
            "run /login",
            "authentication required",
            "authentication_failed",
            "failed to authenticate",
            "invalid_api_key",
            "invalid api key",
            "unauthorized",
            // Copilot 1.0.129: `Authentication failed with provider at … (HTTP 401).`; its 403 stays `Other`.
            "(http 401)",
            "authorization error. your credentials may be expired",
        ],
    ),
    (FailureKind::Quota, &["insufficient_quota", "exceeded your current quota", "credit balance", "out of credits", "billing"]),
    (
        FailureKind::RateLimited,
        &[
            "usage limit",
            "hit your limit",
            "-hour limit",
            "weekly limit",
            "rate limit",
            "rate_limit",
            "too many requests",
            "status 429",
            "resource_exhausted",
            "resource exhausted",
            "quota exhausted",
            "exhausted your capacity",
            "third-party quota reached",
            "individual quota reached",
            "exhausted your quota on this model",
            "request rejected (429)",
        ],
    ),
    (
        FailureKind::Overloaded,
        &[
            "overloaded",
            "status 529",
            "status 503",
            "unexpected status 5",
            "internal server error",
            // Codex's own texts (acp_map::LAST_PARAGRAPH_FAILURES); a 429 retry limit is rate_limited above.
            "at capacity",
            "high demand",
            "capacity is unavailable",
            "capacity unavailable",
            "exceeded retry limit",
            // Claude Code's docs, as below.
            "server error mid-response",
            "is experiencing high load",
            // A Claude apps gateway that can't read its spend records.
            "spend limit unavailable",
        ],
    ),
    (FailureKind::ContextExhausted, &["prompt is too long", "context_length_exceeded", "context window", "maximum context length"]),
    (
        FailureKind::Transport,
        &[
            "stream disconnected before completion",
            "failed native model http request",
            "capierror: connection error",
            // Claude Code 2.1.357; its certificate errors (`Unable to connect to API: SSL …`) stay `Other`.
            "api error: connection refused",
            "api error: no internet route",
            "api error: can't reach the api server",
            // Claude Code's docs (code.claude.com/docs/en/errors), once its own retries are used up.
            "connection lost mid-response",
            "connection lost before a response was produced",
            "connection lost while your computer was asleep",
            "your computer went to sleep mid-response",
            "your computer went to sleep before a response was produced",
            "request timed out",
            "no response from api",
            "stream idle timeout",
            "connection dropped (",
            "the response stopped arriving",
            "part of the response never arrived",
            "the response stalled before a response was produced",
            // T3 Code; with `: <reason>.` instead of the full stop, a retry fails the same way.
            "provider event stream closed unexpectedly.",
            // T3 Code: `Claude sent nothing for 10 minutes. The API or …`.
            "the api or a gateway in front of it is not responding",
        ],
    ),
];

/// The sentence of a lowercase text that starts by naming the limit the account hit (`you've hit your session limit`,
/// `you've hit your team's shared budget`). A `.` before a digit is a version's (`opus 5.5 limit`), not its end.
pub(crate) fn limit_sentence(text: &str) -> Option<&str> {
    let rest = ["you've hit your ", "you've reached your "].iter().find_map(|start| text.strip_prefix(start))?;
    let end = rest.char_indices().find(|&(at, c)| c == '\u{b7}' || (c == '.' && !rest[at + 1..].starts_with(|next: char| next.is_ascii_digit())));
    let sentence = &rest[..end.map_or(rest.len(), |(at, _)| at)];
    (sentence.contains("limit") || sentence.contains("shared budget")).then_some(sentence)
}

/// A cap that a Claude apps gateway's operator (Claude Code's docs) or the organization's admin set: with a reset it is
/// a limit to wait for, without one only they can change it.
fn kind_of_admin_cap(lower: &str) -> Option<FailureKind> {
    let (_, rest) = ADMIN_CAPS.iter().find_map(|cap| lower.split_once(cap))?;
    Some(if rest.contains("resets ") { FailureKind::RateLimited } else { FailureKind::Quota })
}

/// Lowercase texts of [`kind_of_admin_cap`]: two of the gateway's, then Claude Code 2.1.358's for an organization that
/// gives the account no usage (its `overageDisabledReason` is `member_zero_credit_limit` and the like).
const ADMIN_CAPS: &[&str] = &[
    "spend limit reached",
    "exceeds your group's budget",
    "your usage allocation has been disabled",
    "your group's usage limit is set to $0",
    "your seat type doesn't include usage credits",
    "this service is disabled for your org",
];

/// Whether a [`limit_sentence`] names a limit on spending, which someone has to raise. Claude Code says `individual usage
/// limit` for `individual spend limit` on usage-based billing; Codex's `usage limit` is a plan's, which resets.
fn is_spend_limit(limit: &str) -> bool {
    ["spend limit", "shared budget", "individual usage limit", "monthly usage limit"].iter().any(|name| limit.contains(name))
}

/// `text` as the text rules read it: lowercase, with plain apostrophes.
fn lowercase(text: &str) -> String {
    text.to_lowercase().replace('\u{2019}', "'")
}

/// The kind of the limit a lowercase text says was hit, if it names one.
fn kind_of_limit(lower: &str) -> Option<FailureKind> {
    if let Some((at, limit)) = lower.match_indices("you've ").find_map(|(at, _)| Some((at, limit_sentence(&lower[at..])?))) {
        // A plan's window that ran out too gives access back when it resets, without anyone raising the limit.
        return Some(if is_spend_limit(limit) && !lower[at..].contains("resets ") { FailureKind::Quota } else { FailureKind::RateLimited });
    }
    kind_of_admin_cap(lower)
}

/// The limit a text says was hit wins over other words in it (`· /usage-credits to adjust your monthly spend limit`),
/// and [`TEXTS`] win over an HTTP status (a 429 for `insufficient_quota` has no reset to wait for).
fn kind_of_text(text: &str) -> FailureKind {
    let lower = lowercase(text);
    if let Some(kind) = kind_of_limit(&lower) {
        return kind;
    }
    let named = TEXTS.iter().find(|(_, texts)| texts.iter().any(|t| lower.contains(t))).map(|(kind, _)| *kind);
    named.or_else(|| kind_of_http_status(&lower)).unwrap_or_default()
}

/// The HTTP status in Copilot's `… retried 5 times (…) Last error: 503 …` (1.0.129; older versions: `CAPIError: 503 …`)
/// or Claude Code's `API Error: 503 …`.
fn kind_of_http_status(lower: &str) -> Option<FailureKind> {
    let (_, error) = lower.split_once("last error: ").or_else(|| lower.split_once("api error: "))?;
    match error.strip_prefix("capierror: ").unwrap_or(error).split(|c: char| !c.is_ascii_digit()).next()?.parse::<u16>().ok()? {
        401 => Some(FailureKind::AuthRequired),
        429 => Some(FailureKind::RateLimited),
        500..=599 => Some(FailureKind::Overloaded),
        _ => None,
    }
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Seconds from a relative `"Resets in <duration>"` phrase such as Antigravity's `"Resets in 3h51m10s."`,
/// `"Resets in 45m10s."`, `"Resets in 30s."`, or `"resets in 31h 5m."`.
pub(crate) fn parse_resets_in_secs(text: &str) -> Option<u64> {
    let lower = text.to_lowercase();
    let mut rest = lower.split("resets in ").nth(1)?.trim_start();
    let mut total: u64 = 0;
    let mut matched = false;
    while !rest.is_empty() {
        let digit_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if digit_end == 0 {
            break;
        }
        let count: u64 = rest[..digit_end].parse().ok()?;
        let after_digits = rest[digit_end..].trim_start();
        let unit = [
            ("days", 86_400_u64),
            ("day", 86_400),
            ("d", 86_400),
            ("hours", 3_600),
            ("hour", 3_600),
            ("hrs", 3_600),
            ("hr", 3_600),
            ("h", 3_600),
            ("minutes", 60),
            ("minute", 60),
            ("mins", 60),
            ("min", 60),
            ("m", 60),
            ("seconds", 1),
            ("second", 1),
            ("secs", 1),
            ("sec", 1),
            ("s", 1),
        ]
        .into_iter()
        .find_map(|(suffix, secs)| {
            let tail = after_digits.strip_prefix(suffix)?;
            (!tail.chars().next().is_some_and(|c| c.is_ascii_alphabetic())).then_some((secs, tail))
        });
        let Some((factor, tail)) = unit else {
            break;
        };
        total = total.checked_add(count.checked_mul(factor)?)?;
        matched = true;
        rest = tail.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
    }
    (matched && total > 0).then_some(total)
}

fn resets_in_text(text: &str, now_secs: u64) -> Option<String> {
    let secs = parse_resets_in_secs(text)?;
    Some(format_rfc3339(now_secs.checked_add(secs)?, 0))
}

/// Unix seconds (or milliseconds, which some adapters send) as RFC 3339.
fn unix_time(value: &Value) -> Option<String> {
    let number = value.as_f64().filter(|n| *n > 0.0)?;
    let secs = if number > 1e12 { number / 1000.0 } else { number };
    Some(format_rfc3339(secs as u64, 0))
}

/// `_claude/rateLimit` (Claude Code's `rate_limit_event`) as a [`crate::event::RateLimit`]. Claude Code sends the
/// used share at the top level only with a warning; otherwise it is in `unifiedWindows[<rateLimitType>]` (HARN-55).
pub fn rate_limit(info: &Value) -> Option<crate::event::RateLimit> {
    let status = info.get("status").and_then(Value::as_str)?.to_string();
    let window = info.get("rateLimitType").and_then(Value::as_str).map(str::to_string);
    let utilization =
        info.get("utilization").and_then(Value::as_f64).or_else(|| info.get("unifiedWindows")?.get(window.as_deref()?)?.get("utilization")?.as_f64());
    Some(crate::event::RateLimit { status, window, resets_at: info.get("resetsAt").and_then(unix_time), utilization })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_error_data_gives_the_kind_and_the_reset() {
        let error = json!({"code": -32603, "message": "You've hit your limit · resets 3pm", "data": {"errorKind": "rate_limit", "rateLimit": {"status": "rejected", "resetsAt": 1_794_675_600, "rateLimitType": "five_hour"}}});
        let failure = Failure::from_acp_error(&error);
        assert_eq!(
            failure,
            Failure {
                error: "You've hit your limit · resets 3pm".into(),
                kind: FailureKind::RateLimited,
                resets_at: Some("2026-11-14T17:00:00.000Z".into()),
                retryable: true
            }
        );
        // Live, 2026-11-18: the error data held only the kind, no rateLimit.
        let live = Failure::from_acp_error(
            &json!({"code": -32603, "message": "Internal error: You've hit your 5-hour limit · resets 6pm (America/Los_Angeles)", "data": {"errorKind": "rate_limit"}}),
        );
        assert_eq!((live.kind, live.resets_at, live.retryable), (FailureKind::RateLimited, None, true));
        let auth = Failure::from_acp_error(&json!({"code": -32000, "message": "Authentication required"}));
        assert_eq!((auth.kind, auth.retryable), (FailureKind::AuthRequired, false));
        let billing = Failure::from_acp_error(&json!({"code": -32603, "message": "Credit balance is too low", "data": {"errorKind": "billing_error"}}));
        assert_eq!(billing.kind, FailureKind::Quota);
        // claude-agent-acp 0.118.1 (its quota-status.js `exceededError`): a rejected limit is code -32003, and
        // `data.resetsAt` is the full window that resets last, here the weekly one after the five-hour one.
        let weekly = Failure::from_acp_error(
            &json!({"code": -32003, "message": "You've hit your limit · resets 3pm", "data": {"poolId": "plan", "meterId": "seven_day", "resetsAt": "2026-11-18T09:00:00.000Z", "errorKind": "rate_limit", "rateLimit": {"status": "rejected", "resetsAt": 1_794_675_600, "rateLimitType": "five_hour"}}}),
        );
        assert_eq!((weekly.kind, weekly.resets_at.as_deref()), (FailureKind::RateLimited, Some("2026-11-18T09:00:00.000Z")));
        let no_reset = Failure::from_acp_error(
            &json!({"code": -32003, "message": "Quota exceeded", "data": {"errorKind": "rate_limit", "rateLimit": {"status": "rejected"}}}),
        );
        assert_eq!((no_reset.kind, no_reset.resets_at, no_reset.retryable), (FailureKind::RateLimited, None, true));
        // A 403 is a refused request that a sign-in doesn't fix, unless the token was revoked (claude-agent-acp #1818).
        let refused = |text: &str| Failure::from_acp_error(&json!({"code": -32603, "message": text, "data": {"errorKind": "authentication_failed"}})).kind;
        assert_eq!(refused("Failed to authenticate. API Error: 403 Attention Required! | Cloudflare"), FailureKind::Other);
        assert_eq!(refused("Failed to authenticate. API Error: 403 OAuth token revoked. Please log in again."), FailureKind::AuthRequired);
        assert_eq!(refused("Failed to authenticate. API Error: 401 Invalid bearer token"), FailureKind::AuthRequired);
        // `unknown` and no data fall back to the text; a string `data` is the text.
        assert_eq!(Failure::from_acp_error(&json!({"code": -32603, "message": "Overloaded", "data": {"errorKind": "unknown"}})).kind, FailureKind::Overloaded);
        assert_eq!(Failure::from_acp_error(&json!({"code": -32603, "message": "Internal error", "data": "boom"})).error, "boom");
        // codex-acp 2.6.0, live 2026-11-16: the reason is in `data.message`, the kind in `data.codexErrorInfo`.
        let codex = Failure::from_acp_error(
            &json!({"code": -32603, "message": "Internal error", "data": {"message": "You've hit your usage limit. Upgrade to Pro or try again at Nov 21st, 2026 9:36 PM.", "codexErrorInfo": "usageLimitExceeded"}}),
        );
        assert_eq!(
            (codex.error.as_str(), codex.kind, codex.retryable),
            ("You've hit your usage limit. Upgrade to Pro or try again at Nov 21st, 2026 9:36 PM.", FailureKind::RateLimited, true)
        );
        let codex_kind =
            |info: Value| Failure::from_acp_error(&json!({"code": -32603, "message": "Internal error", "data": {"message": "x", "codexErrorInfo": info}})).kind;
        assert_eq!(codex_kind(json!("contextWindowExceeded")), FailureKind::ContextExhausted);
        assert_eq!(codex_kind(json!({"responseStreamDisconnected": {"httpStatusCode": null}})), FailureKind::Transport);
        assert_eq!(codex_kind(json!({"httpConnectionFailed": {"httpStatusCode": 429}})), FailureKind::RateLimited);
        assert_eq!(codex_kind(json!("other")), FailureKind::Other);
        assert_eq!(codex_kind(json!("cyberPolicy")), FailureKind::Other);
        // codex-acp 2.15.0 (its dist/index.js `QuotaExceededError`): code -32003, the text as the message, and for a
        // usage limit the exhausted meter with its reset time; a spend limit has no data.
        let usage = Failure::from_acp_error(
            &json!({"code": -32003, "message": "You've hit your usage limit. Upgrade to Pro or try again at Dec 21st, 2026 9:36 PM.", "data": {"poolId": "codex", "meterId": "weekly", "resetsAt": "2026-12-21T21:36:00.000Z"}}),
        );
        assert_eq!((usage.kind, usage.retryable, usage.resets_at.as_deref()), (FailureKind::RateLimited, true, Some("2026-12-21T21:36:00.000Z")));
        let spend = Failure::from_acp_error(&json!({"code": -32003, "message": "Your organization has reached its monthly spend limit."}));
        assert_eq!((spend.kind, spend.retryable), (FailureKind::Quota, false));
        let told = Failure::from_acp_error(&json!({"code": -32603, "message": "x", "data": {"errorKind": "invalid_request", "retryable": true}}));
        assert_eq!((told.kind, told.retryable), (FailureKind::Other, true));
    }

    #[test]
    fn a_claude_spend_limit_sent_as_a_rate_limit_is_quota() {
        // Claude Code 2.1.358 against a mock 429 (2026-12-26), as claude-agent-acp 0.118.1 passes it on: the kind is
        // `rate_limit` for a spend limit too, and the `overage` window's reset is the monthly one.
        let failure = |text: &str, window: &str| {
            Failure::from_acp_error(
                &json!({"code": -32003, "message": text, "data": {"resetsAt": "2027-01-05T00:59:24.000Z", "errorKind": "rate_limit", "rateLimit": {"status": "rejected", "resetsAt": 1_799_197_164, "rateLimitType": window}}}),
            )
        };
        let without_window =
            |text: &str| Failure::from_acp_error(&json!({"code": -32603, "message": format!("Internal error: {text}"), "data": {"errorKind": "rate_limit"}}));
        let quota = (FailureKind::Quota, None, false);
        let reset = (FailureKind::RateLimited, Some("2027-01-05T00:59:24.000Z".to_string()), true);
        let parts = |failure: Failure| (failure.kind, failure.resets_at, failure.retryable);

        let spend = "You've hit your org's monthly spend limit · ask your admin to raise it at https://claude.ai/admin-settings/usage";
        for text in [spend, "You've hit your individual usage limit · ask your admin for a higher limit", "You've hit your team's shared budget"] {
            assert_eq!(parts(failure(text, "overage")), quota, "{text}");
            assert_eq!(parts(without_window(text)), quota, "{text}");
        }
        // An allocation of zero, by its `overageDisabledReason`: only an admin can change it.
        let disabled = "Your usage allocation has been disabled by your admin · ask your admin for a higher limit";
        for text in [
            disabled,
            "Your group's usage limit is set to $0 · ask your admin for a higher limit",
            "Your seat type doesn\u{2019}t include usage credits",
            "This service is disabled for your org",
        ] {
            assert_eq!(parts(failure(text, "overage")), quota, "{text}");
            assert_eq!(parts(without_window(text)), quota, "{text}");
            assert_eq!(parts(Failure::from_text(text)), quota, "{text}");
            assert_eq!(parts(failure(text, "five_hour")), reset, "{text}");
            let with_reset = format!("{text} · your weekly limit resets 3:45pm");
            assert_eq!(parts(failure(&with_reset, "five_hour")), reset, "{with_reset}");
            assert_eq!(parts(Failure::from_text(with_reset)), (FailureKind::RateLimited, None, true), "{text}");
        }
        assert_eq!(parts(without_window("API Error: Server is temporarily limiting requests (not your usage limit) · spend limit reached")), quota);

        // A plan's window that ran out gives access back when it resets, whether the text or only the data names it.
        let with_reset = format!("{spend} · your 5-hour limit resets 6:59pm (America/Los_Angeles)");
        assert_eq!(parts(failure(&with_reset, "five_hour")), reset);
        assert_eq!(parts(failure(spend, "five_hour")), reset);
        assert_eq!(parts(without_window(&with_reset)), (FailureKind::RateLimited, None, true));

        // Any other text keeps the kind and the reset, also one that alone would give another kind.
        for text in ["You've hit your limit · resets Jan 5, 2027 at 4:59pm (America/Los_Angeles)", "Quota exceeded", "check your billing", "Overloaded"] {
            assert_eq!(parts(failure(text, "overage")), reset, "{text}");
        }
    }

    #[test]
    fn texts_give_a_kind() {
        let cases = [
            ("You've hit your usage limit. Upgrade to Pro or try again at Nov 15th, 2026 9:30 AM.", FailureKind::RateLimited),
            ("You've hit your limit · resets 3pm (Europe/Berlin)", FailureKind::RateLimited),
            ("You've hit your 5-hour limit · resets 6pm (America/Los_Angeles)", FailureKind::RateLimited),
            ("Claude API rate limit reached", FailureKind::RateLimited),
            ("Not logged in · Please run /login", FailureKind::AuthRequired),
            ("unexpected status 429 Too Many Requests", FailureKind::RateLimited),
            ("insufficient_quota: You exceeded your current quota", FailureKind::Quota),
            ("API Error: 529 Overloaded", FailureKind::Overloaded),
            ("Prompt is too long", FailureKind::ContextExhausted),
            ("Selected model is at capacity. Please try a different model.", FailureKind::Overloaded),
            ("We\u{2019}re currently experiencing high demand, which may cause temporary errors.", FailureKind::Overloaded),
            ("Policy-restricted capacity is unavailable. Please try again later.", FailureKind::Overloaded),
            ("Flex capacity unavailable.", FailureKind::Overloaded),
            ("exceeded retry limit, last status: 502 Bad Gateway", FailureKind::Overloaded),
            ("exceeded retry limit, last status: 429 Too Many Requests", FailureKind::RateLimited),
            ("RESOURCE_EXHAUSTED: You have exhausted your capacity on this model. Your quota will reset after 4h32m.", FailureKind::RateLimited),
            ("Model quota exhausted. Try again later.", FailureKind::RateLimited),
            (
                "\n⚠ Third-party quota reached. Please switch to Gemini models or upgrade your subscription to increase your limits. Resets in 3h51m10s.\n",
                FailureKind::RateLimited,
            ),
            ("⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h20m42s.", FailureKind::RateLimited),
            ("⚠ You have exhausted your quota on this model.", FailureKind::RateLimited),
            ("stream disconnected before completion: error sending request", FailureKind::Transport),
            ("model_not_found", FailureKind::Other),
            ("Error: Authentication failed with provider at http://127.0.0.1:54242/v1 (HTTP 401).", FailureKind::AuthRequired),
            ("Error: Authentication failed with provider at http://127.0.0.1:54242/v1 (HTTP 403).", FailureKind::Other),
            ("Error: 400 mock failure 400", FailureKind::Other),
            ("You've hit your session limit · resets 6pm", FailureKind::RateLimited),
            ("You\u{2019}ve hit your Opus limit · resets 6pm", FailureKind::RateLimited),
            ("the T3 Code thread's run ended with status 'failed': You've hit your session limit · resets 6pm", FailureKind::RateLimited),
            ("You've hit your session limit · resets 6pm · /usage-credits to adjust your monthly spend limit", FailureKind::RateLimited),
            ("You've reached your spend limit", FailureKind::Quota),
            ("You've hit your monthly spend limit · /usage-credits to raise it", FailureKind::Quota),
            ("API Error: 401 {\"type\":\"error\"}: no", FailureKind::AuthRequired),
            ("API Error: 403 {\"type\":\"error\"}: no", FailureKind::Other),
            ("API Error: 429 {\"type\":\"error\"}: slow down", FailureKind::RateLimited),
            ("API Error: 429: slow down", FailureKind::RateLimited),
            ("API Error: 429 insufficient_quota: pay first", FailureKind::Quota),
            ("API Error: 502 Bad gateway: upstream", FailureKind::Overloaded),
            ("API Error: 503 upstream connect error: reset", FailureKind::Overloaded),
            ("Error: Authorization error. Your credentials may be expired or invalid.", FailureKind::AuthRequired),
            ("Provider error: API Error: Connection refused — a firewall or proxy may be blocking it (ECONNREFUSED)", FailureKind::Transport),
            ("API Error: No internet route — check your connection or VPN (ENETUNREACH)", FailureKind::Transport),
            ("API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)", FailureKind::Transport),
            ("API Error: Connection lost mid-response. The response above may be incomplete.", FailureKind::Transport),
            ("API Error: Your computer went to sleep mid-response. The response above may be incomplete.", FailureKind::Transport),
            ("Connection lost before a response was produced. Try again.", FailureKind::Transport),
            ("Your computer went to sleep before a response was produced. Try again.", FailureKind::Transport),
            ("Connection lost while your computer was asleep", FailureKind::Transport),
            (
                "Provider error: The provider event stream closed unexpectedly. Retry the turn; if it keeps failing, check the provider and server logs.",
                FailureKind::Transport,
            ),
            // Claude Code's docs (code.claude.com/docs/en/errors).
            ("Request timed out", FailureKind::Transport),
            ("Request timed out. Check your internet connection and proxy settings", FailureKind::Transport),
            (
                "API Error: No response from API (waited 3m, then 10m on the retry). If a proxy or gateway on your network holds responses until they complete, raise API_TIMEOUT_MS or CLAUDE_STREAM_FIRST_BYTE_TIMEOUT_MS to wait longer.",
                FailureKind::Transport,
            ),
            ("API Error: Stream idle timeout - no chunks received", FailureKind::Transport),
            ("Connection dropped (ECONNRESET)", FailureKind::Transport),
            ("API Error: The response stopped arriving. The response above may be incomplete.", FailureKind::Transport),
            ("API Error: Part of the response never arrived. The response above may be incomplete.", FailureKind::Transport),
            ("The response stalled before a response was produced", FailureKind::Transport),
            ("API Error: Server error mid-response. The response above may be incomplete.", FailureKind::Overloaded),
            ("Opus is experiencing high load, please use /model to switch to Sonnet", FailureKind::Overloaded),
            ("Opus is experiencing high load. Switch to Sonnet.", FailureKind::Overloaded),
            (
                "API Error: Request rejected (429) · this may be a temporary capacity issue. If it persists, check https://status.claude.com.",
                FailureKind::RateLimited,
            ),
            ("You've hit your team's shared budget · ask your admin to raise it at https://claude.ai/admin-settings/usage", FailureKind::Quota),
            // Usage-based billing says `usage limit` for `spend limit`; Codex's `usage limit` has no word before it.
            ("You've hit your individual usage limit", FailureKind::Quota),
            ("You've hit your individual usage limit · ask your admin for a higher limit", FailureKind::Quota),
            ("You've hit your org's monthly usage limit · visit https://claude.ai/admin-settings/usage to raise it", FailureKind::Quota),
            ("You've hit your usage limit for GPT-6.1-Sol. Switch to another model now.", FailureKind::RateLimited),
            // The plan's window ran out too: access returns when it resets.
            ("You've hit your monthly spend limit · your session limit resets 3:45pm", FailureKind::RateLimited),
            ("You've hit your individual usage limit · your weekly limit resets 3:45pm", FailureKind::RateLimited),
            ("You've hit your team's shared budget · your session limit resets 3:45pm", FailureKind::RateLimited),
            // The gateway couldn't read its spend records; it usually clears on its own.
            ("spend limit unavailable", FailureKind::Overloaded),
            ("API Error: 429 spend limit unavailable", FailureKind::Overloaded),
            // A gateway's cap: a date means that it resets, none that only its operator can raise it.
            ("spend limit reached · resets Dec 1", FailureKind::RateLimited),
            ("API Error: 429 spend limit reached (daily; resets 2026-08-09 00:00 UTC)", FailureKind::RateLimited),
            ("spend limit reached", FailureKind::Quota),
            (
                "This request exceeds your group's budget. Ask your organization's admins to raise it, or try again after it resets on November 1 at 00:00 UTC.",
                FailureKind::RateLimited,
            ),
            // Made up: the docs show a limit's model without its version.
            ("You've hit your Opus 5.5 limit · resets 3:45pm", FailureKind::RateLimited),
            ("You've reached your version 2.0 goal. The limit is unchanged.", FailureKind::Other),
            // T3 Code names a reason that a retry doesn't fix.
            ("Provider error: The provider event stream closed unexpectedly: an attachment could not be read. Retry the turn", FailureKind::Other),
            // T3 Code 0.1.18, when Claude's API doesn't answer.
            (
                "the T3 Code thread's run ended with status 'failed': Provider error: Claude sent nothing for 10 minutes. The API or a gateway in front of it is not responding.",
                FailureKind::Transport,
            ),
            ("Claude sent nothing for 25 minutes. The API or a gateway in front of it is not responding.", FailureKind::Transport),
            // T3 Code's watchdog for a silent agent names no cause: a stuck tool would get stuck again.
            (
                "Provider error: Codex sent nothing for 10 minutes, so T3 Code stopped the turn and restarted the agent. Send a message to continue.",
                FailureKind::Other,
            ),
            // SIGTERM: something stopped the process, maybe on purpose.
            ("Provider error: Claude Code process exited with code 143.", FailureKind::Other),
            ("API Error: Unable to connect to API: SSL certificate hostname mismatch", FailureKind::Other),
        ];
        let copilot = [
            ("429 mock failure", FailureKind::RateLimited),
            ("503 mock failure", FailureKind::Overloaded),
            ("CAPIError: 503 {\"error\":{\"type\":\"connection_error\"}}", FailureKind::Overloaded),
            ("CAPIError: 400 messages.2.content.1: unexpected `tool_use_id`", FailureKind::Other),
            ("Failed native model HTTP request: error sending request", FailureKind::Transport),
            ("CAPIError: Connection error.", FailureKind::Transport),
            ("Unknown error", FailureKind::Other),
        ];
        for (last_error, kind) in copilot {
            let text =
                format!("Error: Failed to get response from the AI model; retried 5 times (total retry wait time: 5.00 seconds) Last error: {last_error}");
            assert_eq!(Failure::from_text(&text).kind, kind, "{text}");
        }
        for (text, kind) in cases {
            assert_eq!(Failure::from_text(text).kind, kind, "{text}");
        }
    }

    #[test]
    fn parses_relative_resets_in_durations_into_resets_at() {
        assert_eq!(parse_resets_in_secs("Resets in 3h51m10s."), Some(3 * 3600 + 51 * 60 + 10));
        assert_eq!(parse_resets_in_secs("Resets in 1h20m42s."), Some(3600 + 20 * 60 + 42));
        assert_eq!(parse_resets_in_secs("Resets in 45m10s."), Some(45 * 60 + 10));
        assert_eq!(parse_resets_in_secs("Resets in 30s."), Some(30));
        assert_eq!(parse_resets_in_secs("Resets in 2h."), Some(7200));
        assert_eq!(parse_resets_in_secs("resets in 31h 5m."), Some(31 * 3600 + 5 * 60));
        assert_eq!(parse_resets_in_secs("Resets in 1d2h3m4s."), Some(86_400 + 7200 + 180 + 4));
        assert_eq!(parse_resets_in_secs("resets 6pm (America/Los_Angeles)"), None);
        assert_eq!(parse_resets_in_secs("Resets in 0s."), None);
        assert_eq!(resets_in_text("⚠ Individual quota reached. Resets in 1h20m42s.", 1_796_340_000).as_deref(), Some("2026-12-04T00:40:42.000Z"));
        let failure = Failure::from_text("⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h20m42s.");
        assert_eq!((failure.kind, failure.retryable), (FailureKind::RateLimited, true));
        assert!(failure.resets_at.is_some(), "{failure:?}");
    }

    #[test]
    fn claude_rate_limit_info_becomes_a_window() {
        let info = json!({"status": "allowed_warning", "resetsAt": 1_794_675_600, "rateLimitType": "seven_day", "utilization": 0.91});
        let limit = rate_limit(&info).unwrap();
        assert_eq!(limit.window.as_deref(), Some("seven_day"));
        assert_eq!(limit.resets_at.as_deref(), Some("2026-11-14T17:00:00.000Z"));
        assert_eq!(limit.utilization, Some(0.91));
        assert!(rate_limit(&json!({})).is_none());
    }

    #[test]
    fn claude_rate_limit_reads_utilization_from_unified_windows() {
        // claude-agent-acp 0.107.0 (Claude Code 2.1.323), 2026-12-06: no top-level utilization unless a warning.
        let info = json!({"status": "allowed", "resetsAt": 1_796_745_600, "rateLimitType": "seven_day", "overageStatus": "rejected", "isUsingOverage": false, "unifiedWindows": {"seven_day": {"utilization": 0.35, "resetsAt": 1_796_745_600, "status": "allowed"}}});
        assert_eq!(rate_limit(&info).unwrap().utilization, Some(0.35));
        let both =
            json!({"status": "allowed_warning", "rateLimitType": "seven_day", "utilization": 0.91, "unifiedWindows": {"seven_day": {"utilization": 0.35}}});
        assert_eq!(rate_limit(&both).unwrap().utilization, Some(0.91));
        let utilization = |info: Value| rate_limit(&info).unwrap().utilization;
        assert_eq!(utilization(json!({"status": "allowed", "rateLimitType": "seven_day"})), None);
        assert_eq!(utilization(json!({"status": "allowed", "rateLimitType": "seven_day", "unifiedWindows": "x"})), None);
        assert_eq!(utilization(json!({"status": "allowed", "rateLimitType": "seven_day", "unifiedWindows": {"five_hour": {"utilization": 0.2}}})), None);
        assert_eq!(utilization(json!({"status": "allowed", "rateLimitType": "seven_day", "unifiedWindows": {"seven_day": {"utilization": "35%"}}})), None);
        assert_eq!(utilization(json!({"status": "allowed", "unifiedWindows": {"seven_day": {"utilization": 0.35}}})), None);
    }
}
