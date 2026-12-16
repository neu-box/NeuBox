use anyhow::{Context, Result, anyhow};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use std::time::Duration;

pub const HTTP_TIMEOUT: f64 = 30.0;

#[derive(Clone, Debug)]
pub struct HttpResult {
    pub status: u16,
    pub text: String,
    pub url: String,
}

impl HttpResult {
    pub fn json(&self) -> Result<Value> {
        serde_json::from_str(&self.text).with_context(|| {
            format!(
                "{} returned a non-JSON body (HTTP {}):\n{}",
                self.url,
                self.status,
                self.text.chars().take(2000).collect::<String>()
            )
        })
    }

    pub fn value(&self, key: &str) -> Result<Value> {
        let payload = self.json()?;
        payload.get(key).cloned().with_context(|| {
            format!(
                "{} response is missing field {key:?} (HTTP {}):\n{}",
                self.url,
                self.status,
                self.text.chars().take(2000).collect::<String>()
            )
        })
    }
}

#[derive(Clone)]
pub struct WorkerClient {
    pub url: String,
    agent: ureq::Agent,
}

impl WorkerClient {
    pub fn new(url: &str, timeout: f64) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs_f64(timeout.max(0.1)))
            .try_proxy_from_env(false)
            .build();
        Self {
            url: url.trim_end_matches('/').to_string(),
            agent,
        }
    }

    pub fn get(&self, path: &str) -> Result<HttpResult> {
        self.request_with_timeout("GET", path, None, &[], None)
    }

    pub fn post(&self, path: &str, payload: Option<Value>) -> Result<HttpResult> {
        self.request_with_timeout("POST", path, payload, &[], None)
    }

    pub fn delete(&self, path: &str, payload: Option<Value>) -> Result<HttpResult> {
        self.request_with_timeout("DELETE", path, payload, &[], None)
    }

    pub fn request(&self, method: &str, path: &str, payload: Option<Value>) -> Result<HttpResult> {
        self.request_with_timeout(method, path, payload, &[], None)
    }

    fn request_with_timeout(
        &self,
        method: &str,
        path: &str,
        payload: Option<Value>,
        params: &[(String, String)],
        timeout: Option<f64>,
    ) -> Result<HttpResult> {
        let mut url = format!("{}{}", self.url, path);
        if !params.is_empty() {
            url.push('?');
            let query = params
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}={}",
                        utf8_percent_encode(key, NON_ALPHANUMERIC),
                        utf8_percent_encode(value, NON_ALPHANUMERIC)
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            url.push_str(&query);
        }
        let agent = if let Some(seconds) = timeout {
            ureq::AgentBuilder::new()
                .timeout(Duration::from_secs_f64(seconds.max(0.1)))
                .try_proxy_from_env(false)
                .build()
        } else {
            self.agent.clone()
        };
        let request = agent
            .request(method, &url)
            .set("Accept", "application/json");
        let response = if let Some(value) = payload {
            let body = serde_json::to_string(&value).context("encode JSON request body")?;
            request
                .set("Content-Type", "application/json")
                .send_string(&body)
        } else {
            request.call()
        };
        match response {
            Ok(response) => {
                let status = response.status();
                let text = response.into_string().unwrap_or_default();
                Ok(HttpResult { status, text, url })
            }
            Err(ureq::Error::Status(status, response)) => {
                let text = response.into_string().unwrap_or_default();
                Ok(HttpResult { status, text, url })
            }
            Err(error) => Err(anyhow!("{method} {url} failed: {error}")),
        }
    }

    pub fn healthz(&self) -> Result<HttpResult> {
        self.get("/healthz")
    }

    pub fn healthz_timeout(&self, timeout: f64) -> Result<HttpResult> {
        self.request_with_timeout("GET", "/healthz", None, &[], Some(timeout))
    }

    pub fn root(&self) -> Result<HttpResult> {
        self.get("/")
    }

    pub fn node_status(&self) -> Result<HttpResult> {
        self.get("/status")
    }

    pub fn maintenance(&self) -> Result<HttpResult> {
        self.get("/maintenance")
    }

    pub fn list_tasks(&self) -> Result<HttpResult> {
        self.get("/tasks")
    }

    pub fn list_tasks_view(&self, kind: Option<&str>, state: Option<&str>) -> Result<HttpResult> {
        let mut params = Vec::new();
        if let Some(kind) = kind {
            params.push(("kind".to_string(), kind.to_string()));
        }
        if let Some(state) = state {
            params.push(("state".to_string(), state.to_string()));
        }
        self.request_with_timeout("GET", "/tasks", None, &params, None)
    }

    pub fn task(&self, task_id: &str) -> Result<HttpResult> {
        let encoded = utf8_percent_encode(task_id, NON_ALPHANUMERIC).to_string();
        self.get(&format!("/tasks/{encoded}"))
    }

    pub fn task_log(&self, task_id: &str) -> Result<HttpResult> {
        self.task_log_params(task_id, &[])
    }

    pub fn task_log_raw(&self, task_id: &str) -> Result<HttpResult> {
        self.task_log_params(task_id, &[("raw".to_string(), "1".to_string())])
    }

    pub fn task_log_offset(&self, task_id: &str, offset: u64, limit: u64) -> Result<HttpResult> {
        self.task_log_params(
            task_id,
            &[
                ("offset".to_string(), offset.to_string()),
                ("limit".to_string(), limit.to_string()),
            ],
        )
    }

    pub fn task_log_tail(&self, task_id: &str, tail: u64) -> Result<HttpResult> {
        self.task_log_params(task_id, &[("tail".to_string(), tail.to_string())])
    }

    fn task_log_params(&self, task_id: &str, params: &[(String, String)]) -> Result<HttpResult> {
        let encoded = utf8_percent_encode(task_id, NON_ALPHANUMERIC).to_string();
        self.request_with_timeout("GET", &format!("/tasks/{encoded}/log"), None, params, None)
    }

    pub fn create_task(&self, payload: &Value) -> Result<HttpResult> {
        self.post("/tasks", Some(payload.clone()))
    }

    pub fn delete_tasks(&self, task_ids: &[String]) -> Result<HttpResult> {
        self.delete("/tasks", Some(serde_json::json!({"task_ids": task_ids})))
    }

    pub fn cancel_entry(
        &self,
        identifier: &str,
        kind: &str,
        host_pid: Option<u32>,
    ) -> Result<HttpResult> {
        let encoded = utf8_percent_encode(identifier, NON_ALPHANUMERIC).to_string();
        let payload = match host_pid {
            Some(pid) => serde_json::json!({"host_pid": pid}),
            None => serde_json::json!({}),
        };
        let path = format!(
            "/tasks/{encoded}?kind={}",
            utf8_percent_encode(kind, NON_ALPHANUMERIC)
        );
        self.request_with_timeout("DELETE", &path, Some(payload), &[], None)
    }

    pub fn release(
        &self,
        sandbox_name: &str,
        host_pid: Option<u32>,
        timeout: Option<f64>,
    ) -> Result<HttpResult> {
        let mut payload = serde_json::json!({"sandbox_name": sandbox_name});
        if let Some(pid) = host_pid {
            payload["host_pid"] = serde_json::json!(pid);
        }
        self.request_with_timeout("POST", "/sandbox/release", Some(payload), &[], timeout)
    }

    pub fn dev_list(&self, username: Option<&str>) -> Result<HttpResult> {
        let params = match username {
            Some(name) => vec![("username".to_string(), name.to_string())],
            None => Vec::new(),
        };
        self.request_with_timeout("GET", "/sandbox/list", None, &params, None)
    }

    pub fn sandbox_status_container(&self, reference: &str) -> Result<HttpResult> {
        self.request_with_timeout(
            "GET",
            "/sandbox/status",
            None,
            &[("container".to_string(), reference.to_string())],
            None,
        )
    }

    pub fn pause(&self) -> Result<HttpResult> {
        self.post("/maintenance/pause", Some(serde_json::json!({})))
    }

    pub fn resume(&self) -> Result<HttpResult> {
        self.post("/maintenance/resume", Some(serde_json::json!({})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;

    #[test]
    fn http_result_parses_json_and_requires_fields() {
        let result = HttpResult {
            status: 200,
            text: "{\"status\":\"ok\"}".to_string(),
            url: "http://example.invalid/healthz".to_string(),
        };
        assert_eq!(result.json().unwrap()["status"], "ok");
        assert_eq!(result.value("status").unwrap(), "ok");
        assert!(result.value("missing").is_err());

        let bad = HttpResult {
            status: 500,
            text: "not json".to_string(),
            url: "http://example.invalid/".to_string(),
        };
        assert!(bad.json().is_err());
    }

    #[test]
    fn worker_client_talks_to_mock_worker() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let port = address.port();
        let handle = thread::spawn(move || {
            for expected in ["GET /healthz", "POST /tasks", "DELETE /tasks"] {
                let mut request = server.recv().unwrap();
                let method = request.method().as_str().to_string();
                let url = request.url().to_string();
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let actual = format!("{method} {url}");
                assert_eq!(actual, expected);
                let (status, response) = if expected == "GET /healthz" {
                    (200, r#"{"status":"ok","role":"worker"}"#.to_string())
                } else if expected == "POST /tasks" {
                    assert!(body.contains("\"command\""));
                    (202, r#"{"task_id":"0123456789ab"}"#.to_string())
                } else {
                    assert!(body.contains("abc"));
                    (200, r#"{"deleted":1}"#.to_string())
                };
                request
                    .respond(tiny_http::Response::from_string(response).with_status_code(status))
                    .unwrap();
            }
        });
        let client = WorkerClient::new(&format!("http://127.0.0.1:{port}"), 2.0);
        let health = client.healthz().unwrap();
        assert_eq!(health.status, 200);
        assert_eq!(health.json().unwrap()["role"], "worker");

        let created = client
            .create_task(&json!({"command": "true", "user_id": "alice"}))
            .unwrap();
        assert_eq!(created.status, 202);
        assert_eq!(created.value("task_id").unwrap(), "0123456789ab");

        let deleted = client.delete_tasks(&["abc".to_string()]).unwrap();
        assert_eq!(deleted.status, 200);
        assert_eq!(deleted.value("deleted").unwrap(), 1);
        handle.join().unwrap();
    }
}
