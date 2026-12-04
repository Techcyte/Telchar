use std::error::Error;
use std::io::Read;
use std::{fmt, io};

const MAXIMUM_SUBMISSION_DIAGNOSTIC_BYTES: usize = 2048;

pub(super) fn submission_response(
    response: reqwest::blocking::Response,
    job_id: &str,
    namespace: &str,
    secrets: &[String],
    job: &serde_json::Value,
) -> io::Result<reqwest::blocking::Response> {
    let Err(source) = response.error_for_status_ref() else {
        return Ok(response);
    };
    let status = response.status().as_u16();
    let mut secrets = secrets.to_vec();
    collect_endpoint_secrets(response.url(), &mut secrets);
    let source = source.without_url();
    let mut bytes = Vec::new();
    // The request's transport timeout still bounds this read, including stalled bodies.
    let read = response
        .take((MAXIMUM_SUBMISSION_DIAGNOSTIC_BYTES + 1) as u64)
        .read_to_end(&mut bytes);
    let truncated = bytes.len() > MAXIMUM_SUBMISSION_DIAGNOSTIC_BYTES;
    // Nomad returns this create-only conflict as HTTP 500 (some proxies use 400).
    // Preserve only a safe category, never the body in a propagated error.
    let index_conflict = matches!(status, 400 | 500)
        && job["EnforceIndex"] == true
        && job["JobModifyIndex"] == 0
        && read.is_ok()
        && bytes.starts_with(b"Enforcing job modify index 0: job already exists");
    bytes.truncate(MAXIMUM_SUBMISSION_DIAGNOSTIC_BYTES);
    let diagnostic = if read.is_err() {
        "[response body unavailable]".to_owned()
    } else if bytes.is_empty() {
        "[empty response body]".to_owned()
    } else if let Ok(text) = std::str::from_utf8(&bytes) {
        if let Some(groups) = job["Job"]["TaskGroups"].as_array() {
            for group in groups {
                if let Some(tasks) = group["Tasks"].as_array() {
                    for task in tasks {
                        for field in ["Env", "Config", "Templates"] {
                            collect_request_strings(&task[field], &mut secrets);
                        }
                    }
                }
            }
        }
        redact_diagnostic(text, &secrets, truncated)
    } else {
        "[non-UTF-8 response body omitted]".to_owned()
    };
    // Body text is operator-only: never retain it in an error that callers may persist.
    let error = OperationFailure {
        operation: "Nomad job submission failed",
        source: Box::new(source),
    };
    tracing::warn!(
        event = "nomad.operation.failed",
        operation = error.operation,
        job_id,
        namespace,
        http_status = status,
        response_diagnostic = diagnostic,
        response_truncated = truncated,
        error = %error,
        error_chain = ?error,
        "Nomad operation failed"
    );
    Err(io::Error::new(
        if index_conflict {
            io::ErrorKind::AlreadyExists
        } else {
            io::ErrorKind::Other
        },
        error,
    ))
}

pub(super) fn collect_endpoint_secrets(endpoint: &reqwest::Url, secrets: &mut Vec<String>) {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use percent_encoding::percent_decode_str;

    secrets.push(endpoint.username().to_owned());
    if let Some(password) = endpoint.password() {
        secrets.push(password.to_owned());
    }
    secrets.extend(endpoint.query_pairs().map(|(_, value)| value.into_owned()));
    // Match reqwest authority extraction: invalid UTF-8 usernames disable Basic auth;
    // invalid UTF-8 passwords are omitted, not replaced with lossy text.
    if let Ok(username) = percent_decode_str(endpoint.username()).decode_utf8() {
        let password = endpoint
            .password()
            .and_then(|password| percent_decode_str(password).decode_utf8().ok());
        secrets.push(username.to_string());
        if let Some(password) = &password {
            secrets.push(password.to_string());
        }
        if !username.is_empty() || password.is_some() {
            secrets
                .push(STANDARD.encode(format!("{username}:{}", password.as_deref().unwrap_or(""))));
        }
    }
}

fn collect_request_strings(value: &serde_json::Value, strings: &mut Vec<String>) {
    match value {
        serde_json::Value::String(value) => strings.push(value.clone()),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_request_strings(value, strings);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                collect_request_strings(value, strings);
            }
        }
        _ => {}
    }
}

fn redact_diagnostic(text: &str, secrets: &[String], truncated: bool) -> String {
    let mut patterns = Vec::new();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        patterns.push(secret.clone());
        let json = serde_json::to_string(secret).expect("string serializes");
        patterns.push(json[1..json.len() - 1].to_owned());
        patterns.push(url::form_urlencoded::byte_serialize(secret.as_bytes()).collect());
    }
    let mut output = String::new();
    let mut offset = 0;
    while offset < text.len() {
        let remaining = &text[offset..];
        let matched = patterns
            .iter()
            .filter_map(|secret| {
                if remaining.starts_with(secret) {
                    Some(secret.len())
                } else if truncated && secret.starts_with(remaining) {
                    // A bounded read may end inside a secret. Omit its entire visible prefix.
                    Some(remaining.len())
                } else {
                    None
                }
            })
            .max();
        if let Some(length) = matched {
            output.push_str("[redacted]");
            offset += length;
        } else {
            let character = remaining.chars().next().expect("remaining text");
            if character.is_control()
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                output.extend(character.escape_unicode());
            } else {
                output.push(character);
            }
            offset += character.len_utf8();
        }
    }
    if output.len() > MAXIMUM_SUBMISSION_DIAGNOSTIC_BYTES {
        let mut boundary = MAXIMUM_SUBMISSION_DIAGNOSTIC_BYTES;
        while !output.is_char_boundary(boundary) {
            boundary -= 1;
        }
        output.truncate(boundary);
    }
    output
}

#[derive(Debug)]
struct OperationFailure {
    operation: &'static str,
    source: Box<dyn Error + Send + Sync>,
}

impl fmt::Display for OperationFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.operation, self.source)
    }
}

impl Error for OperationFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub(super) fn transient_submission_failure(error: &io::Error) -> bool {
    let mut source: Option<&(dyn Error + 'static)> = error.get_ref().map(|error| error as _);
    while let Some(error) = source {
        if let Some(request) = error.downcast_ref::<reqwest::Error>() {
            return request.is_timeout()
                || request.is_connect()
                || request.is_body()
                // A connection can close after accepting the registration, before headers.
                || (request.is_request() && !request.is_builder())
                || request.status().is_some_and(|status| {
                    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
                });
        }
        source = error.source();
    }
    false
}

pub(crate) fn transient_cleanup_failure(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::TimedOut {
        return true;
    }
    let mut source: Option<&(dyn Error + 'static)> = error.get_ref().map(|error| error as _);
    while let Some(error) = source {
        if let Some(request) = error.downcast_ref::<reqwest::Error>() {
            return request.is_timeout()
                || request
                    .status()
                    .is_some_and(|status| matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504));
        }
        source = error.source();
    }
    false
}

pub(super) fn failure(
    operation: &'static str,
    source: impl Error + Send + Sync + 'static,
) -> io::Error {
    let error = OperationFailure {
        operation,
        source: Box::new(source),
    };
    tracing::warn!(
        event = "nomad.operation.failed",
        operation,
        error = %error,
        error_chain = ?error,
        "Nomad operation failed"
    );
    io::Error::other(error)
}
