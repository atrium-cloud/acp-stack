//! Inference-failure classifier for ACP agent JSON-RPC errors.
//!
//! Sanitization invariant: [`Classified`] carries only an enum, an
//! `Option<u16>`, and `&'static str` labels, so no secret text embedded in
//! `err.to_string()` can reach SQLite or events through this type.

use agent_client_protocol::Error as AcpError;

use crate::state::FailureClass;

/// Static reason categories, kept `&'static str` rather than raw upstream text
/// so the classifier is the only place that must vet text for safety.
pub mod reason {
    pub const RATE_LIMIT: &str = "rate_limit";
    pub const INTERNAL_SERVER_ERROR: &str = "internal_server_error";
    pub const BAD_GATEWAY: &str = "bad_gateway";
    pub const SERVICE_UNAVAILABLE: &str = "service_unavailable";
    pub const GATEWAY_TIMEOUT: &str = "gateway_timeout";
    pub const SERVER_OVERLOADED: &str = "server_overloaded";
    pub const CLIENT_ERROR: &str = "client_error";
    pub const UNKNOWN: &str = "unknown";
}

/// Roam's error codes, each with the HTTP status it stands for. A failure sent
/// inside a stream that already answered 200 carries the code alone.
const PROVIDER_CODES: &[(&str, u16)] = &[
    ("roam_invalid_request", 400),
    ("roam_context_length_exceeded", 400),
    ("roam_key_invalid", 401),
    ("roam_usage_exhausted", 402),
    ("roam_key_limit_reached", 403),
    ("roam_limit_reached", 403),
    ("roam_model_not_found", 404),
    ("roam_request_too_large", 413),
    ("roam_queue_full", 429),
    ("roam_server_error", 502),
    ("roam_model_unavailable", 503),
    ("roam_unavailable", 503),
];

/// Classifier output. Only `'static`/primitive fields, so no part of the
/// original error text can be transitively persisted by callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    /// Bucket for `prompts.failure_class` persistence.
    pub class: FailureClass,
    /// Parsed HTTP status code, when one could be located in the error string.
    pub status_code: Option<u16>,
    /// Stable, vetted reason label.
    pub reason_category: &'static str,
    /// The provider's own error code, when it is one of [`PROVIDER_CODES`].
    pub provider_code: Option<&'static str>,
}

impl Classified {
    fn unknown() -> Self {
        Self {
            class: FailureClass::AgentRequest,
            status_code: None,
            reason_category: reason::UNKNOWN,
            provider_code: None,
        }
    }
}

/// Classify an ACP error as an upstream-inference HTTP failure
/// (`Inference5xx`/`Inference4xx`) or `AgentRequest` for everything else.
pub fn classify(err: &AcpError) -> Classified {
    let rendered = err.to_string();
    if let Some((provider_code, status_code)) = leading_provider_code(&rendered) {
        return classify_status(status_code, Some(provider_code));
    }
    if let Some((status_code, body)) = split_api_error(&rendered) {
        return classify_status(status_code, body_provider_code(body));
    }
    match extract_status_code(&rendered) {
        Some(status_code) => classify_status(status_code, None),
        None => Classified::unknown(),
    }
}

fn classify_status(status_code: u16, provider_code: Option<&'static str>) -> Classified {
    if (500..600).contains(&status_code) || status_code == 529 {
        Classified {
            class: FailureClass::Inference5xx,
            status_code: Some(status_code),
            reason_category: reason_for(status_code),
            provider_code,
        }
    } else if (400..500).contains(&status_code) {
        Classified {
            class: FailureClass::Inference4xx,
            status_code: Some(status_code),
            reason_category: reason_for(status_code),
            provider_code,
        }
    } else {
        Classified::unknown()
    }
}

fn reason_for(status_code: u16) -> &'static str {
    match status_code {
        429 => reason::RATE_LIMIT,
        500 => reason::INTERNAL_SERVER_ERROR,
        502 => reason::BAD_GATEWAY,
        503 => reason::SERVICE_UNAVAILABLE,
        504 => reason::GATEWAY_TIMEOUT,
        529 => reason::SERVER_OVERLOADED,
        code if (400..500).contains(&code) => reason::CLIENT_ERROR,
        _ => reason::UNKNOWN,
    }
}

fn known_provider_code(candidate: &str) -> Option<(&'static str, u16)> {
    PROVIDER_CODES
        .iter()
        .copied()
        .find(|(code, _)| *code == candidate)
}

