// SPDX-License-Identifier: Apache-2.0
//! Explicit OSS endpoint, region and copy-prefix configuration.

use std::fmt;
use std::time::Duration;

/// Provider name used in the durable ObjPort target scope.
pub const PROVIDER: &str = "oss";

/// Base allowance for one multipart `UploadPart` before any byte-dependent
/// transfer budget is added. This covers connection setup and response time.
pub const UPLOAD_PART_TIMEOUT_BASE: Duration = Duration::from_secs(60);

/// Conservative transfer allowance: one second per 32 KiB of part data.
///
/// The default 8 MiB part therefore gets 256 seconds of transfer allowance and
/// an exact 316-second deadline. This is deliberately conservative so a slow
/// but progressing upload is not mistaken for a stalled one.
pub const UPLOAD_PART_TIMEOUT_BYTES_PER_SECOND: u64 = 32 * 1024;

/// Largest part size the ObjPort upload engine can plan (5 GiB). This is used
/// only to size the dedicated UploadPart client's per-read timeout so it can
/// never preempt the exact per-part deadline; it is not an upload policy.
const MAX_UPLOAD_PART_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Exact elapsed-time budget for a single multipart `UploadPart` request.
///
/// The deadline is `base + ceil(size / bytes_per_second)`. The adapter derives
/// it from the part's actual byte length; it never uses one fixed timeout for
/// all parts. Tests may construct a smaller policy to exercise the same code
/// path without waiting for production-sized transfers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadPartTimeoutPolicy {
    base: Duration,
    bytes_per_second: u64,
}

impl UploadPartTimeoutPolicy {
    /// The production policy: 60 seconds plus one second per 32 KiB.
    pub const DEFAULT: Self = Self {
        base: UPLOAD_PART_TIMEOUT_BASE,
        bytes_per_second: UPLOAD_PART_TIMEOUT_BYTES_PER_SECOND,
    };

    /// Build a policy. `bytes_per_second` must be positive; a zero rate cannot
    /// produce a finite transfer allowance.
    pub fn new(base: Duration, bytes_per_second: u64) -> Result<Self, OssConfigError> {
        if bytes_per_second == 0 {
            return Err(OssConfigError::new(
                "the upload-part transfer allowance must be greater than zero",
            ));
        }
        Ok(Self {
            base,
            bytes_per_second,
        })
    }

    pub fn base(&self) -> Duration {
        self.base
    }

    pub fn bytes_per_second(&self) -> u64 {
        self.bytes_per_second
    }

    /// Exact elapsed deadline for one part of `size` bytes.
    ///
    /// The transfer allowance is rounded up to whole seconds so integer
    /// deadlines stay exact and reproducible across platforms.
    pub fn deadline_for(&self, size: u64) -> Duration {
        self.base + Duration::from_secs(size.div_ceil(self.bytes_per_second))
    }

    /// Per-read timeout for the dedicated UploadPart SDK client.
    ///
    /// A single SDK client cannot take a per-request timeout, so it is built
    /// with the largest deadline any allowed part can derive. The exact
    /// per-part deadline is enforced by the adapter around each request. This
    /// keeps the SDK's 60-second read default from firing first on a slow but
    /// still-authorized part.
    pub(crate) fn client_read_timeout(&self) -> Duration {
        self.deadline_for(MAX_UPLOAD_PART_BYTES)
    }
}

impl Default for UploadPartTimeoutPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Conservative same-key `CopyObject` bound for class-changing transitions.
///
/// OSS documents a 1 GB destination limit when a copy changes the storage class
/// or encryption. ObjPort uses 1,000,000,000 bytes, not 1 GiB, as its explicit
/// conservative boundary.
pub const COPY_TRANSITION_MAX_BYTES: u64 = 1_000_000_000;

/// Explicit OSS transfer-acceleration endpoint (global acceleration host).
///
/// Callers outside mainland China can pass the overseas acceleration host with
/// [`OssConfig::with_endpoint`] instead.
pub const ACCELERATED_ENDPOINT: &str = "oss-accelerate.aliyuncs.com";

/// Non-secret OSS adapter configuration.
///
/// Credentials are deliberately not part of this type; they are passed to
/// [`crate::OssStorage::new`] and moved into the SDK client.
#[derive(Clone, PartialEq, Eq)]
pub struct OssConfig {
    bucket: String,
    region: String,
    endpoint: Option<String>,
    exclusive_prefix: Option<String>,
}

