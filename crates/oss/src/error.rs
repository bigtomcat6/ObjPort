// SPDX-License-Identifier: Apache-2.0
//! Mapping from `oss-native-sdk` failures to ObjPort's typed storage errors.
//!
//! Missing-object and missing-upload states are recognized only from their
//! documented HTTP status plus OSS error code, with one documented exception:
//! a bodyless `HEAD` 404 is the provider's missing-object answer because HTTP
//! forbids a HEAD response body. A plain `403` is always a permanent
//! authorization failure, never "missing". A service error that may have
//! applied a mutation is reported as transient/ambiguous so a caller can
//! reconcile instead of treating it as success.

use std::time::Duration;

use objport_core::browser::{BrowseError, BrowseErrorKind};
use objport_core::{ObjectKey, StorageError};
use oss_native_sdk::{Error as SdkError, InvalidInput, OutcomeUnknown, ServiceError};

/// Classify an SDK service-level timeout for `UploadPart`.
///
/// The SDK's `is_timeout` only recognizes an HTTP 408/504 response; a
/// transport deadline is reported separately as an unknown transport outcome
/// and is handled by the adapter's exact elapsed wrapper instead. Preserve the
/// real HTTP status and the SDK's conservative applied/not-applied assessment.
/// No provider or proxy text is carried into the typed error.
pub(crate) fn upload_part_http_timeout(
    number: u32,
    size: u64,
    deadline: Duration,
    error: &SdkError,
) -> Option<StorageError> {
    let SdkError::Service(service) = error else {
        return None;
    };
    service
        .is_timeout()
        .then_some(StorageError::UploadPartTimeout {
            number,
            size,
            deadline,
            http_status: Some(service.http_status),
            may_have_applied: service.may_have_applied,
        })
}

/// Map an SDK error for an object-keyed operation.
///
/// `upload_id` is supplied only for multipart operations so a documented
/// `NoSuchUpload` can become [`StorageError::MissingUpload`].
pub(crate) fn map_error(
    key: Option<&ObjectKey>,
    upload_id: Option<&str>,
    error: SdkError,
) -> StorageError {
    match error {
        SdkError::InvalidInput(error) => map_invalid_input(&error),
        SdkError::OutcomeUnknown(error) => map_outcome_unknown(&error),
        SdkError::Service(error) => map_service_error(key, upload_id, &error),
    }
}

/// Map an error from a `HeadObject` request.
///
/// A HEAD 404 is the provider's explicit answer that the object does not exist.
/// OSS often cannot return an error body for HEAD, so a missing code is still
/// the documented not-found path. A different 404 code (for example a missing
/// bucket) is not an object-missing answer and fails closed.
pub(crate) fn map_head_error(key: &ObjectKey, error: SdkError) -> StorageError {
    if let SdkError::Service(service) = &error {
        if service.http_status == 404 {
            return match service.code.as_deref() {
                None | Some("NoSuchKey") => StorageError::MissingObject {
                    key: key.to_string(),
                },
                Some(_) => StorageError::Permanent {
                    message: service_detail(service),
                },
            };
        }
    }
    map_error(Some(key), None, error)
}

/// Map a GetObjectAcl failure to a definitive pre-copy refusal.
///
/// A manual same-key copy must never fall back to the bucket-default ACL when
/// the current ACL cannot be read or is not one of the documented values. The
/// reason is safe to show: it never contains a credential, URL or raw response
/// text. A malformed 200 response is also a refusal, not a default.
pub(crate) fn map_manual_acl_error(error: SdkError) -> StorageError {
    let reason = match &error {
        SdkError::InvalidInput(_) => {
            "the object ACL request was rejected locally; no copy was sent".to_owned()
        }
        SdkError::OutcomeUnknown(detail) => format!(
            "the object ACL response could not be read exactly ({}); refusing to assume the bucket default",
            outcome_detail(detail)
        ),
        SdkError::Service(service) => {
            if service.is_access_denied() {
                "the object ACL could not be read (permission denied); refusing to assume the bucket default and no copy was sent".to_owned()
            } else if service.http_status == 404 {
                "the object ACL was not returned for the current object; refusing to assume the bucket default".to_owned()
            } else {
                format!(
                    "the object ACL read failed ({}); refusing to assume the bucket default and no copy was sent",
                    service_detail(service)
                )
            }
        }
    };
    StorageError::Unsupported { message: reason }
}