/// The code of a failure Pi received mid-stream, rendered `<code>: <message>`.
fn leading_provider_code(rendered: &str) -> Option<(&'static str, u16)> {
    let (candidate, _) = rendered.split_once(':')?;
    known_provider_code(candidate)
}

/// Pi's rendering of an HTTP refusal, `<provider> API error (<status>): <body>`,
/// as the status and the body. The provider must be a plain name opening the
/// message, so the same words quoted inside a body never match.
fn split_api_error(rendered: &str) -> Option<(u16, &str)> {
    let (provider, rest) = rendered.split_once(" API error (")?;
    let is_name = !provider.is_empty()
        && provider.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, ' ' | '-' | '_' | '.' | '/')
        });
    let (status, body) = rest.split_once("):")?;
    if !is_name || status.len() != 3 {
        return None;
    }
    Some((parse_status_at(status)?, body))
}

/// The known `code` of the JSON error object a refusal's body holds, after the
/// status Pi repeats when the object has no message.
fn body_provider_code(body: &str) -> Option<&'static str> {
    let body = body.trim_start();
    let object = match leading_status_code(body) {
        Some(_) => body[3..].trim_start(),
        None => body,
    };
    // Reads one value, so text following the object does not hide its code.
    let error = serde_json::Deserializer::from_str(object)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    known_provider_code(error.get("code")?.as_str()?).map(|(code, _)| code)
}

/// First plausible 3-digit status code (400..600) leading the message, preceded
/// by a recognizable prefix word, or followed by a canonical reason phrase; the
/// required context is what keeps timestamps and ids from matching.
fn extract_status_code(rendered: &str) -> Option<u16> {
    // The SDK's own leading status outranks any prefix or phrase quoted in the
    // body that follows it.
    if let Some(code) = leading_status_code(rendered) {
        return Some(code);
    }

    let lower = rendered.to_ascii_lowercase();

    const PREFIX_PATTERNS: &[&str] = &[
        "status code:",
        "status code ",
        "status:",
        "status ",
        "http/1.0 ",
        "http/1.1 ",
        "http/2.0 ",
        "http/2 ",
        "http/3 ",
        "http ",
    ];
    for prefix in PREFIX_PATTERNS {
        let mut search_from = 0usize;
        while let Some(found) = lower[search_from..].find(prefix) {
            let after = search_from + found + prefix.len();
            if let Some(code) = parse_status_at(&rendered[after..]) {
                return Some(code);
            }
            search_from = after;
        }
    }

    // Most providers ship these phrases verbatim in `error.message`.
    const REASON_PHRASES: &[(&str, u16)] = &[
        ("too many requests", 429),
        ("internal server error", 500),
        ("bad gateway", 502),
        ("service unavailable", 503),
        ("gateway timeout", 504),
    ];
    for (phrase, default_code) in REASON_PHRASES {
        if let Some(found) = lower.find(phrase) {
            // Prefer a 3-digit code immediately before the phrase; otherwise
            // fall back to the phrase's canonical mapping.
            let window_start = found.saturating_sub(6);
            let window = &rendered[window_start..found];
            if let Some(code) = trailing_status_code(window) {
                return Some(code);
            }
            return Some(*default_code);
        }
    }

    None
}

/// A status the message opens with, as SDKs that pass provider errors through
/// render them: `403 status code (no body)`, `401 <message>`, `401: <body>`.
/// Anchored at the start and delimited by whitespace or a colon, so a number
/// inside a message or glued to a unit (`500ms`) never matches.
fn leading_status_code(rendered: &str) -> Option<u16> {
    let trimmed = rendered.trim_start();
    let code = parse_status_at(trimmed)?;
    // `parse_status_at` matched exactly three ASCII digits, so byte 3 is a char boundary.
    match trimmed[3..].chars().next() {
        Some(':') => Some(code),
        Some(delimiter) if delimiter.is_whitespace() => Some(code),
        _ => None,
    }
}

/// Parse a 3-digit code (400..600) from the head of a slice. The digit run
/// must be exactly 3 long: `5031` is not status 503.
fn parse_status_at(slice: &str) -> Option<u16> {
    let trimmed = slice.trim_start();
    let digits: String = trimmed
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    if digits.len() != 3 {
        return None;
    }
    let head: u16 = digits.parse().ok()?;
    if (400..600).contains(&head) {
        Some(head)
    } else {
        None
    }
}

