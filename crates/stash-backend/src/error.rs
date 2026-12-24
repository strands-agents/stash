use std::error::Error as _;
use std::sync::Arc;

use thiserror::Error;

/// The most characters of a service's text that [`clip`] keeps.
const MAX_CODE_CHARS: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Error)]
pub enum BackendErrorKind {
    /// No such object. → `ENOENT`.
    #[error("not found")]
    NotFound,

    /// The caller's credentials do not permit this. → `EACCES`.
    #[error("access denied")]
    AccessDenied,

    /// Rate-limited. **Retryable.**
    #[error("throttled")]
    Throttled,

    /// The service is down or returned 5xx. **Retryable.**
    #[error("service unavailable")]
    Unavailable,

    /// The request timed out or the connection failed. **Retryable.**
    #[error("timed out")]
    Timeout,

    /// The service rejected the request as invalid.
    #[error("invalid request (internal)")]
    Validation,

    /// The call succeeded but the response could not be understood — a missing
    /// field, an unparseable timestamp. Terminal.
    #[error("malformed response")]
    Malformed,

    /// The operation is not meaningful for this object: fetching a directory,
    /// writing through a read-only source. → `ENOTSUP`.
    #[error("unsupported operation")]
    Unsupported,

    /// The service refused the request with a 4xx status that has no kind of its
    /// own (a 405, 409, 413, ...). Terminal.
    #[error("rejected by the service")]
    Rejected,

    /// The object is over a size limit, such as the `max_object_bytes` of a
    /// source, so it is not read. Terminal: a retry does not make it smaller.
    #[error("resource exceeds size limit")]
    ResourceTooLarge,

    /// Terminal, unclassified.
    #[error("backend error")]
    Other,
}

impl BackendErrorKind {
    pub const ALL: [BackendErrorKind; 11] = [
        BackendErrorKind::NotFound,
        BackendErrorKind::AccessDenied,
        BackendErrorKind::Throttled,
        BackendErrorKind::Unavailable,
        BackendErrorKind::Timeout,
        BackendErrorKind::Validation,
        BackendErrorKind::Malformed,
        BackendErrorKind::Unsupported,
        BackendErrorKind::Rejected,
        BackendErrorKind::ResourceTooLarge,
        BackendErrorKind::Other,
    ];

    /// Whether retrying could plausibly succeed.
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            BackendErrorKind::Throttled | BackendErrorKind::Unavailable | BackendErrorKind::Timeout
        )
    }
}

/// A backend failure: a classification plus the service's own words for it.
#[derive(Clone, PartialEq, Eq, Debug, Error)]
#[error("{kind}{}", match &self.code {
    Some(c) => format!(" ({c})"),
    None => String::new(),
})]
pub struct BackendError {
    pub kind: BackendErrorKind,

    /// The service's error code verbatim — `"ThrottlingException"`,
    pub code: Option<Arc<str>>,

    /// The request did not leave: its connection could not be opened. A client
    /// can send it again on a new connection, whatever the request does.
    pub(crate) unsent: bool,
}

impl BackendErrorKind {
    /// The kind of an HTTP status that is not a success.
    pub(crate) fn of_status(status: u16) -> Self {
        match status {
            401 | 403 => BackendErrorKind::AccessDenied,
            404 => BackendErrorKind::NotFound,
            408 | 425 => BackendErrorKind::Timeout,
            429 => BackendErrorKind::Throttled,
            400 | 422 => BackendErrorKind::Validation,
            400..=499 => BackendErrorKind::Rejected,
            500.. => BackendErrorKind::Unavailable,
            _ => BackendErrorKind::Other,
        }
    }

    /// The kind of an AWS exception code whose meaning is known, such as
    /// `ThrottlingException`. `None` for any other code.
    pub fn of_aws_code(code: &str) -> Option<Self> {
        match code {
            "ThrottledException"
            | "ThrottlingException"
            | "RetryableConflictException"
            | "ProvisionedThroughputExceededException" => Some(BackendErrorKind::Throttled),
            "ServiceQuotaExceededException" => Some(BackendErrorKind::Rejected),
            "ServiceException" => Some(BackendErrorKind::Unavailable),
            "AccessDeniedException" => Some(BackendErrorKind::AccessDenied),
            "ResourceNotFoundException" => Some(BackendErrorKind::NotFound),
            // The service rejected our request as malformed.
            "ValidationException" | "InvalidInputException" => Some(BackendErrorKind::Validation),
            _ => None,
        }
    }
}

