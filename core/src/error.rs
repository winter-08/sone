use serde::Serialize;

/// Structured error type for all Sone backend operations.
/// Serializes to JSON (the UI and the MCP server read it that way).
#[derive(Debug, thiserror::Error, Serialize)]
#[serde(tag = "kind", content = "message")]
pub enum SoneError {
    /// HTTP API returned a non-success status.
    #[error("API error ({status}): {body}")]
    Api { status: u16, body: String },

    /// JSON deserialization or other parse failure.
    #[error("Parse error: {0}")]
    Parse(String),

    /// Network/transport failure (timeout, DNS, connection refused).
    #[error("Network error: {0}")]
    Network(String),

    /// No auth tokens available (user not logged in).
    #[error("Not authenticated")]
    NotAuthenticated,

    /// Client ID / secret not configured.
    #[error("Not configured: {0}")]
    NotConfigured(String),

    /// File system / IO error.
    #[error("IO error: {0}")]
    Io(String),

    /// GStreamer / audio pipeline error.
    #[error("Audio error: {0}")]
    Audio(String),

    /// Encryption / decryption failure.
    #[error("Crypto error: {0}")]
    Crypto(String),

    /// Scrobbling service error.
    #[error("Scrobble error: {0}")]
    Scrobble(String),

    #[error("MCP error: {0}")]
    Mcp(String),

    /// The configured proxy cannot serve this request; nothing was sent.
    /// Never a transport failure — the request never left the process.
    #[error("Proxy blocked: {reason}")]
    ProxyBlocked { reason: String },

    /// A sentence of our own for the user. `code` identifies the message;
    /// `detail` fills the one variable part.
    #[error("{}", english(code, detail.as_deref()))]
    User {
        code: &'static str,
        detail: Option<String>,
    },
}

/// English text of every `User` code.
const USER_TEXT: &[(&str, &str)] = &[
    ("audio.bitDepth32Unsupported", "This track is 32-bit, but your DAC doesn't support 32-bit — turn off bit-perfect mode to play it"),
    ("audio.bitDepthUnsupported", "This track is 24-bit, but your DAC only supports 16-bit — turn off bit-perfect mode to play it"),
    ("audio.formatUnsupported", "Audio device does not support any compatible sample format"),
    ("audio.rateUnsupported", "DAC doesn't support {{detail}}kHz — turn off bit-perfect mode for compatibility"),
    ("auth.clientIdAndTokenRequired", "Client ID and refresh token are required"),
    ("auth.clientIdRequired", "Client ID is required"),
    ("auth.codeMissing", "TIDAL redirect did not include an authorization code"),
    ("auth.noCredentialsFound", "Could not find any credentials or tokens in the pasted text."),
    ("auth.pkceMissing", "PKCE credentials are not embedded in this build"),
    ("overlay.hostEmpty", "Host cannot be empty"),
    ("overlay.hostInvalid", "Invalid host address: {{detail}}"),
    ("overlay.portRange", "Port must be between 1024 and 65535"),
    ("profile.pictureTimedOut", "artwork processing timed out"),
    ("proxy.testFailed", "Connection failed: {{detail}}"),
    ("proxy.testNotConfigured", "No proxy configured — enable one before testing"),
    ("scrobble.addressCredentials", "The server address can't contain a username or password"),
    ("scrobble.invalidToken", "Invalid token"),
    ("scrobble.noServer", "No ListenBrainz API at {{detail}}"),
    ("scrobble.notAuthorized", "SONE isn't authorized yet. Approve it in your browser, then try again."),
    ("scrobble.notConfigured", "{{detail}} not configured"),
    ("scrobble.unreachable", "Couldn't reach {{detail}}"),
    ("scrobble.unreachableViaProxy", "Couldn't reach {{detail}}. The proxy is on, so the request went through it."),
];

fn english(code: &str, detail: Option<&str>) -> String {
    let text = USER_TEXT
        .iter()
        .find(|(c, _)| *c == code)
        .map_or(code, |(_, text)| text);
    text.replace("{{detail}}", detail.unwrap_or_default())
}

impl SoneError {
    pub fn user(code: &'static str) -> Self {
        SoneError::User { code, detail: None }
    }

    pub fn user_with(code: &'static str, detail: impl ToString) -> Self {
        SoneError::User {
            code,
            detail: Some(detail.to_string()),
        }
    }

    /// Returns true if this is a network/transport error.
    pub fn is_network(&self) -> bool {
        matches!(self, SoneError::Network(_))
    }

    /// Upstream is rate-limiting us. Never retry in a loop — a 429 is usually
    /// self-inflicted, so the fix is to stop asking.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, SoneError::Api { status: 429, .. })
    }

    /// This specific item cannot be played and no retry will change that.
    /// 404/410/451 are catalog/licensing terminal; a 401 is terminal only when
    /// its body carries a terminal playbackinfo sub-status.
    pub fn is_terminal_unplayable(&self) -> bool {
        match self {
            SoneError::Api {
                status: 404 | 410 | 451,
                ..
            } => true,
            SoneError::Api { status: 401, body } => crate::tidal_api::is_terminal_sub_status(body),
            _ => false,
        }
    }

    /// A log-safe message that omits API response bodies (which may carry
    /// account data for `/users/` and `/sessions` endpoints). Logs only the
    /// status for API errors; other variants carry no server response body.
    pub fn log_safe(&self) -> String {
        match self {
            SoneError::Api { status, .. } => format!("API error (status {status})"),
            other => other.to_string(),
        }
    }
}

impl From<std::io::Error> for SoneError {
    fn from(e: std::io::Error) -> Self {
        SoneError::Io(e.to_string())
    }
}

impl From<serde_json::Error> for SoneError {
    fn from(e: serde_json::Error) -> Self {
        SoneError::Parse(e.to_string())
    }
}

impl From<reqwest::Error> for SoneError {
    fn from(e: reqwest::Error) -> Self {
        // Shown to the user, and the URL can carry a search or a token.
        SoneError::Network(e.without_url().to_string())
    }
}

impl From<crate::host::Error> for SoneError {
    fn from(e: crate::host::Error) -> Self {
        SoneError::Io(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_errors_serialize_as_code_and_detail() {
        assert_eq!(
            serde_json::to_value(SoneError::user_with("overlay.hostInvalid", "foo")).unwrap(),
            serde_json::json!({
                "kind": "User",
                "message": { "code": "overlay.hostInvalid", "detail": "foo" }
            })
        );
        assert_eq!(
            serde_json::to_value(SoneError::user("overlay.hostEmpty")).unwrap(),
            serde_json::json!({
                "kind": "User",
                "message": { "code": "overlay.hostEmpty", "detail": null }
            })
        );
    }

    #[tokio::test]
    async fn network_errors_leave_out_the_url() {
        let port = {
            let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            unused.local_addr().unwrap().port()
        };
        let request = crate::proxy_http::ProxiedHttp::unproxied().client().unwrap();
        let failed = request
            .get(format!("http://127.0.0.1:{port}/search?token=secret"))
            .send()
            .await
            .unwrap_err();
        assert!(failed.to_string().contains("token=secret"));
        let err = SoneError::from(failed);
        assert!(matches!(&err, SoneError::Network(m) if m.starts_with("error sending request")));
        assert!(!err.to_string().contains("http"), "{err}");
    }

    #[test]
    fn user_errors_log_in_english() {
        let err = SoneError::user_with("overlay.hostInvalid", "foo");
        assert_eq!(err.to_string(), "Invalid host address: foo");
        assert_eq!(err.log_safe(), "Invalid host address: foo");
    }
}
