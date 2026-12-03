// SPDX-License-Identifier: Apache-2.0
//! Pure mappings between OSS wire values and ObjPort's storage contract.

use std::collections::BTreeMap;

use objport_core::{Checksum, ChecksumAlgorithm, ObjectIdentity, PortableMetadata, StorageClass};
use oss_native_sdk::{
    ETag, HeadObjectResponse, ServerSideEncryption, StorageClass as OssStorageClass,
};

/// User-metadata name carrying the portable business SHA-256.
pub(crate) const SHA256_METADATA: &str = "sha256";

/// User-metadata name carrying the durable upload attempt token.
pub(crate) const ATTEMPT_TOKEN_METADATA: &str = "attempt-token";

/// Convert OSS's decimal CRC64 value to the canonical 16-digit lower-case hex
/// form used by `objport_core::Checksum`.
pub(crate) fn crc64_checksum(value: u64) -> Checksum {
    Checksum::new(ChecksumAlgorithm::Crc64Xz, format!("{value:016x}"))
}

/// Validate and build the portable metadata headers used by Initiate and Copy.
pub(crate) fn portable_metadata_headers(
    metadata: &PortableMetadata,
) -> Result<BTreeMap<String, String>, String> {
    if metadata.sha256.algorithm() != ChecksumAlgorithm::Sha256 {
        return Err("portable metadata SHA-256 is not a SHA-256 checksum".into());
    }
    let sha256 = metadata.sha256.value();
    if !is_sha256_hex(sha256) {
        return Err("portable metadata SHA-256 is not 64 hexadecimal bytes".into());
    }
    let token = metadata.attempt_token.as_str();
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("portable attempt token is empty, too long, or not printable ASCII".into());
    }

    Ok(BTreeMap::from([
        (SHA256_METADATA.to_owned(), sha256.to_owned()),
        (ATTEMPT_TOKEN_METADATA.to_owned(), token.to_owned()),
    ]))
}

/// Parse the portable SHA-256 from HEAD metadata. Absence is distinguished from
/// a malformed value; malformed owned metadata is an integrity failure.
pub(crate) fn sha256_from_head_metadata(
    metadata: &BTreeMap<String, String>,
) -> Result<Option<Checksum>, String> {
    match metadata.get(SHA256_METADATA) {
        None => Ok(None),
        Some(value) if is_sha256_hex(value) => {
            Ok(Some(Checksum::new(ChecksumAlgorithm::Sha256, value)))
        }
        Some(_) => Err("owned SHA-256 metadata is malformed".into()),
    }
}

/// Parse the portable attempt token from HEAD metadata.
pub(crate) fn attempt_token_from_head_metadata(
    metadata: &BTreeMap<String, String>,
) -> Result<Option<String>, String> {
    match metadata.get(ATTEMPT_TOKEN_METADATA) {
        None => Ok(None),
        Some(value) if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic()) => {
            Ok(Some(value.clone()))
        }
        Some(_) => Err("owned attempt-token metadata is malformed".into()),
    }
}

/// Map a HEAD/Observed OSS storage class into the provider-neutral class.
pub(crate) fn storage_class_from_oss(class: OssStorageClass) -> Result<StorageClass, String> {
    match class {
        OssStorageClass::Standard => Ok(StorageClass::Standard),
        OssStorageClass::Ia => Ok(StorageClass::Ia),
        OssStorageClass::Archive => Ok(StorageClass::Archive),
        OssStorageClass::ColdArchive => Ok(StorageClass::ColdArchive),
        OssStorageClass::DeepColdArchive => Ok(StorageClass::DeepColdArchive),
        OssStorageClass::Unknown => Err("OSS returned an unrecognized storage class".into()),
    }
}

/// Map a provider-neutral storage class to the OSS request value.
pub(crate) fn storage_class_to_oss(class: StorageClass) -> OssStorageClass {
    match class {
        StorageClass::Standard => OssStorageClass::Standard,
        StorageClass::Ia => OssStorageClass::Ia,
        StorageClass::Archive => OssStorageClass::Archive,
        StorageClass::ColdArchive => OssStorageClass::ColdArchive,
        StorageClass::DeepColdArchive => OssStorageClass::DeepColdArchive,
    }
}