/// Parse a 3-digit code (400..600) from the tail of a short text window.
fn trailing_status_code(window: &str) -> Option<u16> {
    let trimmed = window.trim_end();
    let digits: String = trimmed
        .chars()
        .rev()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if digits.len() != 3 {
        return None;
    }
    let code: u16 = digits.parse().ok()?;
    if (400..600).contains(&code) {
        Some(code)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::FailureClass;

    fn make_error(message: &str) -> AcpError {
        AcpError::new(-32000, message.to_owned())
    }

    #[test]
    fn classifies_named_5xx_statuses() {
        let cases: &[(&str, u16, &str)] = &[
            (
                "internal error: HTTP 500",
                500,
                reason::INTERNAL_SERVER_ERROR,
            ),
            ("status: 502 Bad Gateway", 502, reason::BAD_GATEWAY),
            ("status code 503", 503, reason::SERVICE_UNAVAILABLE),
            ("HTTP/1.1 504 Gateway Timeout", 504, reason::GATEWAY_TIMEOUT),
            ("status: 529", 529, reason::SERVER_OVERLOADED),
        ];
        for (message, expected_code, expected_reason) in cases {
            let result = classify(&make_error(message));
            assert_eq!(
                result.class,
                FailureClass::Inference5xx,
                "case `{message}` must classify as Inference5xx"
            );
            assert_eq!(result.status_code, Some(*expected_code), "case `{message}`");
            assert_eq!(result.reason_category, *expected_reason, "case `{message}`");
        }
    }

    #[test]
    fn classifies_429_as_rate_limit_4xx() {
        let cases = &[
            "status: 429",
            "429 Too Many Requests",
            "HTTP/1.1 429",
            "received status code 429 from upstream",
        ];
        for message in cases {
            let result = classify(&make_error(message));
            assert_eq!(
                result.class,
                FailureClass::Inference4xx,
                "case `{message}` must classify as Inference4xx"
            );
            assert_eq!(result.status_code, Some(429), "case `{message}`");
            assert_eq!(
                result.reason_category,
                reason::RATE_LIMIT,
                "case `{message}`"
            );
        }
    }

    #[test]
    fn classifies_other_4xx_as_client_error() {
        let result = classify(&make_error("status: 418 I'm a teapot"));
        assert_eq!(result.class, FailureClass::Inference4xx);
        assert_eq!(result.status_code, Some(418));
        assert_eq!(result.reason_category, reason::CLIENT_ERROR);
    }

    #[test]
    fn defaults_to_agent_request_unknown_when_no_status_present() {
        let result = classify(&make_error("connection refused"));
        assert_eq!(result.class, FailureClass::AgentRequest);
        assert_eq!(result.status_code, None);
        assert_eq!(result.reason_category, reason::UNKNOWN);
    }

    #[test]
    fn ignores_two_xx_and_three_xx_codes() {
        let result = classify(&make_error("status: 200 OK"));
        assert_eq!(result.class, FailureClass::AgentRequest);
        assert_eq!(result.status_code, None);
        assert_eq!(result.reason_category, reason::UNKNOWN);
    }

    #[test]
    fn does_not_leak_url_or_secret_into_reason_category() {
        // Sanitization invariant: even when the SDK error embeds a URL with a
        // query-string secret, only the vetted `'static` label surfaces.
        let message = "upstream call to https://api.openai.com/v1/chat?key=sk-secret returned status: 503 Service Unavailable";
        let result = classify(&make_error(message));
        assert_eq!(result.class, FailureClass::Inference5xx);
        assert_eq!(result.status_code, Some(503));
        let allowed: &[&str] = &[
            reason::RATE_LIMIT,
            reason::INTERNAL_SERVER_ERROR,
            reason::BAD_GATEWAY,
            reason::SERVICE_UNAVAILABLE,
            reason::GATEWAY_TIMEOUT,
            reason::SERVER_OVERLOADED,
            reason::CLIENT_ERROR,
            reason::UNKNOWN,
        ];
        assert!(
            allowed.contains(&result.reason_category),
            "reason_category must be one of the allowed static labels"
        );
        assert!(!result.reason_category.contains("openai"));
        assert!(!result.reason_category.contains("sk-secret"));
    }

    #[test]
    fn classifies_a_status_leading_a_passed_through_sdk_error() {
        // The shapes pi relays verbatim: the openai SDK's `<status> <message>`
        // and bodiless form, and pi-ai's `<status>: <body>`.
        let cases: &[(&str, FailureClass, u16, &str)] = &[
            (
                "403 status code (no body)",
                FailureClass::Inference4xx,
                403,
                reason::CLIENT_ERROR,
            ),
            (
                "401 Incorrect API key provided: sk-test-secret.",
                FailureClass::Inference4xx,
                401,
                reason::CLIENT_ERROR,
            ),
            (
                r#"401: {"error":{"message":"No auth credentials found","code":401}}"#,
                FailureClass::Inference4xx,
                401,
                reason::CLIENT_ERROR,
            ),
            (
                "404 The model `gpt-9` does not exist or you do not have access to it.",
                FailureClass::Inference4xx,
                404,
                reason::CLIENT_ERROR,
            ),
            (
                "429 Rate limit reached for requests",
                FailureClass::Inference4xx,
                429,
                reason::RATE_LIMIT,
            ),
            (
                "503: upstream connect error",
                FailureClass::Inference5xx,
                503,
                reason::SERVICE_UNAVAILABLE,
            ),
        ];
        for (message, class, status_code, reason_category) in cases {
            let result = classify(&make_error(message));
            assert_eq!(result.class, *class, "case `{message}`");
            assert_eq!(result.status_code, Some(*status_code), "case `{message}`");
            assert_eq!(result.reason_category, *reason_category, "case `{message}`");
        }
    }

    #[test]
    fn a_leading_status_outranks_a_phrase_quoted_in_the_body() {
        let result = classify(&make_error(
            r#"401: {"error":{"message":"auth proxy returned Internal Server Error"}}"#,
        ));
        assert_eq!(result.class, FailureClass::Inference4xx);
        assert_eq!(result.status_code, Some(401));
        assert_eq!(result.reason_category, reason::CLIENT_ERROR);
    }

    #[test]
    fn classifies_pi_api_errors_and_known_provider_codes() {
        // The renderings Pi 1.11.0 produces.
        let cases: &[(&str, u16, &str, Option<&str>)] = &[
            (
                r#"roam API error (402): 402 {"code":"forbidden","reason":"usage_exhausted","request_id":"x"}"#,
                402,
                reason::CLIENT_ERROR,
                None,
            ),
            (
                r#"roam API error (403): {"type":"permission_error","code":"roam_key_limit_reached","message":"...","request_id":"x"}"#,
                403,
                reason::CLIENT_ERROR,
                Some("roam_key_limit_reached"),
            ),
            (
                r#"roam API error (402): 402 {"code":"roam_usage_exhausted","request_id":"x"}"#,
                402,
                reason::CLIENT_ERROR,
                Some("roam_usage_exhausted"),
            ),
            (
                "roam_model_unavailable: The model is not responding.",
                503,
                reason::SERVICE_UNAVAILABLE,
                Some("roam_model_unavailable"),
            ),
            (
                "OpenAI API error (429): 429 status code (no body)",
                429,
                reason::RATE_LIMIT,
                None,
            ),
            (
                r#"roam API error (403): {"code":"roam_sk-secret","message":"roam_unavailable: x"}"#,
                403,
                reason::CLIENT_ERROR,
                None,
            ),
        ];
        for (message, status_code, reason_category, provider_code) in cases {
            let result = classify(&make_error(message));
            assert_eq!(result.status_code, Some(*status_code), "case `{message}`");
            assert_eq!(result.reason_category, *reason_category, "case `{message}`");
            assert_eq!(result.provider_code, *provider_code, "case `{message}`");
        }
    }

    #[test]
    fn ignores_numbers_that_do_not_lead_the_message_as_a_status() {
        for message in [
            "OpenAI API error (4290): too long",
            "OpenAI API error (after 429 tries): gave up",
            r#"tool failed: "OpenAI API error (429): slow down""#,
            "the relay sent roam_unavailable: try later",
            "roam_unknown: try later",
            "Connection error.",
            "request failed after 403 retries",
            "4031 status code (no body)",
            "403abc",
            "500ms deadline exceeded",
            "429",
            "200 OK",
            "600 unknown",
        ] {
            let result = classify(&make_error(message));
            assert_eq!(
                result.class,
                FailureClass::AgentRequest,
                "case `{message}` must stay unclassified"
            );
            assert_eq!(result.status_code, None, "case `{message}`");
            assert_eq!(result.reason_category, reason::UNKNOWN, "case `{message}`");
        }
    }

    #[test]
    fn handles_status_with_long_digit_runs_safely() {
        let result = classify(&make_error("status: 5031"));
        assert_eq!(result.class, FailureClass::AgentRequest);
        assert_eq!(result.status_code, None);
    }
}