impl BackendError {
    pub fn new(kind: BackendErrorKind) -> Self {
        BackendError {
            kind,
            code: None,
            unsent: false,
        }
    }

    /// Whether the request did not leave, because its connection could not
    /// be opened.
    pub(crate) fn unsent(&self) -> bool {
        self.unsent
    }

    /// Attach the service's error code whole, on one line, so that the log and
    /// the caller get each word that the service sent.
    pub fn with_code(mut self, code: impl AsRef<str>) -> Self {
        self.code = Some(one_line(code.as_ref()).into());
        self
    }

    /// This error with its code cut to [`MAX_CODE_CHARS`], for text that an
    /// agent reads before it asks anything, such as the `SessionStart` digest.
    pub fn clipped(&self) -> Self {
        BackendError {
            kind: self.kind,
            code: self.code.as_deref().map(|code| clip(code).into()),
            unsent: self.unsent,
        }
    }

    /// An HTTP response that was not a success. `detail` is the body, or what
    /// was requested when the body is not read.
    pub fn from_status(status: u16, detail: &str) -> Self {
        let error = BackendError::new(BackendErrorKind::of_status(status));
        if detail.trim().is_empty() {
            error.with_code(format!("HTTP {status}"))
        } else {
            error.with_code(format!("HTTP {status}: {detail}"))
        }
    }

    pub fn is_transient(&self) -> bool {
        self.kind.is_transient()
    }

    pub fn is_terminal(&self) -> bool {
        !self.is_transient()
    }

    // -- Constructors, one per kind. Backends build these directly for failures
    //    that are not service responses (a transport error, an unparseable body).

    pub fn not_found() -> Self {
        Self::new(BackendErrorKind::NotFound)
    }

    pub fn access_denied() -> Self {
        Self::new(BackendErrorKind::AccessDenied)
    }

    pub fn throttled() -> Self {
        Self::new(BackendErrorKind::Throttled)
    }

    pub fn unavailable() -> Self {
        Self::new(BackendErrorKind::Unavailable)
    }

    pub fn timeout() -> Self {
        Self::new(BackendErrorKind::Timeout)
    }

    pub fn validation() -> Self {
        Self::new(BackendErrorKind::Validation)
    }

    /// The response was not understandable. `detail` becomes the reported code,
    /// so it should name the field at fault (`"missing content.text"`).
    pub fn malformed(detail: impl AsRef<str>) -> Self {
        Self::new(BackendErrorKind::Malformed).with_code(detail)
    }

    pub fn unsupported() -> Self {
        Self::new(BackendErrorKind::Unsupported)
    }

    pub fn rejected() -> Self {
        Self::new(BackendErrorKind::Rejected)
    }

    pub fn resource_too_large() -> Self {
        Self::new(BackendErrorKind::ResourceTooLarge)
    }

    pub fn other() -> Self {
        Self::new(BackendErrorKind::Other)
    }
}

impl From<BackendErrorKind> for BackendError {
    fn from(kind: BackendErrorKind) -> Self {
        BackendError::new(kind)
    }
}

/// A request that got no response, or whose body could not be read.
impl From<reqwest::Error> for BackendError {
    fn from(error: reqwest::Error) -> Self {
        let kind = if error.is_timeout() {
            BackendErrorKind::Timeout
        } else {
            BackendErrorKind::Unavailable
        };
        let causes = std::iter::successors(error.source(), |&cause| cause.source());
        let code = causes.fold(error.to_string(), |code, cause| format!("{code}: {cause}"));
        BackendError {
            unsent: error.is_connect(),
            ..BackendError::new(kind).with_code(code)
        }
    }
}

pub type Result<T, E = BackendError> = std::result::Result<T, E>;

/// `text` on one line, and cut to [`MAX_CODE_CHARS`].
pub(crate) fn clip(text: &str) -> String {
    clip_to(text, MAX_CODE_CHARS)
}

