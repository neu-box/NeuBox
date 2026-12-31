use std::fs;
use std::thread;
use std::time::Duration;

use neubox_integration::{Node, assert_success, count_rows, wait_for_drain};
use serde_json::{Value, json};

fn post_empty(node: &Node, path: &str) -> (u16, Value) {
    let response = node.request("POST", path, None);
    (response.status, response.json())
}

#[test]
fn health_tracks_live_schema_and_serve_rejects_pending_history() {
    let node = Node::new();
    let db = node.db_path();
    {
        let connection = rusqlite::Connection::open(&db).expect("open temporary test database");
        connection
            .busy_timeout(Duration::from_secs(5))
            .expect("set sqlite busy timeout");
        let deleted = connection
            .execute("DELETE FROM schema_migrations WHERE version = 10", [])
            .expect("delete migration ledger row");
        assert_eq!(deleted, 1);
    }
    let response = node.request("GET", "/healthz", None);
    assert_eq!(response.status, 503, "{}", response.body);
    let health = response.json();
    assert_eq!(health["schema_version"], json!(9));

    let start = node.run_daemon_without_config(&[
        "--test-root",
        &node.root().display().to_string(),
        "serve",
    ]);
    assert!(!start.timed_out, "second serve must not hang");
    assert_ne!(start.output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&start.output.stderr);
    assert!(stderr.contains("state=pending"), "{stderr}");
}

#[test]
fn maintenance_and_validation() {
    let node = Node::new();

    let (status, health) = node.get_json("/healthz");
    assert_eq!(status, 200, "{health}");
    assert_eq!(health["role"], json!("worker"));
    assert_eq!(
        (
            health["api_version"].clone(),
            health["schema_version"].clone()
        ),
        (json!(2), json!(10))
    );

    let (status, worker) = node.get_json("/status");
    assert_eq!(status, 200, "{worker}");
    assert_eq!(worker["maintenance"]["paused"], json!(true));
    assert_eq!(worker["total_devices"], json!(0));
    assert_eq!(
        worker["scheduler"],
        json!({"policy":"window","preemptible_tasks":0,"preempting_tasks":0})
    );

    let cli = node.run_cli(&["--json", "check"]);
    assert_success(&cli, "CLI compatibility check");
    let check: Value = serde_json::from_slice(&cli.output.stdout).expect("CLI check emits JSON");
    assert_eq!(check["compatible"], json!(true));

    assert_eq!(
        node.request("GET", "/devices?refresh=yes", None).status,
        200
    );
    assert_eq!(node.request("GET", "/tasks/%2e%2e/log", None).status, 400);
    assert_eq!(node.request("POST", "/tasks", Some(b"{")).status, 400);
    for endpoint in ["/sandbox/acquire", "/sandbox/join"] {
        assert_eq!(node.request("POST", endpoint, Some(b"{")).status, 410);
    }

    let task = json!({"command": "true", "device_num": 0, "user_id": "nobody"});
    let mut root_task = task.clone();
    root_task["user_id"] = json!("root");
    assert_eq!(node.post_json("/tasks", &root_task).0, 403);
    assert_eq!(node.post_json("/tasks", &task).0, 503);

    let (status, result) = post_empty(&node, "/maintenance/resume");
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["maintenance"]["paused"], json!(false));

    let mut bad_device = task.clone();
    bad_device["device_num"] = json!(1);
    assert_eq!(node.post_json("/tasks", &bad_device).0, 400);
    let mut command_argv = task.clone();
    command_argv["command_argv"] = json!(["true"]);
    assert_eq!(node.post_json("/tasks", &command_argv).0, 400);

    let (status, result) = post_empty(&node, "/maintenance/pause");
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["maintenance"]["pause_in_progress"], json!(true));
    assert_eq!(post_empty(&node, "/maintenance/resume").0, 409);
    wait_for_drain(&node);

    let orphan = node.root().join("cgroups/sandbox_sbx_test_orphan.slice");
    fs::create_dir(&orphan).expect("create synthetic residual cgroup directory");
    let (status, maintenance) = node.get_json("/maintenance");
    assert_eq!(status, 200, "{maintenance}");
    let maintenance = &maintenance["maintenance"];
    assert_eq!(maintenance["quiet"], json!(false));
    assert_eq!(
        maintenance["sandbox_lifecycle"]["residuals"],
        json!(["sbx_test_orphan.slice"])
    );
    fs::remove_dir(&orphan).expect("remove synthetic residual");
    wait_for_drain(&node);

    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