/// Map an OSS ETag/version pair to the persisted object identity. ETag quotes
/// are preserved exactly.
pub(crate) fn object_identity(etag: Option<&ETag>, version_id: Option<String>) -> ObjectIdentity {
    ObjectIdentity {
        etag: etag.map(|value| value.as_str().to_owned()),
        version_id: version_id.filter(|value| !value.is_empty()),
    }
}

/// Decide which server-side encryption may be sent explicitly on a same-key
/// copy. Encryption is never inherited by `CopyObject`, so source encryption
/// that cannot be reproduced exactly is refused.
pub(crate) fn copy_encryption(
    head: &HeadObjectResponse,
) -> Result<Option<ServerSideEncryption>, String> {
    if head.server_side_data_encryption.is_some() {
        return Err(
            "source uses server-side data encryption that CopyObject cannot preserve".into(),
        );
    }
    match &head.server_side_encryption {
        None => Ok(None),
        Some(ServerSideEncryption::Aes256) => Ok(Some(ServerSideEncryption::Aes256)),
        Some(ServerSideEncryption::Kms {
            key_id: Some(key_id),
        }) if !key_id.trim().is_empty() => Ok(Some(ServerSideEncryption::Kms {
            key_id: Some(key_id.clone()),
        })),
        Some(ServerSideEncryption::Kms { .. }) => {
            Err("source KMS encryption has no explicit key id to preserve".into())
        }
        Some(ServerSideEncryption::Sm4) => {
            Err("source SM4 encryption is not safely reproducible on CopyObject".into())
        }
        Some(ServerSideEncryption::Other(_)) => {
            Err("source encryption algorithm is not recognized and cannot be preserved".into())
        }
    }
}

/// Whether a copy response demonstrates that source encryption was preserved
/// by the automatic app-owned transition. An unencrypted source may become
/// encrypted through bucket defaults; that is not a loss, so it is accepted.
/// A missing or different destination algorithm for an encrypted source is
/// rejected.
///
/// A manual preserved copy must use [`manual_copy_encryption_preserved`]
/// instead: that path promises exact preservation and cannot borrow this
/// tolerance.
pub(crate) fn copy_encryption_preserved(
    source: Option<&ServerSideEncryption>,
    copied: Option<&ServerSideEncryption>,
) -> bool {
    match source {
        None => true,
        Some(source) => copied == Some(source),
    }
}

