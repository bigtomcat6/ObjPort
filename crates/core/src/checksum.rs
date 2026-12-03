use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Checksums the engine can ask a provider for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChecksumAlgorithm {
    Sha256,
    Crc64Xz,
}

impl ChecksumAlgorithm {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Crc64Xz => "crc64-xz",
        }
    }
}

impl fmt::Display for ChecksumAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A checksum value in lower-case hex, tagged with the algorithm that produced it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checksum {
    algorithm: ChecksumAlgorithm,
    value: String,
}

impl Checksum {
    pub fn new(algorithm: ChecksumAlgorithm, value: impl Into<String>) -> Self {
        Self {
            algorithm,
            value: value.into().to_ascii_lowercase(),
        }
    }

    pub fn sha256(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        Self::new(ChecksumAlgorithm::Sha256, hex::encode(digest))
    }

    pub fn crc64_xz(bytes: &[u8]) -> Self {
        let crc = crc::Crc::<u64>::new(&crc::CRC_64_XZ);
        Self::new(
            ChecksumAlgorithm::Crc64Xz,
            format!("{:016x}", crc.checksum(bytes)),
        )
    }

    pub fn algorithm(&self) -> ChecksumAlgorithm {
        self.algorithm
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

/// The checksum facilities a provider exposes for multipart parts and metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksumSupport {
    pub sha256_metadata: bool,
    pub crc64_xz: bool,
}

impl ChecksumSupport {
    /// Prefer the provider-native CRC over SHA-256 for part verification.
    pub fn preferred_part_algorithm(&self) -> Option<ChecksumAlgorithm> {
        if self.crc64_xz {
            Some(ChecksumAlgorithm::Crc64Xz)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc64_xz_empty_vector() {
        assert_eq!(Checksum::crc64_xz(b"").value(), "0000000000000000");
    }

    #[test]
    fn checksum_support_prefers_crc64() {
        let support = ChecksumSupport {
            sha256_metadata: true,
            crc64_xz: true,
        };
        assert_eq!(
            support.preferred_part_algorithm(),
            Some(ChecksumAlgorithm::Crc64Xz)
        );
        let sha_only = ChecksumSupport {
            sha256_metadata: true,
            crc64_xz: false,
        };
        assert_eq!(sha_only.preferred_part_algorithm(), None);
    }
}