/// InitiateMultipartUpload is special: a lost upload id cannot be reconciled by
/// the adapter, so an ambiguous initiate is a terminal failure instead of a
/// resumable transient error.
pub(crate) fn map_initiate_error(key: &ObjectKey, error: SdkError) -> StorageError {
    let ambiguous = match &error {
        SdkError::OutcomeUnknown(_) => true,
        SdkError::Service(service) => service.may_have_applied || service.http_status >= 500,
        SdkError::InvalidInput(_) => false,
    };
    if ambiguous {
        return StorageError::Permanent {
            message: format!(
                "InitiateMultipartUpload outcome is unknown and no upload id can be resumed: {}",
                sanitized_sdk_detail(&error)
            ),
        };
    }
    map_error(Some(key), None, error)
}

fn map_invalid_input(error: &InvalidInput) -> StorageError {
    // The SDK message is free text. Keep only the operation; no request was
    // sent, so there is no service diagnostic to preserve.
    StorageError::Permanent {
        message: format!(
            "OSS rejected the request locally; nothing was sent (operation={:?})",
            error.operation
        ),
    }
}

/// Render only diagnostic values safe to persist in ObjPort's manifest.
fn sanitized_sdk_detail(error: &SdkError) -> String {
    match error {
        SdkError::InvalidInput(error) => format!("operation={:?}", error.operation),
        SdkError::OutcomeUnknown(error) => outcome_detail(error),
        SdkError::Service(error) => service_detail(error),
    }
}

fn map_outcome_unknown(error: &OutcomeUnknown) -> StorageError {
    StorageError::Transient {
        message: outcome_detail(error),
    }
}

fn outcome_detail(error: &OutcomeUnknown) -> String {
    // Even structured IDs and EC may contain arbitrary service/proxy text.
    format!(
        "OSS outcome unknown for {} during {} (http={:?}, may_have_applied={})",
        error.operation, error.phase, error.http_status, error.may_have_applied,
    )
}

fn map_service_error(
    key: Option<&ObjectKey>,
    upload_id: Option<&str>,
    error: &ServiceError,
) -> StorageError {
    let detail = service_detail(error);
    let status = error.http_status;

    if status == 409 && error.is_code("FileAlreadyExists") {
        return match key {
            Some(key) => StorageError::AlreadyExists {
                key: key.to_string(),
            },
            None => StorageError::Conflict { message: detail },
        };
    }

    if status == 404 {
        return match error.code.as_deref() {
            Some("NoSuchKey") => match key {
                Some(key) => StorageError::MissingObject {
                    key: key.to_string(),
                },
                None => StorageError::Permanent {
                    message: format!("OSS reported NoSuchKey without an object key: {detail}"),
                },
            },
            Some("NoSuchUpload") => match upload_id {
                Some(upload_id) => StorageError::MissingUpload {
                    upload_id: upload_id.to_owned(),
                },
                None => StorageError::Permanent {
                    message: format!(
                        "OSS reported NoSuchUpload for a request with no upload id: {detail}"
                    ),
                },
            },
            _ => StorageError::Permanent {
                message: format!(
                    "OSS returned an unclassified 404; refusing to treat it as missing: {detail}"
                ),
            },
        };
    }

    if status == 409 {
        return StorageError::Conflict { message: detail };
    }
    if status == 412 || status == 304 {
        return StorageError::Conflict { message: detail };
    }
    if status == 403 {
        return StorageError::Permanent { message: detail };
    }
    if status == 408 || status == 429 || (500..=599).contains(&status) {
        return StorageError::Transient { message: detail };
    }
    if (200..=299).contains(&status) {
        // OSS can return HTTP 200 with an <Error> document, especially on
        // CompleteMultipartUpload. Never treat that as success or as a definite
        // rejection; reconcile with HEAD.
        return StorageError::Transient {
            message: format!("OSS returned an error document with HTTP {status}: {detail}"),
        };
    }
    StorageError::Permanent { message: detail }
}

