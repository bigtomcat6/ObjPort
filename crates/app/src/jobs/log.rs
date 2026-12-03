// SPDX-License-Identifier: Apache-2.0
//! Sanitized job logs.
//!
//! Logs are intentionally structured: provider `RequestId`, `HostId`, `Code`
//! and `EC` are retained for diagnosis, while authorization headers, signed
//! query credentials, STS tokens, cookies and access-key material are removed
//! before a line can leave the worker. There is no credential type in this
//! module, so a job cannot accidentally log a secret it was never given.

use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::jobs::browse::Diagnostics;
use crate::jobs::queue::JobId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Info,
    Warning,
    Error,
}

impl LogLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobLog {
    pub at_unix_millis: u128,
    pub level: LogLevel,
    pub job_id: Option<JobId>,
    pub message: String,
    pub request_id: Option<String>,
    pub host_id: Option<String>,
    pub code: Option<String>,
    pub ec: Option<String>,
}

impl JobLog {
    pub fn new(level: LogLevel, job_id: Option<JobId>, message: impl Into<String>) -> Self {
        Self {
            at_unix_millis: unix_millis(),
            level,
            job_id,
            message: sanitize_log_text(&message.into()),
            request_id: None,
            host_id: None,
            code: None,
            ec: None,
        }
    }

    pub fn with_diagnostics(mut self, diagnostics: &Diagnostics) -> Self {
        // RequestId is diagnostic, never a credential; keep it verbatim.
        self.request_id = diagnostics.request_id.clone();
        self.host_id = diagnostics.host_id.clone();
        self.code = diagnostics.code.clone();
        self.ec = diagnostics.ec.clone();
        self
    }

    pub fn line(&self) -> String {
        let mut line = format!("{} {}", self.at_unix_millis, self.level.label());
        if let Some(job_id) = self.job_id {
            line.push_str(&format!(" job={job_id}"));
        }
        if let Some(request_id) = &self.request_id {
            line.push_str(&format!(" RequestId={request_id}"));
        }
        if let Some(host_id) = &self.host_id {
            line.push_str(&format!(" HostId={host_id}"));
        }
        if let Some(code) = &self.code {
            line.push_str(&format!(" Code={code}"));
        }
        if let Some(ec) = &self.ec {
            line.push_str(&format!(" EC={ec}"));
        }
        line.push(' ');
        line.push_str(&self.message);
        line
    }
}

impl fmt::Display for JobLog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.line())
    }
}

pub(crate) struct LogStore {
    entries: Mutex<Vec<JobLog>>,
    capacity: usize,
    path: Option<PathBuf>,
}

impl LogStore {
    pub(crate) fn new(capacity: usize, path: Option<PathBuf>) -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            capacity: capacity.max(1),
            path,
        }
    }

    pub(crate) fn push(&self, entry: JobLog) {
        if let Some(path) = &self.path {
            append_line(path, &entry.line());
        }
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.push(entry);
        if entries.len() > self.capacity {
            let excess = entries.len() - self.capacity;
            entries.drain(0..excess);
        }
    }

    pub(crate) fn entries(&self) -> Vec<JobLog> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