fn run_cpu_task(deadline: bool) {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping task execution test because the worker rejects UID 0 tasks");
        return;
    }
    let node = Node::new();
    fs::write(node.root().join("allow-cpu"), "").expect("mark CPU tasks allowed");
    assert_eq!(post_empty(&node, "/maintenance/resume").0, 200);

    let timeout = if deadline { "1s" } else { "10s" };
    let mut args = vec![
        "--json",
        "submit",
        "--device-num",
        "0",
        "--timeout",
        timeout,
        "--",
    ];
    if deadline {
        args.extend(["/usr/bin/sleep", "8"]);
    } else {
        args.extend(["/usr/bin/printf", "%s", "NEUBOX fixture"]);
    }
    let submit = node.run_cli(&args);
    assert_success(&submit, "CLI submit");
    let submit_json: Value =
        serde_json::from_slice(&submit.output.stdout).expect("submit output is JSON");
    let task_id = submit_json["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("task_id missing in {submit_json}"))
        .to_string();

    let mut task = Value::Null;
    for _ in 0..200 {
        let (code, current) = node.get_json(&format!("/tasks/{task_id}"));
        assert_eq!(code, 200, "{current}");
        task = current;
        if matches!(
            task["status"].as_str(),
            Some("failed" | "completed" | "cancelled")
        ) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if deadline {
        assert_eq!(task["status"], json!("failed"), "{task}");
        assert_eq!(task["result"]["returncode"], json!(124), "{task}");
        assert_eq!(task["result"]["timed_out"], json!(true), "{task}");
        assert_eq!(
            task["result"]["error"],
            json!("execution_timeout"),
            "{task}"
        );
    } else {
        assert_eq!(
            task["status"],
            json!("completed"),
            "status={} task={task}",
            task["status"]
        );
        let (code, log) = node.get_json(&format!("/tasks/{task_id}/log"));
        assert_eq!(code, 200, "{log}");
        let data = log["data"].as_str().unwrap_or("");
        assert!(
            data.contains("NEUBOX fixture"),
            "log did not contain output: {log}"
        );
    }

    assert_eq!(post_empty(&node, "/maintenance/pause").0, 200);
    wait_for_drain(&node);
    let operations = fs::read_to_string(node.root().join("operations")).expect("operations log");
    let create = operations.find("create sbx_").expect("create operation");
    let join = operations.find("join sbx_").expect("join operation");
    let destroy = operations.find("destroy sbx_").expect("destroy operation");
    assert!(
        create < join && join < destroy,
        "operations out of order: {operations}"
    );
}

#[test]
fn client_cpu_submit_execution_and_release_printf() {
    run_cpu_task(false);
}

#[test]
fn client_cpu_submit_execution_and_release_hard_timeout() {
    run_cpu_task(true);
}

#[test]
fn scheduler_policy_is_local_to_each_worker_config() {
    let fifo = Node::with_scheduler(Some("fifo"));
    let preemptive = Node::with_scheduler(Some("preemptive"));
    assert_eq!(fifo.get_json("/status").1["scheduler"]["policy"], "fifo");
    assert_eq!(
        preemptive.get_json("/status").1["scheduler"]["policy"],
        "preemptive"
    );
}

#[test]
fn live_node_settings_require_authentication_and_current_revision() {
    use neubox_integration::request_with_headers;
    use ring::hmac;
    use std::time::{SystemTime, UNIX_EPOCH};

    let legacy = Node::new();
    assert_eq!(legacy.get_json("/admin/config").0, 403);
    let secret = "test".repeat(12);
    let node = Node::with_admin(&secret);
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let call = |method: &str, body: Value| {
        let path = if method == "POST" {
            "/admin/config/reset"
        } else {
            "/admin/config"
        };
        let raw = serde_json::to_vec(&body).unwrap();
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let mut data = format!("{method}\n{path}\n{time}\n").into_bytes();
        data.extend_from_slice(&raw);
        let signature: String = hmac::sign(&key, &data)
            .as_ref()
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect();
        request_with_headers(
            node.port(),
            method,
            path,
            Some(&raw),
            &[("X-NeuBox-Time", &time), ("X-NeuBox-Signature", &signature)],
        )
        .unwrap()
    };

    assert_eq!(node.get_json("/admin/config").0, 403);
    let invalid = json!({"revision":0,"policy":"fifo","protected_devices":[1]});
    assert_eq!(call("PATCH", invalid).status, 400);
    assert_eq!(node.get_json("/status").1["scheduler"]["policy"], "window");
    let update = json!({"revision":0,"policy":"fifo","idle":{"timeout_seconds":0}});
    let response = call("PATCH", update.clone());
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["protection"]["revision"], 1);
    assert_eq!(
        node.get_json("/status").1["maintenance"]["idle_watchdog"]["enabled"],
        false
    );
    assert_eq!(call("PATCH", update).status, 400);
    assert_eq!(call("GET", json!({})).json()["policy"], "fifo");
    assert_eq!(
        legacy.get_json("/status").1["scheduler"]["policy"],
        "window"
    );
    let restored = call("POST", json!({"revision":1})).json();
    assert_eq!(restored["policy"], "window");
    assert_eq!(restored["idle"]["timeout_seconds"], 900.0);
}