fn service_detail(error: &ServiceError) -> String {
    // Service/proxy strings are untrusted, including identifiers and codes.
    // Compare exact known codes and render the matching static literal only.
    let mut detail = format!("HTTP {}", error.http_status);
    if let Some(code) = [
        "AccessDenied",
        "FileAlreadyExists",
        "FileImmutable",
        "InternalError",
        "InvalidDigest",
        "NoSuchBucket",
        "NoSuchKey",
        "NoSuchUpload",
        "PreconditionFailed",
    ]
    .into_iter()
    .find(|code| error.is_code(code))
    {
        detail.push_str(&format!(", code={code}"));
    }
    if error.may_have_applied {
        detail.push_str(", the mutation may have been applied");
    }
    detail
}

/// Map an SDK error for a browser operation into the provider-neutral
/// [`BrowseError`] contract. The configured region is used only to describe a
/// wrong-region response; a service-supplied endpoint is reported as a
/// diagnostic and is never used to route or rebuild a client.
pub(crate) fn map_browse_error(configured_region: &str, error: SdkError) -> BrowseError {
    match error {
        SdkError::InvalidInput(error) => {
            let operation = error
                .operation
                .map(|operation| operation.as_str())
                .unwrap_or("request");
            BrowseError::new(BrowseErrorKind::Permanent).with_detail(format!(
                "OSS rejected {operation} locally; nothing was sent"
            ))
        }
        SdkError::OutcomeUnknown(error) => {
            let mut mapped = BrowseError::new(BrowseErrorKind::Transient).with_detail(format!(
                "OSS outcome is unknown during {} ({}); reconcile before retrying",
                error.operation, error.phase
            ));
            if error.may_have_applied {
                mapped.detail = mapped
                    .detail
                    .map(|detail| format!("{detail}; the mutation may have been applied"));
            }
            mapped.request_id = error.diagnostics.request_id.clone();
            mapped.error_code = error.diagnostics.ec.clone();
            mapped = mapped.with_service_diagnostics(None, error.diagnostics.host_id.clone());
            mapped
        }
        SdkError::Service(service) => browse_service_error(configured_region, &service),
    }
}

/// Map a `HeadObject` error. A bodyless HEAD 404 with no code (or NoSuchKey) is
/// the provider's explicit missing-object answer. A different 404 (for example
/// NoSuchBucket) is not an object-missing answer and fails closed.
pub(crate) fn map_browse_head_error(configured_region: &str, error: SdkError) -> BrowseError {
    if let SdkError::Service(service) = &error {
        if service.http_status == 404 {
            return match service.code.as_deref() {
                None | Some("NoSuchKey") => {
                    let mut mapped = BrowseError::new(BrowseErrorKind::NotFound)
                        .with_detail("OSS reported NoSuchKey for HeadObject");
                    mapped.request_id = service.request_id.clone();
                    mapped.error_code = service.ec.clone();
                    mapped = mapped
                        .with_service_diagnostics(service.code.clone(), service.host_id.clone());
                    mapped
                }
                Some(_) => {
                    let mut mapped = BrowseError::new(BrowseErrorKind::Permanent)
                        .with_detail(browse_service_detail(service));
                    mapped.request_id = service.request_id.clone();
                    mapped.error_code = service.ec.clone();
                    mapped = mapped
                        .with_service_diagnostics(service.code.clone(), service.host_id.clone());
                    mapped
                }
            };
        }
    }
    map_browse_error(configured_region, error)
}

