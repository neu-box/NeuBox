//! HTTP API v2. Only the actual loopback peer may change maintenance state.
use crate::{API_VERSION, Node, Queue, SCHEMA_VERSION, VERSION};
use anyhow::Result;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::{io::Read, sync::Arc, thread};
use tiny_http::{Header, Request, Response, Server};

const MAX_BODY: u64 = 16 * 1024 * 1024;
type Reply = (u16, Value);

fn target(url: &str) -> Option<(String, Value)> {
    let (raw, args) = url.split_once('?').unwrap_or((url, ""));
    let path = percent_decode_str(raw).decode_utf8().ok()?;
    if !path.starts_with('/')
        || path.contains(['\0', '\\'])
        || path.matches('/').count() != raw.matches('/').count()
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return None;
    }
    let mut query = serde_json::Map::new();
    for (k, v) in url::form_urlencoded::parse(args.as_bytes()) {
        query
            .entry(k.into_owned())
            .or_insert_with(|| Value::String(v.into_owned()));
    }
    Some((path.into_owned(), Value::Object(query)))
}

fn dispatch(
    node: &Node,
    queue: &Queue,
    method: &str,
    path: &str,
    args: &Value,
    body: &Value,
    local: bool,
) -> Reply {
    match (method, path) {
        ("GET", "/") => (200, json!({"service":"neuboxd", "version":VERSION})),
        ("GET", "/healthz") => {
            let schema = node.database_version().ok();
            let ready = schema == Some(SCHEMA_VERSION);
            (
                if ready { 200 } else { 503 },
                json!({
                    "role": "worker",
                    "status": if ready { "ok" } else { "unavailable" },
                    "version": VERSION,
                    "api_version": API_VERSION,
                    "schema_version": schema
                }),
            )
        }
        ("GET", "/status") => {
            let mut status = node.devices.status();
            status["maintenance"] = queue.maintenance_status();
            status["scheduler"] = queue.scheduler_status();
            if let Ok(pool) = node.admin.summary(&node.devices) {
                status["protection"] = pool;
            }
            status["api_version"] = json!(API_VERSION);
            (200, status)
        }
        ("GET", "/devices") => {
            let refresh = args["refresh"].as_str().unwrap_or("").to_ascii_lowercase();
            (
                200,
                node.devices
                    .snapshot(matches!(refresh.as_str(), "1" | "true" | "yes")),
            )
        }
        ("POST", "/maintenance/pause" | "/maintenance/resume") if !local => {
            (403, json!({"error":"维护控制接口仅允许本机访问"}))
        }
        (_, "/tasks" | "/maintenance") => queue.http(method, path, args, body, local),
        _ if path.starts_with("/tasks/") || path.starts_with("/maintenance/") => {
            queue.http(method, path, args, body, local)
        }
        _ if path.starts_with("/sandbox/") || path.starts_with("/container/") => {
            node.isolation.http(method, path, args, body)
        }
        (_, "/" | "/status" | "/healthz" | "/devices") => (405, json!({"error":"请求方法无效"})),
        _ => (404, json!({"error":"接口不存在"})),
    }
}

fn handle(req: &mut Request, node: &Node, queue: &Queue) -> Reply {
    let Some((path, args)) = target(req.url()) else {
        return (400, json!({"error":"路径无效"}));
    };
    let local = req.remote_addr().is_some_and(|addr| {
        let ip = addr.ip().to_canonical();
        ip == std::net::Ipv4Addr::LOCALHOST || ip == std::net::Ipv6Addr::LOCALHOST
    });
    // Retired entry points return 410 even for malformed legacy requests.
    if req.method().as_str() == "POST"
        && matches!(path.as_str(), "/sandbox/acquire" | "/sandbox/join")
    {
        return node.isolation.http("POST", &path, &args, &json!({}));
    }
    let mut bytes = Vec::new();
    if req.body_length().is_some_and(|n| n as u64 > MAX_BODY)
        || req
            .as_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut bytes)
            .is_err()
        || bytes.len() as u64 > MAX_BODY
    {
        return (413, json!({"error":"请求体过大或读取失败"}));
    }
    let admin = matches!(path.as_str(), "/admin/config" | "/admin/config/reset");
    if admin {
        let field = |name: &'static str| {
            req.headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map_or("", |h| h.value.as_str())
        };
        if !node.admin.authenticate(
            req.method().as_str(),
            &path,
            &bytes,
            field("X-NeuBox-Time"),
            field("X-NeuBox-Signature"),
        ) {
            return (403, json!({"error":"节点管理未启用或签名无效"}));
        }
    }
    let body = if bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) if v.is_object() => v,
            _ => return (400, json!({"error":"请求体必须为 JSON 对象"})),
        }
    };
    if admin {
        return node
            .admin
            .handle(&node.devices, queue, req.method().as_str(), &path, &body);
    }
    let method = match req.method().as_str() {
        "HEAD" => "GET",
        method => method,
    };
    dispatch(node, queue, method, &path, &args, &body, local)
}

fn serve(server: &Server, node: &Node, queue: &Queue) -> Result<()> {
    loop {
        let mut req = server.recv()?;
        let (status, value) = handle(&mut req, node, queue);
        let (kind, data) = match value {
            Value::String(s) if status == 200 => ("text/plain", s.into_bytes()),
            _ => ("application/json", value.to_string().into_bytes()),
        };
        let header = Header::from_bytes("Content-Type", format!("{kind}; charset=utf-8"))
            .expect("static content type");
        let response = Response::from_data(data)
            .with_status_code(status)
            .with_header(header);
        // A disconnected caller does not consume an HTTP worker.
        let _ = req.respond(response);
    }
}

pub fn run(server: Server, threads: usize, node: Arc<Node>, queue: Arc<Queue>) -> Result<()> {
    let server = Arc::new(server);
    for i in 1..threads {
        let (server, node, queue) = (server.clone(), node.clone(), queue.clone());
        thread::Builder::new()
            .name(format!("http-{i}"))
            .spawn(move || {
                if let Err(e) = serve(&server, &node, &queue) {
                    eprintln!("HTTP 接收失败: {e}");
                }
            })?;
    }
    serve(&server, &node, &queue)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_decoding() {
        assert_eq!(
            target("/tasks/a%20b/log?offset=7&offset=9&user_id=x+y").unwrap(),
            (
                "/tasks/a b/log".into(),
                json!({"offset":"7","user_id":"x y"})
            )
        );
        for invalid in [
            "/tasks/../log",
            "/tasks/%2e%2e/log",
            "/tasks/%2flog",
            "/%00",
            "/%FF",
            "http://other/",
        ] {
            assert!(target(invalid).is_none(), "{invalid}");
        }
    }
}
