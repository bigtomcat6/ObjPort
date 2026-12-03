// SPDX-License-Identifier: Apache-2.0
//! Explicit OSS endpoint, region and copy-prefix configuration.

use std::fmt;

/// Provider name used in the durable ObjPort target scope.
pub const PROVIDER: &str = "oss";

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
