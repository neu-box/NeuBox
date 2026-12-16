use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use serde_json::Value;
use url::Url;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct ApiErrorBody {
    error: String,
    code: String,
}

#[derive(Clone)]
pub struct Client {
    base_url: String,
    agent: ureq::Agent,
}

struct HttpResponse {
    status: i32,
    body: Result<Vec<u8>, String>,
}

impl Client {
    pub fn new(base_url: &str) -> Self {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        let agent = ureq::AgentBuilder::new()
            .timeout(REQUEST_TIMEOUT)
            .redirects(0)
            .try_proxy_from_env(false)
            .build();
        Self { base_url, agent }
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        query: Option<&[(String, String)]>,
        payload: Option<&Value>,
    ) -> Result<(i32, Vec<u8>), String> {
        self.request_with_headers(method, path, query, "", payload)
    }

    pub fn get(
        &self,
        path: &str,
        query: Option<&[(String, String)]>,
    ) -> Result<(i32, Vec<u8>), String> {
        self.request_with_headers("GET", path, query, "", None)
    }

    pub fn get_with_timeout(
        &self,
        path: &str,
        query: Option<&[(String, String)]>,
        timeout: Duration,
    ) -> Result<(i32, Vec<u8>), String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .redirects(0)
            .try_proxy_from_env(false)
            .build();
        self.request_with_agent(&agent, "GET", path, query, "", None)
    }

    pub fn request_auth(
        &self,
        method: &str,
        path: &str,
        query: Option<&[(String, String)]>,
        token: &str,
        payload: Option<&Value>,
    ) -> Result<(i32, Vec<u8>), String> {
        self.request_with_headers(method, path, query, token, payload)
    }

    fn request_with_headers(
        &self,
        method: &str,
        path: &str,
        query: Option<&[(String, String)]>,
        token: &str,
        payload: Option<&Value>,
    ) -> Result<(i32, Vec<u8>), String> {
        self.request_with_agent(&self.agent, method, path, query, token, payload)
    }

    fn request_with_agent(
        &self,
        agent: &ureq::Agent,
        method: &str,
        path: &str,
        query: Option<&[(String, String)]>,
        token: &str,
        payload: Option<&Value>,
    ) -> Result<(i32, Vec<u8>), String> {
        let mut endpoint = format!("{}{}", self.base_url, path);
        if let Some(items) = query
            && !items.is_empty()
        {
            endpoint.push('?');
            endpoint.push_str(&encode_query(items));
        }
        if let Err(error) = Url::parse(&endpoint) {
            return Err(format!("创建 HTTP 请求: {}", error));
        }

        let encoded = match payload {
            Some(value) => {
                let text = serde_json::to_string(value)
                    .map_err(|error| format!("编码请求 JSON: {}", error))?;
                Some(text)
            }
            None => None,
        };

        let mut request = agent.request(method, &endpoint);
        if encoded.is_some() {
            request = request.set("Content-Type", "application/json");
        }
        if !token.is_empty() {
            request = request.set("Authorization", &format!("Bearer {}", token));
        }
        let response = match encoded {
            Some(text) => request.send_string(&text),
            None => request.call(),
        };
        let response = match response {
            Ok(response) => HttpResponse {
                status: response.status() as i32,
                body: read_response_body(response),
            },
            Err(ureq::Error::Status(status, response)) => HttpResponse {
                status: status as i32,
                body: read_response_body(response),
            },
            Err(ureq::Error::Transport(error)) => return Err(error.to_string()),
        };
        match response.body {
            Ok(raw) => Ok((response.status, raw)),
            Err(error) => Err(error),
        }
    }
}

fn read_response_body(response: ureq::Response) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    let mut reader = response.into_reader();
    reader
        .read_to_end(&mut raw)
        .map_err(|error| format!("读取 Worker 响应: {}", error))?;
    Ok(raw)
}