/// `text` on one line, at most `max` characters, with `…` when it is cut.
pub(crate) fn clip_to(text: &str, max: usize) -> String {
    let flat = one_line(text);
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_retryable_kinds_are_transient() {
        for kind in &BackendErrorKind::ALL {
            let expected = matches!(
                kind,
                BackendErrorKind::Throttled
                    | BackendErrorKind::Unavailable
                    | BackendErrorKind::Timeout
            );
            assert_eq!(
                kind.is_transient(),
                expected,
                "{kind:?} has the wrong retryability"
            );
            assert_eq!(BackendError::new(*kind).is_terminal(), !expected);
        }
    }

    #[test]
    fn display_includes_the_code_when_present() {
        assert_eq!(
            BackendError::throttled()
                .with_code("ThrottlingException")
                .to_string(),
            "throttled (ThrottlingException)"
        );
        assert_eq!(BackendError::throttled().to_string(), "throttled");
    }

    #[test]
    fn malformed_names_the_field_at_fault() {
        let err = BackendError::malformed("missing content.text");
        assert_eq!(err.kind, BackendErrorKind::Malformed);
        assert!(err.is_terminal());
    }

    #[test]
    fn a_rejected_credential_is_terminal() {
        for status in [401, 403] {
            let err = BackendError::from_status(status, "");
            assert_eq!(err.kind, BackendErrorKind::AccessDenied, "{status}");
            assert!(err.is_terminal(), "{status}");
        }
    }

    #[test]
    fn server_side_and_rate_limit_statuses_are_retryable() {
        for status in [429, 500, 502, 503, 504] {
            assert!(
                BackendError::from_status(status, "").is_transient(),
                "{status}"
            );
        }
    }

    #[test]
    fn a_client_error_is_ours_to_fix_and_terminal() {
        for (status, kind) in [
            (400, BackendErrorKind::Validation),
            (422, BackendErrorKind::Validation),
            (404, BackendErrorKind::NotFound),
        ] {
            let err = BackendError::from_status(status, "");
            assert_eq!(err.kind, kind, "{status}");
            assert!(err.is_terminal(), "{status}");
        }
    }

    #[test]
    fn a_4xx_status_with_no_kind_of_its_own_is_rejected_and_keeps_its_number() {
        for status in [405, 409, 410, 413, 415, 418, 421] {
            let err = BackendError::from_status(status, "");
            assert_eq!(err.kind, BackendErrorKind::Rejected, "{status}");
            assert!(err.is_terminal(), "{status}");
            assert_eq!(err.code.as_deref(), Some(format!("HTTP {status}").as_str()));
        }
    }

    #[test]
    fn a_status_that_is_not_4xx_or_5xx_is_other_and_a_timeout_status_is_a_timeout() {
        for status in [301, 302, 307, 100, 204] {
            let err = BackendError::from_status(status, "");
            assert_eq!(err.kind, BackendErrorKind::Other, "{status}");
        }
        for status in [408, 425] {
            let err = BackendError::from_status(status, "");
            assert_eq!(err.kind, BackendErrorKind::Timeout, "{status}");
        }
    }

    #[test]
    fn the_throttle_codes_are_throttled_a_quota_is_rejected_and_an_unlisted_code_has_no_kind() {
        for code in [
            "ThrottlingException",
            "ProvisionedThroughputExceededException",
        ] {
            assert_eq!(
                BackendErrorKind::of_aws_code(code),
                Some(BackendErrorKind::Throttled),
                "{code}"
            );
        }
        assert_eq!(
            BackendErrorKind::of_aws_code("ServiceQuotaExceededException"),
            Some(BackendErrorKind::Rejected)
        );
        assert_eq!(
            BackendErrorKind::of_aws_code("LimitExceededException"),
            None
        );
    }

    #[test]
    fn an_empty_body_leaves_just_the_status() {
        let err = BackendError::from_status(503, "   ");
        assert_eq!(err.code.as_deref(), Some("HTTP 503"));
    }

    #[test]
    fn a_code_is_flattened_and_kept_whole() {
        let err = BackendError::from_status(500, "line one\n  line two");
        assert_eq!(err.code.as_deref(), Some("HTTP 500: line one line two"));

        let long = "x".repeat(500);
        let err = BackendError::other().with_code(&long);
        assert_eq!(err.code.as_deref(), Some(long.as_str()));
    }

    #[test]
    fn a_clipped_code_is_cut_on_a_character_boundary() {
        // The leading `a` puts each `é` on an odd byte, so a cut by bytes would
        // split one.
        let err = BackendError::other().with_code(format!("a{}", "é".repeat(400)));
        let clipped = err.clipped();
        let code = clipped.code.as_deref().unwrap();
        assert!(code.ends_with('…'), "{code}");
        assert_eq!(code.chars().count(), MAX_CODE_CHARS + 1, "{code}");
        assert_eq!(clipped.kind, err.kind);
    }

    #[test]
    fn a_kind_converts_into_an_error() {
        let err: BackendError = BackendErrorKind::NotFound.into();
        assert_eq!(err, BackendError::not_found());
        assert!(err.code.is_none());
    }
}