fn browse_service_error(configured_region: &str, error: &ServiceError) -> BrowseError {
    let detail = browse_service_detail(error);
    let kind = if error.is_invalid_access_key() {
        BrowseErrorKind::InvalidAccessKey
    } else if error.is_signature_mismatch() {
        BrowseErrorKind::SignatureMismatch
    } else if error.is_access_denied() {
        // AccessDenied is distinct from other authorization failures: the
        // pre-save probe may treat it as a saveable restricted connection.
        BrowseErrorKind::PermissionDenied
    } else if error.http_status == 401 {
        BrowseErrorKind::InvalidAccessKey
    } else if error.is_auth_failure() {
        // A disabled account or another non-AccessDenied auth failure is not
        // evidence that a restricted bucket policy can still be used.
        BrowseErrorKind::Permanent
    } else if error.is_timeout() {
        BrowseErrorKind::Timeout
    } else if error.is_wrong_region() {
        // The reported endpoint is diagnostic only; no caller may route
        // credentials with it. A missing report stays explicitly unknown.
        let mut mapped = BrowseError::region_mismatch(
            configured_region,
            "different region".to_owned(),
            error.endpoint.clone(),
        )
        .with_detail(detail)
        .with_service_diagnostics(error.code.clone(), error.host_id.clone());
        mapped.request_id = error.request_id.clone();
        mapped.error_code = error.ec.clone();
        return mapped;
    } else if error.is_object_unrestored() {
        BrowseErrorKind::NotRestored
    } else if error.is_already_exists() {
        BrowseErrorKind::AlreadyExists
    } else if error.is_not_found() {
        BrowseErrorKind::NotFound
    } else if error.http_status == 416 {
        BrowseErrorKind::RangeInvalid
    } else if error.http_status == 412 {
        BrowseErrorKind::Integrity
    } else if error.http_status == 408
        || error.http_status == 429
        || (500..=599).contains(&error.http_status)
    {
        BrowseErrorKind::Transient
    } else if (200..=299).contains(&error.http_status) {
        // OSS can return HTTP 200 with an <Error> document. Never success.
        BrowseErrorKind::Transient
    } else {
        BrowseErrorKind::Permanent
    };

    let mut mapped = BrowseError::new(kind)
        .with_detail(detail)
        .with_service_diagnostics(error.code.clone(), error.host_id.clone());
    mapped.request_id = error.request_id.clone();
    mapped.error_code = error.ec.clone();
    mapped
}

