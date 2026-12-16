use std::io::Read;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct HttpError {
    pub timeout: bool,
    pub message: String,
}

pub struct HttpResponse {
    pub status_code: u16,
    pub status: String,
    pub body: Box<dyn Read + Send>,
}

pub trait HttpClient {
    fn get(&self, url: &str) -> Result<HttpResponse, HttpError>;
}

pub struct UreqClient {
    pub timeout: Duration,
}

impl UreqClient {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

pub fn is_timeout_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("timed out") || lower.contains("timeout") || lower.contains("deadline exceeded")
}

/// Add a stable, case-sensitive `Timeout` marker only for timeout diagnostics.
/// All other errors are returned unchanged.
pub fn normalize_timeout_error(message: &str) -> String {
    if is_timeout_message(message) && !message.contains("Timeout") {
        format!("Timeout: {}", message)
    } else {
        message.to_string()
    }
}

fn status_line(code: u16, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        code.to_string()
    } else {
        format!("{} {}", code, text)
    }
}

impl HttpClient for UreqClient {
    fn get(&self, url: &str) -> Result<HttpResponse, HttpError> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(self.timeout)
            .timeout_read(self.timeout)
            .timeout_write(self.timeout)
            .redirects(0)
            .build();
        match agent.get(url).call() {
            Ok(response) => {
                let code = response.status();
                let status = status_line(code, response.status_text());
                let body = response.into_reader();
                Ok(HttpResponse {
                    status_code: code,
                    status,
                    body: Box::new(body),
                })
            }
            Err(ureq::Error::Status(code, response)) => {
                let status = status_line(code, response.status_text());
                let body = response.into_reader();
                Ok(HttpResponse {
                    status_code: code,
                    status,
                    body: Box::new(body),
                })
            }
            Err(error) => {
                let raw = error.to_string();
                let timeout = is_timeout_message(&raw);
                Err(HttpError {
                    timeout,
                    message: normalize_timeout_error(&raw),
                })
            }
        }
    }
}

pub struct PostResponse {
    pub status_code: u16,
    pub status: String,
    pub body: Vec<u8>,
}

pub fn ureq_post_json(
    url: &str,
    payload: &[u8],
    timeout: Duration,
    body_limit: usize,
) -> Result<PostResponse, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .redirects(0)
        .build();
    let response = match agent
        .post(url)
        .set("Content-Type", "application/json")
        .send_bytes(payload)
    {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(error) => return Err(normalize_timeout_error(&error.to_string())),
    };
    let code = response.status();
    let status = status_line(code, response.status_text());
    let mut body = Vec::new();
    let mut reader = response.into_reader().take(body_limit as u64);
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Ok(PostResponse {
        status_code: code,
        status,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_marker_is_added_only_to_timeout_errors() {
        let raw = "Network Error: timed out reading response";
        let normalized = normalize_timeout_error(raw);
        assert!(normalized.contains("Timeout"), "{normalized}");
        assert!(normalized.contains(raw), "{normalized}");
        assert_eq!(
            normalize_timeout_error("connection refused"),
            "connection refused"
        );
        assert_eq!(normalize_timeout_error("HTTP 500 reply"), "HTTP 500 reply");
        assert_eq!(
            normalize_timeout_error("Timeout: already marked"),
            "Timeout: already marked"
        );
        assert!(!normalize_timeout_error("connection refused").contains("Timeout"));
    }
}
