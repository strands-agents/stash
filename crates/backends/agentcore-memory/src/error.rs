//! Map SDK failures onto the shared [`BackendError`] taxonomy.

use aws_smithy_runtime_api::client::result::SdkError;
use aws_smithy_runtime_api::http::Response;
use aws_smithy_types::error::display::DisplayErrorContext;
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use stash_backend::{BackendError, BackendErrorKind};

/// `error` as a [`BackendError`], with the text of the failure. A service
/// error gets its kind from the service's exception code, which is the same
/// for each operation, or from its HTTP status when the code is unknown or
/// missing. A request that got no answer gets its kind from the part of the
/// call that failed.
pub(crate) fn backend_error<E>(error: SdkError<E, Response>) -> BackendError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    let kind = match &error {
        SdkError::ServiceError(context) => {
            let error = modeled(context.err());
            if error.kind != BackendErrorKind::Other {
                return error;
            }
            // A Gateway's own errors carry an unknown code or none, so the status
            // says what they are, as `HttpMemoryOps` reads them.
            let detail = error.code.as_deref().unwrap_or_default();
            return BackendError::from_status(context.raw().status().as_u16(), detail);
        }
        // The request timed out, the connection failed, or the body could not
        // be read. All retryable.
        SdkError::TimeoutError(_) => BackendError::timeout(),
        SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => BackendError::unavailable(),
        // The request could not be built, so it is ours to fix.
        SdkError::ConstructionFailure(_) => BackendError::validation(),
        _ => BackendError::unavailable(),
    };
    kind.with_code(DisplayErrorContext(&error).to_string())
}