fn browse_service_detail(error: &ServiceError) -> String {
    // Only known codes are rendered as literals. Provider/proxy text, message
    // bodies and host ids are deliberately excluded; RequestId and EC are
    // retained separately as diagnostics.
    let mut detail = format!("HTTP {}", error.http_status);
    if let Some(code) = [
        "AccessDenied",
        "FileAlreadyExists",
        "FileImmutable",
        "InternalError",
        "InvalidAccessKeyId",
        "InvalidArgument",
        "InvalidBucketName",
        "InvalidDigest",
        "InvalidObjectState",
        "InvalidRange",
        "NoSuchBucket",
        "NoSuchKey",
        "NoSuchUpload",
        "PermanentRedirect",
        "PreconditionFailed",
        "RangeNotSatisfiable",
        "RestoreAlreadyInProgress",
        "SecurityTokenExpired",
        "SignatureDoesNotMatch",
    ]
    .into_iter()
    .find(|code| error.is_code(code))
    {
        detail.push_str(&format!(", code={code}"));
    }
    if error.may_have_applied {
        detail.push_str(", the mutation may have been applied");
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;
    use oss_native_sdk::InvalidInput;

    const REGION: &str = "cn-hangzhou";

    fn object_key() -> ObjectKey {
        ObjectKey::new("library/raw/a.NEF").unwrap()
    }

    fn service(status: u16, code: Option<&str>) -> SdkError {
        SdkError::Service(Box::new(ServiceError {
            http_status: status,
            code: code.map(str::to_owned),
            message: Some("synthetic".into()),
            request_id: Some("request-1".into()),
            host_id: Some("host-1".into()),
            ec: Some("ec-1".into()),
            endpoint: None,
            recommend_doc: None,
            server_time_ms: None,
            may_have_applied: status == 408 || status >= 500,
        }))
    }

    #[test]
    fn no_such_key_maps_missing_object_only_for_documented_404() {
        let error = map_error(Some(&object_key()), None, service(404, Some("NoSuchKey")));
        assert!(matches!(error, StorageError::MissingObject { .. }));

        let error = map_error(Some(&object_key()), None, service(403, Some("NoSuchKey")));
        assert!(matches!(error, StorageError::Permanent { .. }));
    }

    #[test]
    fn no_such_upload_maps_missing_upload_only_for_multipart_context() {
        let key = object_key();
        let error = map_error(
            Some(&key),
            Some("upload-1"),
            service(404, Some("NoSuchUpload")),
        );
        assert!(matches!(
            error,
            StorageError::MissingUpload { upload_id } if upload_id == "upload-1"
        ));

        let error = map_error(Some(&key), None, service(404, Some("NoSuchUpload")));
        assert!(matches!(error, StorageError::Permanent { .. }));

        let error = map_error(
            Some(&key),
            Some("upload-1"),
            service(404, Some("NoSuchKey")),
        );
        assert!(matches!(error, StorageError::MissingObject { .. }));
    }

    #[test]
    fn head_404_without_a_body_code_is_missing_object() {
        let error = map_head_error(&object_key(), service(404, None));
        assert!(matches!(error, StorageError::MissingObject { .. }));

        let error = map_head_error(&object_key(), service(404, Some("NoSuchKey")));
        assert!(matches!(error, StorageError::MissingObject { .. }));

        let error = map_head_error(&object_key(), service(404, Some("NoSuchBucket")));
        assert!(matches!(error, StorageError::Permanent { .. }));

        let error = map_head_error(&object_key(), service(404, Some("NoSuchUpload")));
        assert!(matches!(error, StorageError::Permanent { .. }));
        assert!(!error.is_missing_object());
    }

    #[test]
    fn unclassified_404_is_never_missing() {
        let error = map_error(Some(&object_key()), Some("upload-1"), service(404, None));
        assert!(matches!(error, StorageError::Permanent { .. }));
        assert!(!error.is_missing_object());
    }

    #[test]
    fn conflict_and_condition_codes_are_not_success() {
        let error = map_error(
            Some(&object_key()),
            Some("upload-1"),
            service(409, Some("FileAlreadyExists")),
        );
        assert!(matches!(error, StorageError::AlreadyExists { .. }));

        let error = map_error(
            Some(&object_key()),
            Some("upload-1"),
            service(409, Some("FileImmutable")),
        );
        assert!(matches!(error, StorageError::Conflict { .. }));

        let error = map_error(
            Some(&object_key()),
            Some("upload-1"),
            service(412, Some("PreconditionFailed")),
        );
        assert!(matches!(error, StorageError::Conflict { .. }));
    }

    #[test]
    fn server_errors_and_ambiguity_are_transient() {
        let error = map_error(
            Some(&object_key()),
            Some("upload-1"),
            service(500, Some("InternalError")),
        );
        assert!(error.is_transient());

        let error = SdkError::Service(Box::new(ServiceError {
            http_status: 200,
            code: Some("InternalError".into()),
            message: Some("still committing".into()),
            request_id: None,
            host_id: None,
            ec: None,
            endpoint: None,
            recommend_doc: None,
            server_time_ms: None,
            may_have_applied: true,
        }));
        let mapped = map_error(Some(&object_key()), Some("upload-1"), error);
        assert!(mapped.is_transient());
    }

    #[test]
    fn upload_part_http_timeout_preserves_status_and_ambiguity() {
        let deadline = Duration::from_secs(316);
        for (status, may_have_applied) in [(408, true), (504, false)] {
            let mut error = match service(status, None) {
                SdkError::Service(service) => *service,
                _ => unreachable!(),
            };
            error.may_have_applied = may_have_applied;
            let mapped = upload_part_http_timeout(
                3,
                8 * 1024 * 1024,
                deadline,
                &SdkError::Service(Box::new(error)),
            )
            .expect("HTTP 408/504 must be a typed upload-part timeout");
            assert!(matches!(
                mapped,
                StorageError::UploadPartTimeout {
                    number: 3,
                    size: 8_388_608,
                    deadline: mapped_deadline,
                    http_status: Some(mapped_status),
                    may_have_applied: mapped_may_have_applied,
                } if mapped_deadline == deadline
                    && mapped_status == status
                    && mapped_may_have_applied == may_have_applied
            ));
        }
    }

    #[test]
    fn upload_part_only_http_timeouts_are_typed() {
        let deadline = Duration::from_secs(5);
        for status in [500, 503, 429, 200, 404] {
            assert!(
                upload_part_http_timeout(1, 10, deadline, &service(status, None)).is_none(),
                "HTTP {status} is not an SDK service timeout"
            );
        }
    }

    #[test]
    fn upload_part_http_timeout_does_not_echo_service_text() {
        let mut error = match service(408, Some("RequestTimeout")) {
            SdkError::Service(service) => *service,
            _ => unreachable!(),
        };
        error.message = Some(
            "reflected https://proxy.example/callback?Signature=synthetic-signature Cookie: session"
                .into(),
        );
        error.request_id = Some("synthetic-request-id".into());
        error.host_id = Some("synthetic-host".into());
        error.ec = Some("synthetic-ec".into());
        let mapped = upload_part_http_timeout(
            7,
            1024,
            Duration::from_secs(2),
            &SdkError::Service(Box::new(error)),
        )
        .unwrap();
        let text = mapped.to_string();
        assert!(text.contains("http status Some(408)"));
        for secret in [
            "proxy.example",
            "Signature",
            "Cookie",
            "session",
            "synthetic-request-id",
            "synthetic-host",
            "synthetic-ec",
        ] {
            assert!(!text.contains(secret), "message leaked {secret}: {text}");
        }
    }

    #[test]
    fn initiate_5xx_is_terminal() {
        let key = object_key();
        let mapped = map_initiate_error(&key, service(500, Some("InternalError")));
        assert!(matches!(mapped, StorageError::Permanent { .. }));
    }

    #[test]
    fn invalid_input_is_permanent_and_sent_nowhere() {
        let error = SdkError::InvalidInput(InvalidInput {
            operation: Some(oss_native_sdk::Operation::UploadPart),
            message: "part number out of range".into(),
        });
        let mapped = map_error(Some(&object_key()), Some("upload-1"), error);
        assert!(matches!(mapped, StorageError::Permanent { .. }));
    }

    #[test]
    fn known_service_code_is_retained() {
        let error = map_error(
            Some(&object_key()),
            None,
            service(403, Some("AccessDenied")),
        );
        let text = error.to_string();
        assert!(text.contains("HTTP 403"));
        assert!(text.contains("code=AccessDenied"));
    }

    #[test]
    fn service_error_drops_arbitrary_diagnostic_values() {
        let error = SdkError::Service(Box::new(ServiceError {
            http_status: 403,
            code: Some("SyntheticOpaqueToken".into()),
            message: Some("Authorization: Bearer synthetic-bearer".into()),
            request_id: Some("Cookie: session=synthetic-session".into()),
            host_id: Some("https://proxy.example.test/?Signature=synthetic-signature".into()),
            ec: Some("synthetic-key-fragment".into()),
            endpoint: None,
            recommend_doc: None,
            server_time_ms: None,
            may_have_applied: false,
        }));
        let mapped = map_error(Some(&object_key()), None, error);
        assert!(matches!(mapped, StorageError::Permanent { .. }));
        let text = mapped.to_string();
        assert!(text.contains("HTTP 403"));
        for secret in [
            "SyntheticOpaqueToken",
            "synthetic-bearer",
            "synthetic-session",
            "synthetic-signature",
            "synthetic-key-fragment",
        ] {
            assert!(!text.contains(secret), "message leaked {secret}: {text}");
        }
    }

    #[test]
    fn initiate_ambiguous_error_does_not_echo_sdk_text() {
        // The SDK has no public constructor for OutcomeUnknown; this service
        // path is ambiguous for a 5xx and exercises the same sanitization.
        let key = object_key();
        let error = SdkError::Service(Box::new(ServiceError {
            http_status: 500,
            code: Some("InternalError".into()),
            message: Some(
                "reflected https://proxy.example/callback?Signature=sig Cookie: session=sess"
                    .into(),
            ),
            request_id: Some("init-req".into()),
            host_id: Some("init-host".into()),
            ec: Some("0026-00000003".into()),
            endpoint: None,
            recommend_doc: None,
            server_time_ms: None,
            may_have_applied: true,
        }));
        let text = map_initiate_error(&key, error).to_string();
        assert!(text.contains("InitiateMultipartUpload"));
        assert!(text.contains("InternalError"));
        assert!(!text.contains("init-req"));
        assert!(!text.contains("init-host"));
        assert!(!text.contains("0026-00000003"));
        assert!(!text.contains("still committing"));
        assert!(!text.contains("https://"));
        assert!(!text.contains("Signature"));
        assert!(!text.contains("Cookie"));
        assert!(!text.contains("session"));
    }

    fn browse_service(status: u16, code: Option<&str>) -> SdkError {
        SdkError::Service(Box::new(ServiceError {
            http_status: status,
            code: code.map(str::to_owned),
            message: Some("reflected Authorization: secret".into()),
            request_id: Some("browse-request".into()),
            host_id: Some("reflected-host.example".into()),
            ec: Some("browse-ec".into()),
            endpoint: None,
            recommend_doc: None,
            server_time_ms: None,
            may_have_applied: status == 408 || status >= 500,
        }))
    }

    #[test]
    fn browse_access_denied_keeps_request_id_and_ec_but_not_message() {
        let mapped = map_browse_error(REGION, browse_service(403, Some("AccessDenied")));
        assert!(matches!(mapped.kind, BrowseErrorKind::PermissionDenied));
        assert_eq!(mapped.request_id.as_deref(), Some("browse-request"));
        assert_eq!(mapped.error_code.as_deref(), Some("browse-ec"));
        assert_eq!(mapped.service_code(), Some("AccessDenied"));
        assert_eq!(mapped.host_id(), Some("reflected-host.example"));
        let text = mapped.to_string();
        assert!(!text.contains("reflected"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("reflected-host"));
    }

    #[test]
    fn browse_distinguishes_bad_key_signature_and_unrestored() {
        assert!(matches!(
            map_browse_error(REGION, browse_service(403, Some("InvalidAccessKeyId"))).kind,
            BrowseErrorKind::InvalidAccessKey
        ));
        assert!(matches!(
            map_browse_error(REGION, browse_service(403, Some("SignatureDoesNotMatch"))).kind,
            BrowseErrorKind::SignatureMismatch
        ));
        assert!(matches!(
            map_browse_error(REGION, browse_service(403, Some("InvalidObjectState"))).kind,
            BrowseErrorKind::NotRestored
        ));
        assert!(matches!(
            map_browse_error(REGION, browse_service(403, Some("UserDisable"))).kind,
            BrowseErrorKind::Permanent
        ));
        assert!(matches!(
            map_browse_error(REGION, browse_service(416, Some("InvalidRange"))).kind,
            BrowseErrorKind::RangeInvalid
        ));
        assert!(matches!(
            map_browse_error(REGION, browse_service(412, Some("PreconditionFailed"))).kind,
            BrowseErrorKind::Integrity
        ));
    }

    #[test]
    fn browse_wrong_region_reports_endpoint_but_does_not_use_it_for_routing() {
        let mut error = match browse_service(301, Some("PermanentRedirect")) {
            SdkError::Service(service) => *service,
            _ => unreachable!(),
        };
        error.endpoint = Some("oss-cn-shanghai.aliyuncs.com".into());
        let mapped = map_browse_error(REGION, SdkError::Service(Box::new(error)));
        match mapped.kind {
            BrowseErrorKind::RegionMismatch(details) => {
                assert_eq!(details.expected, REGION);
                assert_eq!(
                    details.endpoint.as_deref(),
                    Some("oss-cn-shanghai.aliyuncs.com")
                );
            }
            other => panic!("expected region mismatch, got {other:?}"),
        }
        assert_eq!(mapped.request_id.as_deref(), Some("browse-request"));
        assert_eq!(mapped.error_code.as_deref(), Some("browse-ec"));
    }

    #[test]
    fn browse_head_missing_object_and_missing_bucket_are_not_conflated() {
        let key = object_key();
        let missing = map_browse_head_error(REGION, browse_service(404, None));
        assert!(matches!(missing.kind, BrowseErrorKind::NotFound));
        let missing_bucket =
            map_browse_head_error(REGION, browse_service(404, Some("NoSuchBucket")));
        assert!(matches!(missing_bucket.kind, BrowseErrorKind::Permanent));
        assert!(!missing_bucket.to_string().contains("reflected"));
        let _ = key;
    }

    #[test]
    fn invalid_input_error_does_not_echo_sdk_message() {
        let error = SdkError::InvalidInput(InvalidInput {
            operation: Some(oss_native_sdk::Operation::UploadPart),
            message: "part number out of range; secret=do-not-log".into(),
        });
        let text = map_error(Some(&object_key()), Some("upload-1"), error).to_string();
        assert!(text.contains("UploadPart"));
        assert!(!text.contains("secret="));
        assert!(!text.contains("do-not-log"));
    }
}