/// Debug output deliberately never renders the raw endpoint value.
///
/// `OssConfig` is publicly constructible and `with_endpoint` performs no
/// validation, so an unvalidated endpoint can contain userinfo, query
/// parameters or other reflected secret material. Rendering only its presence
/// keeps diagnostics useful without copying that value into logs or errors.
impl fmt::Debug for OssConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OssConfig")
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("endpoint", &self.endpoint.as_ref().map(|_| "<configured>"))
            .field("exclusive_prefix", &self.exclusive_prefix)
            .finish()
    }
}

impl OssConfig {
    /// Configure a regional bucket. When no endpoint override is supplied the
    /// virtual-host endpoint is `oss-{region}.aliyuncs.com`.
    pub fn new(bucket: impl Into<String>, region: impl Into<String>) -> Self {
        Self {
            bucket: bucket.into(),
            region: region.into(),
            endpoint: None,
            exclusive_prefix: None,
        }
    }

    /// Use an explicit OSS endpoint host, or a full `http(s)` URL for a loopback
    /// test server. This is also how an overseas acceleration endpoint is
    /// selected explicitly.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Select the global OSS transfer-acceleration endpoint explicitly.
    #[must_use]
    pub fn with_accelerated_endpoint(self) -> Self {
        self.with_endpoint(ACCELERATED_ENDPOINT)
    }

    /// Legacy compatibility setting. Same-key transitions no longer require an
    /// exclusive prefix; they rely on the immediate source-ETag condition and
    /// explicit app confirmation. The value is retained for source
    /// compatibility and is not sent on the wire.
    #[must_use]
    pub fn with_exclusive_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.exclusive_prefix = Some(prefix.into());
        self
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// The explicit endpoint override, if any.
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    /// The legacy exclusive-prefix setting, if any.
    pub fn exclusive_prefix(&self) -> Option<&str> {
        self.exclusive_prefix.as_deref()
    }

    pub(crate) fn endpoint_host(&self) -> String {
        match self.endpoint.as_deref() {
            Some(endpoint) => endpoint.to_owned(),
            None => format!("oss-{}.aliyuncs.com", self.region),
        }
    }

    /// Endpoint used for bucket-level control requests such as
    /// `GetBucketVersioning`.
    ///
    /// A transfer-accelerated data endpoint must not carry the versioning
    /// preflight. The control client therefore uses the normal regional host
    /// whenever the data endpoint is one of the documented acceleration hosts.
    /// Explicit non-accelerated endpoints (including loopback test servers) are
    /// preserved so tests and private deployments do not contact public OSS.
    pub(crate) fn control_endpoint_host(&self) -> String {
        let regional = || format!("oss-{}.aliyuncs.com", self.region);
        let Some(endpoint) = self.endpoint.as_deref() else {
            return regional();
        };
        let host = endpoint
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(endpoint);
        let host = host
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(host)
            .to_ascii_lowercase();
        if host.contains("accelerate") {
            regional()
        } else {
            endpoint.to_owned()
        }
    }

    pub(crate) fn validate(&self) -> Result<(), OssConfigError> {
        if self.bucket.trim().is_empty() {
            return Err(OssConfigError::new("bucket must not be empty"));
        }
        if self.region.trim().is_empty() {
            return Err(OssConfigError::new("region must not be empty"));
        }
        if self
            .endpoint
            .as_deref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(OssConfigError::new("endpoint must not be empty"));
        }
        Ok(())
    }
}

/// Local configuration error. It never contains credential material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OssConfigError {
    message: String,
}

impl OssConfigError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for OssConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid OSS configuration: {}", self.message)
    }
}