pub fn response_error(status: i32, raw: &[u8]) -> Option<String> {
    let (message, code) = error_details(status, raw);
    if (200..300).contains(&status) && message.is_empty() {
        return None;
    }
    if !code.is_empty() {
        Some(format!(
            "Worker 返回 HTTP {}: {} ({})",
            status, message, code
        ))
    } else {
        Some(format!("Worker 返回 HTTP {}: {}", status, message))
    }
}

pub fn error_details(status: i32, raw: &[u8]) -> (String, String) {
    let body = parse_api_error_body(raw);
    if (200..300).contains(&status) && body.error.is_empty() {
        return (String::new(), String::new());
    }
    let mut message = body.error.trim().to_string();
    if message.is_empty() {
        message = String::from_utf8_lossy(raw).trim().to_string();
    }
    if message.is_empty() {
        message = status_text(status).to_string();
    }
    (message, body.code)
}

fn parse_api_error_body(raw: &[u8]) -> ApiErrorBody {
    let mut body = ApiErrorBody {
        error: String::new(),
        code: String::new(),
    };
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(raw) {
        if let Some(Value::String(error)) = map.get("error") {
            body.error = error.clone();
        }
        if let Some(Value::String(code)) = map.get("code") {
            body.code = code.clone();
        }
    }
    body
}

pub fn decode_json<T: serde::de::DeserializeOwned>(raw: &[u8]) -> Result<T, String> {
    serde_json::from_slice::<T>(raw).map_err(|error| format!("解析 Worker JSON: {}", error))
}

fn status_text(status: i32) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Request Entity Too Large",
        414 => "Request URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Requested Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Entity",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

pub fn encode_query(items: &[(String, String)]) -> String {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, value) in items {
        grouped.entry(key.clone()).or_default().push(value.clone());
    }
    let mut pairs = Vec::new();
    for (key, mut values) in grouped {
        values.sort();
        let encoded_key = query_escape(&key);
        for value in values {
            pairs.push(format!("{}={}", encoded_key, query_escape(&value)));
        }
    }
    pairs.join("&")
}

pub fn query_escape(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char);
            }
            b' ' => output.push('+'),
            _ => output.push_str(&format!("%{:02X}", byte)),
        }
    }
    output
}

pub fn path_escape(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'$'
            | b'&'
            | b'+'
            | b':'
            | b'='
            | b'@' => output.push(byte as char),
            _ => output.push_str(&format!("%{:02X}", byte)),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_path_escape_follow_go_rules() {
        assert_eq!(query_escape("task/1 ?&="), "task%2F1+%3F%26%3D");
        assert_eq!(path_escape("task/1 ?&=+:@"), "task%2F1%20%3F&=+:@");
        assert_eq!(
            encode_query(&[
                ("username".to_string(), "yuxd".to_string()),
                ("pid".to_string(), "222".to_string()),
                ("container_id".to_string(), "abc".to_string()),
            ]),
            "container_id=abc&pid=222&username=yuxd"
        );
    }

    #[test]
    fn error_details_match_api_contract() {
        let (message, code) = error_details(
            409,
            br#"{"error":"already allocated","code":"docker_container_pid_changed"}"#,
        );
        assert_eq!(message, "already allocated");
        assert_eq!(code, "docker_container_pid_changed");
        assert_eq!(
            response_error(409, br#"{"error":"already allocated","code":"x"}"#).unwrap(),
            "Worker 返回 HTTP 409: already allocated (x)"
        );
        assert_eq!(response_error(200, b""), None);
        assert_eq!(response_error(200, br#"{"message":"ok"}"#), None);
        let (message, code) = error_details(503, br#"{"message":"no error"}"#);
        assert_eq!(message, r#"{"message":"no error"}"#);
        assert_eq!(code, "");
    }

    #[test]
    fn json_decode_error_is_prefixed() {
        let error = decode_json::<Value>(b"not json").unwrap_err();
        assert!(error.starts_with("解析 Worker JSON: "));
    }
}