/// Whether a post-copy HEAD proves that a manual preserved copy reproduced the
/// source protection exactly.
///
/// This comparison is deliberately stricter than [`copy_encryption_preserved`]
/// because a manual copy's contract is exact preservation:
///
/// - a plaintext source must remain plaintext (a bucket-default AES256 result
///   is a mismatch, not acceptable tolerance);
/// - an AES256 source must report AES256;
/// - a KMS source must report the same explicit key id, never only the
///   algorithm;
/// - server-side data encryption cannot be replayed by `CopyObject`, so its
///   presence in either the source or the destination observation is a
///   mismatch.
pub(crate) fn manual_copy_encryption_preserved(
    source: &HeadObjectResponse,
    destination: &HeadObjectResponse,
) -> bool {
    if source.server_side_data_encryption.is_some()
        || destination.server_side_data_encryption.is_some()
    {
        return false;
    }
    match (
        source.server_side_encryption.as_ref(),
        destination.server_side_encryption.as_ref(),
    ) {
        (None, None) => true,
        (Some(ServerSideEncryption::Aes256), Some(ServerSideEncryption::Aes256)) => true,
        (
            Some(ServerSideEncryption::Kms {
                key_id: Some(source_key_id),
            }),
            Some(ServerSideEncryption::Kms {
                key_id: Some(destination_key_id),
            }),
        ) => !source_key_id.trim().is_empty() && source_key_id == destination_key_id,
        _ => false,
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use objport_core::{Checksum, PortableMetadata};

    fn sha256(value: &str) -> Checksum {
        Checksum::new(ChecksumAlgorithm::Sha256, value)
    }

    #[test]
    fn crc64_is_canonical_lower_hex() {
        assert_eq!(crc64_checksum(u64::MAX).value(), "ffffffffffffffff");
        assert_eq!(crc64_checksum(123456789).value(), "00000000075bcd15");
        assert_eq!(crc64_checksum(0).value(), "0000000000000000");
    }

    #[test]
    fn storage_classes_round_trip_and_unknown_is_rejected() {
        for class in [
            StorageClass::Standard,
            StorageClass::Ia,
            StorageClass::Archive,
            StorageClass::ColdArchive,
            StorageClass::DeepColdArchive,
        ] {
            assert_eq!(
                storage_class_from_oss(storage_class_to_oss(class)),
                Ok(class)
            );
        }
        assert!(storage_class_from_oss(OssStorageClass::Unknown).is_err());
    }

    #[test]
    fn portable_metadata_uses_fixed_names_and_validates_values() {
        let token = "synthetic-attempt-token";
        let metadata = PortableMetadata {
            sha256: sha256(&"a".repeat(64)),
            attempt_token: token.into(),
        };
        let headers = portable_metadata_headers(&metadata).unwrap();
        assert_eq!(headers.get(SHA256_METADATA).unwrap(), &"a".repeat(64));
        assert_eq!(headers.get(ATTEMPT_TOKEN_METADATA).unwrap(), token);

        let bad_sha = PortableMetadata {
            sha256: sha256("not-a-digest"),
            attempt_token: token.into(),
        };
        assert!(portable_metadata_headers(&bad_sha).is_err());

        let bad_token = PortableMetadata {
            sha256: sha256(&"a".repeat(64)),
            attempt_token: "has space".into(),
        };
        assert!(portable_metadata_headers(&bad_token).is_err());
    }

    #[test]
    fn head_metadata_distinguishes_absent_from_malformed() {
        let mut metadata = BTreeMap::new();
        assert_eq!(sha256_from_head_metadata(&metadata).unwrap(), None);
        assert_eq!(attempt_token_from_head_metadata(&metadata).unwrap(), None);

        metadata.insert(SHA256_METADATA.into(), "b".repeat(64));
        metadata.insert(
            ATTEMPT_TOKEN_METADATA.into(),
            "synthetic-attempt-token".into(),
        );
        assert_eq!(
            sha256_from_head_metadata(&metadata)
                .unwrap()
                .unwrap()
                .value(),
            "b".repeat(64)
        );
        assert_eq!(
            attempt_token_from_head_metadata(&metadata)
                .unwrap()
                .unwrap(),
            "synthetic-attempt-token"
        );

        metadata.insert(SHA256_METADATA.into(), "garbage".into());
        assert!(sha256_from_head_metadata(&metadata).is_err());
        metadata.insert(SHA256_METADATA.into(), "b".repeat(64));
        metadata.insert(ATTEMPT_TOKEN_METADATA.into(), "bad token".into());
        assert!(attempt_token_from_head_metadata(&metadata).is_err());
    }

    #[test]
    fn etag_quotes_are_preserved_in_identity() {
        let etag = ETag::parse("\"ABC123\"").unwrap();
        let identity = object_identity(Some(&etag), Some(String::new()));
        assert_eq!(identity.etag.as_deref(), Some("\"ABC123\""));
        assert_eq!(identity.version_id, None);
    }

    #[test]
    fn copy_encryption_only_supports_safe_algorithms() {
        let mut response = HeadObjectResponse::default();
        assert_eq!(copy_encryption(&response).unwrap(), None);

        response.server_side_encryption = Some(ServerSideEncryption::Aes256);
        assert_eq!(
            copy_encryption(&response).unwrap(),
            Some(ServerSideEncryption::Aes256)
        );

        response.server_side_encryption = Some(ServerSideEncryption::Kms {
            key_id: Some("key-1".into()),
        });
        assert_eq!(
            copy_encryption(&response).unwrap(),
            Some(ServerSideEncryption::Kms {
                key_id: Some("key-1".into())
            })
        );

        response.server_side_encryption = Some(ServerSideEncryption::Kms { key_id: None });
        assert!(copy_encryption(&response).is_err());

        response.server_side_encryption = Some(ServerSideEncryption::Sm4);
        assert!(copy_encryption(&response).is_err());

        response.server_side_encryption = Some(ServerSideEncryption::Other("custom".into()));
        assert!(copy_encryption(&response).is_err());

        response.server_side_encryption = Some(ServerSideEncryption::Aes256);
        response.server_side_data_encryption = Some("SM4".into());
        assert!(copy_encryption(&response).is_err());
    }

    fn head_with_encryption(
        encryption: Option<ServerSideEncryption>,
        data_encryption: Option<&str>,
    ) -> HeadObjectResponse {
        HeadObjectResponse {
            server_side_encryption: encryption,
            server_side_data_encryption: data_encryption.map(ToOwned::to_owned),
            ..HeadObjectResponse::default()
        }
    }

    #[test]
    fn encryption_preservation_requires_exact_destination_algorithm() {
        let aes = ServerSideEncryption::Aes256;
        assert!(copy_encryption_preserved(None, None));
        assert!(copy_encryption_preserved(None, Some(&aes)));
        assert!(copy_encryption_preserved(Some(&aes), Some(&aes)));
        assert!(!copy_encryption_preserved(Some(&aes), None));
        assert!(!copy_encryption_preserved(
            Some(&aes),
            Some(&ServerSideEncryption::Sm4)
        ));
    }

    #[test]
    fn manual_encryption_preservation_is_exact_without_the_automatic_tolerance() {
        // The automatic transition tolerates a plaintext source becoming
        // encrypted through bucket defaults. A manual preserved copy must not.
        assert!(copy_encryption_preserved(
            None,
            Some(&ServerSideEncryption::Aes256)
        ));
        assert!(!manual_copy_encryption_preserved(
            &head_with_encryption(None, None),
            &head_with_encryption(Some(ServerSideEncryption::Aes256), None),
        ));

        assert!(manual_copy_encryption_preserved(
            &head_with_encryption(None, None),
            &head_with_encryption(None, None),
        ));
        assert!(manual_copy_encryption_preserved(
            &head_with_encryption(Some(ServerSideEncryption::Aes256), None),
            &head_with_encryption(Some(ServerSideEncryption::Aes256), None),
        ));
        assert!(!manual_copy_encryption_preserved(
            &head_with_encryption(Some(ServerSideEncryption::Aes256), None),
            &head_with_encryption(None, None),
        ));

        let source_kms = head_with_encryption(
            Some(ServerSideEncryption::Kms {
                key_id: Some("key-1".into()),
            }),
            None,
        );
        assert!(manual_copy_encryption_preserved(
            &source_kms,
            &head_with_encryption(
                Some(ServerSideEncryption::Kms {
                    key_id: Some("key-1".into()),
                }),
                None,
            ),
        ));
        for destination in [
            ServerSideEncryption::Kms {
                key_id: Some("key-2".into()),
            },
            ServerSideEncryption::Kms { key_id: None },
            ServerSideEncryption::Aes256,
        ] {
            assert!(!manual_copy_encryption_preserved(
                &source_kms,
                &head_with_encryption(Some(destination), None),
            ));
        }
        // A KMS source without an explicit key id can never prove exact
        // preservation, even when the destination repeats the same ambiguity.
        let orphan_kms =
            head_with_encryption(Some(ServerSideEncryption::Kms { key_id: None }), None);
        assert!(!manual_copy_encryption_preserved(&orphan_kms, &orphan_kms));

        // Server-side data encryption is rejected in either snapshot.
        assert!(!manual_copy_encryption_preserved(
            &head_with_encryption(Some(ServerSideEncryption::Aes256), Some("SM4")),
            &head_with_encryption(Some(ServerSideEncryption::Aes256), None),
        ));
        assert!(!manual_copy_encryption_preserved(
            &head_with_encryption(None, None),
            &head_with_encryption(None, Some("SM4")),
        ));
        assert!(!manual_copy_encryption_preserved(
            &head_with_encryption(None, None),
            &head_with_encryption(Some(ServerSideEncryption::Other("custom".into())), None),
        ));
    }
}