fn append_line(path: &PathBuf, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

/// Remove credential-bearing material while preserving provider diagnostics.
///
/// This is a last line of defense: job inputs never contain an access-key
/// secret, but adapter error text is provider-controlled and may echo a signed
/// URL. The redactor is intentionally conservative and never removes a
/// `RequestId`.
pub fn sanitize_log_text(text: &str) -> String {
    let mut output = text.to_owned();
    for pattern in [
        "Authorization",
        "authorization",
        "OSSAccessKeyId",
        "ossaccesskeyid",
        "Signature=",
        "signature=",
        "x-oss-signature",
        "x-oss-credential",
        "x-oss-security-token",
        "security-token",
        "SecurityToken",
        "AccessKeySecret",
        "access-key-secret",
        "SecretAccessKey",
        "secret_access_key",
        "Credential",
        "credential",
        "Cookie",
        "cookie",
    ] {
        output = redact_after_marker(&output, pattern);
    }
    // A signed URL often puts a short-lived credential in a query parameter
    // that does not use one of the names above. Remove the entire query when
    // it contains a signature, but keep the path visible.
    if output.contains('?')
        && (output.contains("Signature")
            || output.contains("OSSAccessKeyId")
            || output.contains("security-token")
            || output.contains("x-oss-"))
    {
        output = redact_url_query(&output);
    }
    // Do not let a long base64/hex blob resembling an access key survive as a
    // bearer token. This never matches RequestId values because those are kept
    // in their structured field, not in free text.
    output = redact_bearer(&output);
    output
}

fn redact_after_marker(text: &str, marker: &str) -> String {
    let mut result = text.to_owned();
    let mut search_from = 0;
    while let Some(relative) = result[search_from..].find(marker) {
        let start = search_from + relative;
        let value_start = start + marker.len();
        let rest = &result[value_start..];
        let skip = if rest.starts_with(':') || rest.starts_with('=') {
            1
        } else {
            0
        };
        let value_actual = value_start + skip;
        let end = result[value_actual..]
            .find(|character: char| {
                character.is_whitespace()
                    || character == ','
                    || character == '"'
                    || character == '\''
            })
            .map(|offset| value_actual + offset)
            .unwrap_or(result.len());
        if end == value_actual {
            search_from = value_start;
            continue;
        }
        result.replace_range(value_actual..end, "[redacted]");
        search_from = value_actual + "[redacted]".len();
    }
    result
}

fn redact_url_query(text: &str) -> String {
    let mut result = text.to_owned();
    let mut search_from = 0;
    while let Some(relative) = result[search_from..].find('?') {
        let start = search_from + relative;
        let end = result[start..]
            .find(|character: char| character.is_whitespace() || character == '"')
            .map(|offset| start + offset)
            .unwrap_or(result.len());
        if result[start..end].contains("Signature") || result[start..end].contains("OSSAccessKeyId")
        {
            result.replace_range(start..end, "?[redacted query]");
            search_from = start + "?[redacted query]".len();
        } else {
            search_from = end;
        }
    }
    result
}

fn redact_bearer(text: &str) -> String {
    let mut result = text.to_owned();
    for marker in ["Bearer ", "bearer "] {
        search_and_redact(&mut result, marker);
    }
    result
}

fn search_and_redact(text: &mut String, marker: &str) {
    let mut search_from = 0;
    while let Some(relative) = text[search_from..].find(marker) {
        let start = search_from + relative;
        let value_start = start + marker.len();
        let end = text[value_start..]
            .find(|character: char| {
                character.is_whitespace() || character == ',' || character == '"'
            })
            .map(|offset| value_start + offset)
            .unwrap_or(text.len());
        if end > value_start {
            text.replace_range(value_start..end, "[redacted]");
            search_from = value_start + "[redacted]".len();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_request_id_and_removes_credentials() {
        let diagnostics = Diagnostics {
            request_id: Some("req-12345".into()),
            host_id: Some("bucket.oss-cn-hangzhou.aliyuncs.com".into()),
            code: Some("AccessDenied".into()),
            ec: Some("00000000".into()),
        };
        let log = JobLog::new(
            LogLevel::Error,
            Some(JobId(7)),
            "Authorization: OSS4-HMAC-SHA256 Credential=access-key-material Signature=sig-material SecretAccessKey=sensitive-material Bearer bearer-material",
        )
        .with_diagnostics(&diagnostics);
        let line = log.line();
        assert!(line.contains("RequestId=req-12345"));
        assert!(!line.contains("access-key-material"));
        assert!(!line.contains("sig-material"));
        assert!(!line.contains("sensitive-material"));
        assert!(!line.contains("bearer-material"));
        assert!(line.contains("[redacted]"));
    }

    #[test]
    fn removes_signed_query_without_hiding_path() {
        let text = "GET https://bucket.example.com/a.jpg?OSSAccessKeyId=key-id-material failed";
        let redacted = sanitize_log_text(text);
        assert!(redacted.contains("bucket.example.com/a.jpg"));
        assert!(!redacted.contains("OSSAccessKeyId"));
        assert!(!redacted.contains("sig"));
    }
}