fn modeled<E: ProvideErrorMetadata + std::error::Error>(error: &E) -> BackendError {
    let kind = BackendError::new(
        error
            .code()
            .and_then(BackendErrorKind::of_aws_code)
            .unwrap_or(BackendErrorKind::Other),
    );
    match (error.code(), error.message()) {
        (Some(code), Some(message)) => kind.with_code(format!("{code}: {message}")),
        (Some(code), None) => kind.with_code(code),
        (None, Some(message)) => kind.with_code(message),
        (None, None) => kind.with_code(DisplayErrorContext(error).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_bedrockagentcore::operation::create_event::CreateEventError;
    use aws_sdk_bedrockagentcore::operation::get_memory_record::GetMemoryRecordError;
    use aws_sdk_bedrockagentcore::operation::list_memory_records::ListMemoryRecordsError;
    use aws_sdk_bedrockagentcore::types::ValidationExceptionReason;
    use aws_sdk_bedrockagentcore::types::error as sdk;
    use aws_smithy_runtime_api::client::result::ConnectorError;
    use aws_smithy_types::body::SdkBody;
    use aws_smithy_types::error::ErrorMetadata;
    use stash_backend::BackendErrorKind;

    // The modeled exceptions differ in which fields are required, so each one needs
    // its own construction — no shared builder call covers them.

    /// The metadata that the SDK reads from a response, which names the
    /// exception.
    fn wire(code: &str, message: &str) -> ErrorMetadata {
        ErrorMetadata::builder().code(code).message(message).build()
    }

    /// `error` as the service returned it to an operation.
    fn service<E: ProvideErrorMetadata + std::error::Error + 'static>(error: E) -> BackendError {
        service_at(400, error)
    }

    /// `error` as the service returned it with the HTTP status `status`.
    fn service_at<E: ProvideErrorMetadata + std::error::Error + 'static>(
        status: u16,
        error: E,
    ) -> BackendError {
        let raw = Response::new(status.try_into().unwrap(), SdkBody::empty());
        backend_error(SdkError::service_error(error, raw))
    }

    fn throttled() -> ListMemoryRecordsError {
        ListMemoryRecordsError::ThrottledException(
            sdk::ThrottledException::builder()
                .message("slow down")
                .meta(wire("ThrottledException", "slow down"))
                .build()
                .unwrap(),
        )
    }

    fn quota_exceeded() -> ListMemoryRecordsError {
        ListMemoryRecordsError::ServiceQuotaExceededException(
            sdk::ServiceQuotaExceededException::builder()
                .message("quota")
                .meta(wire("ServiceQuotaExceededException", "quota"))
                .build(),
        )
    }

    fn service_failed() -> ListMemoryRecordsError {
        ListMemoryRecordsError::ServiceException(
            sdk::ServiceException::builder()
                .message("boom")
                .meta(wire("ServiceException", "boom"))
                .build()
                .unwrap(),
        )
    }

    fn access_denied() -> ListMemoryRecordsError {
        ListMemoryRecordsError::AccessDeniedException(
            sdk::AccessDeniedException::builder()
                .message("nope")
                .meta(wire("AccessDeniedException", "nope"))
                .build(),
        )
    }

    fn not_found() -> ListMemoryRecordsError {
        ListMemoryRecordsError::ResourceNotFoundException(
            sdk::ResourceNotFoundException::builder()
                .message("gone")
                .meta(wire("ResourceNotFoundException", "gone"))
                .build(),
        )
    }

    fn validation_failed() -> ListMemoryRecordsError {
        ListMemoryRecordsError::ValidationException(
            sdk::ValidationException::builder()
                .message("bad field")
                .meta(wire("ValidationException", "bad field"))
                .reason(ValidationExceptionReason::FieldValidationFailed)
                .build()
                .unwrap(),
        )
    }

    fn invalid_input() -> ListMemoryRecordsError {
        ListMemoryRecordsError::InvalidInputException(
            sdk::InvalidInputException::builder()
                .message("bad input")
                .meta(wire("InvalidInputException", "bad input"))
                .build()
                .unwrap(),
        )
    }

    #[test]
    fn every_modeled_exception_maps_to_its_kind_and_keeps_its_code_and_message() {
        let cases: [(fn() -> ListMemoryRecordsError, BackendErrorKind); 7] = [
            (throttled, BackendErrorKind::Throttled),
            (quota_exceeded, BackendErrorKind::Rejected),
            (service_failed, BackendErrorKind::Unavailable),
            (access_denied, BackendErrorKind::AccessDenied),
            (not_found, BackendErrorKind::NotFound),
            (validation_failed, BackendErrorKind::Validation),
            (invalid_input, BackendErrorKind::Validation),
        ];
        for (build, kind) in cases {
            let err = build();
            let text = format!("{}: {}", err.code().unwrap(), err.message().unwrap());
            let mapped = service(err);
            assert_eq!(mapped.kind, kind, "{text}");
            assert_eq!(mapped.code.as_deref(), Some(text.as_str()));
        }
    }

    #[test]
    fn a_throttle_is_retryable_but_a_quota_or_access_denied_is_not() {
        assert!(service(throttled()).is_transient());
        assert!(service(quota_exceeded()).is_terminal());
        assert!(service(access_denied()).is_terminal());
    }

    #[test]
    fn an_unmodeled_exception_is_terminal_but_keeps_its_code_and_message() {
        // What the SDK hands us when the wire code matches no modeled shape.
        let err = service(ListMemoryRecordsError::generic(
            ErrorMetadata::builder()
                .code("SomeBrandNewException")
                .message("who knows")
                .build(),
        ));

        assert_eq!(err.kind, BackendErrorKind::Validation, "from its 400");
        assert!(err.is_terminal());
        assert_eq!(
            err.code.as_deref(),
            Some("HTTP 400: SomeBrandNewException: who knows")
        );
    }

    #[test]
    fn a_code_or_a_message_alone_is_kept() {
        let code_only = service(ListMemoryRecordsError::generic(
            ErrorMetadata::builder()
                .code("AccessDeniedException")
                .build(),
        ));
        assert_eq!(code_only.kind, BackendErrorKind::AccessDenied);
        assert_eq!(code_only.code.as_deref(), Some("AccessDeniedException"));

        let message_only = service(ListMemoryRecordsError::generic(
            ErrorMetadata::builder().message("only words").build(),
        ));
        assert_eq!(
            message_only.kind,
            BackendErrorKind::Validation,
            "from its 400"
        );
        assert_eq!(message_only.code.as_deref(), Some("HTTP 400: only words"));
    }

    #[test]
    fn a_throttling_exception_at_400_is_throttled_because_the_code_wins_over_the_status() {
        let err = service_at(
            400,
            ListMemoryRecordsError::generic(wire("ThrottlingException", "Rate exceeded")),
        );

        assert_eq!(err.kind, BackendErrorKind::Throttled);
        assert_eq!(
            err.code.as_deref(),
            Some("ThrottlingException: Rate exceeded")
        );
    }

    #[test]
    fn an_unknown_or_missing_code_takes_the_kind_of_its_status_and_keeps_its_text() {
        // As a Gateway or an AWS front end answers when it throttles, fails, or
        // denies by policy.
        for (status, kind) in [
            (429, BackendErrorKind::Throttled),
            (503, BackendErrorKind::Unavailable),
            (403, BackendErrorKind::AccessDenied),
            (400, BackendErrorKind::Validation),
            (418, BackendErrorKind::Rejected),
        ] {
            let err = service_at(status, ListMemoryRecordsError::unhandled("no code at all"));
            assert_eq!(err.kind, kind, "{status}");
            let text = err.code.as_deref().unwrap();
            assert!(text.starts_with(&format!("HTTP {status}: ")), "{text}");
            assert!(text.contains("no code at all"), "{text}");
        }
        let coded = service_at(
            429,
            ListMemoryRecordsError::generic(
                ErrorMetadata::builder()
                    .code("SomeBrandNewException")
                    .message("Rate exceeded")
                    .build(),
            ),
        );
        assert_eq!(
            coded.kind,
            BackendErrorKind::Throttled,
            "an unknown code at 429"
        );
    }

    #[test]
    fn create_event_conflict_is_transient_not_terminal() {
        // A RetryableConflictException must be retried, never fail-fast.
        let conflict = CreateEventError::RetryableConflictException(
            sdk::RetryableConflictException::builder()
                .message("concurrent write")
                .meta(wire("RetryableConflictException", "concurrent write"))
                .build()
                .unwrap(),
        );
        let err = service(conflict);
        assert_eq!(err.kind, BackendErrorKind::Throttled);
        assert!(err.is_transient());
    }

    #[test]
    fn create_event_validation_is_terminal() {
        let bad = CreateEventError::ValidationException(
            sdk::ValidationException::builder()
                .message("bad field")
                .meta(wire("ValidationException", "bad field"))
                .reason(ValidationExceptionReason::FieldValidationFailed)
                .build()
                .unwrap(),
        );
        let err = service(bad);
        assert_eq!(err.kind, BackendErrorKind::Validation);
        // The service's message must survive so the real reason is not lost.
        assert_eq!(err.code.as_deref(), Some("ValidationException: bad field"));
    }

    #[test]
    fn a_list_validation_keeps_the_service_message() {
        let bad = ListMemoryRecordsError::ValidationException(
            sdk::ValidationException::builder()
                .message("requires a metadataValue with numberValue")
                .meta(wire(
                    "ValidationException",
                    "requires a metadataValue with numberValue",
                ))
                .reason(ValidationExceptionReason::FieldValidationFailed)
                .build()
                .unwrap(),
        );
        let err = service(bad);
        assert_eq!(err.kind, BackendErrorKind::Validation);
        assert_eq!(
            err.code.as_deref(),
            Some("ValidationException: requires a metadataValue with numberValue")
        );
    }

    #[test]
    fn get_memory_record_maps_the_same_way() {
        let err = GetMemoryRecordError::ResourceNotFoundException(
            sdk::ResourceNotFoundException::builder()
                .message("gone")
                .meta(wire("ResourceNotFoundException", "gone"))
                .build(),
        );
        assert_eq!(service(err).kind, BackendErrorKind::NotFound);
    }

    #[test]
    fn transport_failures_are_classified_without_a_service_opinion_and_keep_their_cause() {
        let timed_out = backend_error(SdkError::<ListMemoryRecordsError, Response>::timeout_error(
            "took too long",
        ));
        assert_eq!(timed_out.kind, BackendErrorKind::Timeout);
        assert!(timed_out.code.as_deref().unwrap().contains("took too long"));

        let refused = backend_error(
            SdkError::<ListMemoryRecordsError, Response>::dispatch_failure(ConnectorError::io(
                "connection refused".into(),
            )),
        );
        assert_eq!(refused.kind, BackendErrorKind::Unavailable);
        assert!(
            refused
                .code
                .as_deref()
                .unwrap()
                .contains("connection refused")
        );

        // A request we could not even build is ours to fix, not the service's.
        let unbuildable = backend_error(
            SdkError::<ListMemoryRecordsError, Response>::construction_failure("missing field"),
        );
        assert_eq!(unbuildable.kind, BackendErrorKind::Validation);
        assert!(
            unbuildable
                .code
                .as_deref()
                .unwrap()
                .contains("missing field")
        );
    }

    #[test]
    fn a_modeled_exception_survives_the_transport_envelope() {
        // The end-to-end path: what `facade` hands to `map_err`.
        let raw = Response::new(429.try_into().unwrap(), SdkBody::empty());
        let err = SdkError::service_error(throttled(), raw);

        assert_eq!(backend_error(err).kind, BackendErrorKind::Throttled);
    }
}