impl std::error::Error for OssConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regional_endpoint_is_derived_from_region() {
        let config = OssConfig::new("bucket", "cn-hangzhou");
        assert_eq!(config.endpoint_host(), "oss-cn-hangzhou.aliyuncs.com");
    }

    #[test]
    fn acceleration_and_explicit_endpoints_are_explicit() {
        let accelerated = OssConfig::new("bucket", "cn-hangzhou").with_accelerated_endpoint();
        assert_eq!(accelerated.endpoint_host(), ACCELERATED_ENDPOINT);
        assert_eq!(
            accelerated.control_endpoint_host(),
            "oss-cn-hangzhou.aliyuncs.com",
            "versioning preflight must use the regional non-accelerated host"
        );

        let overseas = OssConfig::new("bucket", "cn-hongkong")
            .with_endpoint("oss-accelerate-overseas.aliyuncs.com");
        assert_eq!(
            overseas.endpoint_host(),
            "oss-accelerate-overseas.aliyuncs.com"
        );
        assert_eq!(
            overseas.control_endpoint_host(),
            "oss-cn-hongkong.aliyuncs.com"
        );

        let loopback =
            OssConfig::new("bucket", "cn-hangzhou").with_endpoint("http://127.0.0.1:9000");
        assert_eq!(loopback.control_endpoint_host(), "http://127.0.0.1:9000");
    }

    #[test]
    fn upload_part_deadline_is_size_based_and_rounded_up() {
        let policy = UploadPartTimeoutPolicy::default();
        assert_eq!(
            policy.deadline_for(8 * 1024 * 1024),
            Duration::from_secs(316),
            "the default 8 MiB part gets 60 s + 256 s"
        );
        assert_eq!(
            policy.deadline_for(0),
            Duration::from_secs(60),
            "an empty part gets only the base allowance"
        );
        assert_eq!(
            policy.deadline_for(1),
            Duration::from_secs(61),
            "a non-empty transfer allowance is rounded up to a whole second"
        );
        assert_eq!(
            policy.deadline_for(32 * 1024 + 1),
            Duration::from_secs(62),
            "one byte over a whole second rounds up"
        );

        let smaller = UploadPartTimeoutPolicy::new(Duration::from_millis(150), 100 * 1024).unwrap();
        assert_eq!(
            smaller.deadline_for(100 * 1024),
            Duration::from_millis(1150)
        );
        assert_eq!(smaller.deadline_for(1), Duration::from_millis(1150));
    }

    #[test]
    fn upload_part_policy_rejects_a_zero_transfer_rate() {
        assert!(UploadPartTimeoutPolicy::new(Duration::from_secs(1), 0).is_err());
    }

    #[test]
    fn upload_part_client_read_timeout_never_preempts_the_largest_part() {
        // The dedicated client cannot take a per-request read timeout, so its
        // per-read timeout must cover the largest deadline the policy can
        // derive. Otherwise the SDK's default would fire before the adapter's
        // exact elapsed deadline on a slow final chunk.
        for policy in [
            UploadPartTimeoutPolicy::default(),
            UploadPartTimeoutPolicy::new(Duration::from_millis(150), 100 * 1024).unwrap(),
        ] {
            let max_part = 5 * 1024 * 1024 * 1024;
            assert_eq!(
                policy.client_read_timeout(),
                policy.deadline_for(max_part),
                "the read timeout must not be shorter than any allowed part deadline"
            );
            assert!(policy.client_read_timeout() > policy.base());
        }
    }

    #[test]
    fn empty_configuration_fields_are_rejected() {
        assert!(OssConfig::new("", "cn-hangzhou").validate().is_err());
        assert!(OssConfig::new("bucket", "").validate().is_err());
        assert!(OssConfig::new("bucket", "cn-hangzhou")
            .with_endpoint(" ")
            .validate()
            .is_err());
    }

    #[test]
    fn debug_does_not_include_credentials() {
        // The config has no credential field at all; this checks that the
        // rendered configuration stays limited to non-secret routing data.
        let text = format!("{:?}", OssConfig::new("bucket", "cn-hangzhou"));
        assert!(text.contains("bucket"));
        assert!(text.contains("cn-hangzhou"));
        assert!(!text.contains("access-key"));
        assert!(!text.contains("secret"));
    }

    #[test]
    fn debug_redacts_an_unvalidated_endpoint_value() {
        // `with_endpoint` performs no validation, so a caller-supplied value
        // may contain userinfo, query signatures or fragments. None of it may
        // reach Debug output.
        let config = OssConfig::new("bucket", "cn-hangzhou").with_endpoint(
            "https://access-key:very-secret@proxy.example.test/oss?OSSAccessKeyId=key&Signature=sig#fragment",
        );
        let text = format!("{config:?}");
        assert!(text.contains("<configured>"));
        assert!(text.contains("bucket"));
        assert!(text.contains("cn-hangzhou"));
        for secret in [
            "access-key",
            "very-secret",
            "proxy.example.test",
            "OSSAccessKeyId",
            "Signature",
            "fragment",
        ] {
            assert!(!text.contains(secret), "Debug leaked {secret}: {text}");
        }
    }
}
