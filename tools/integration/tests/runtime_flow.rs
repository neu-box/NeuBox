use std::fs;

use neubox_integration::{CONTAINER_ID, Node, OTHER_SANDBOX, SANDBOX, count_rows, insert_sandbox};
use serde_json::{Value, json};

fn active_node() -> Node {
    let node = Node::new();
    let response = node.request("POST", "/maintenance/resume", None);
    assert_eq!(response.status, 200, "{}", response.body);
    node
}

fn register(node: &Node, body: &Value) -> (u16, Value) {
    node.post_json("/container/register", body)
}

fn body_with(host_pid: Value, sandbox_cgroup: Value, container_id: Value) -> Value {
    json!({
        "container_id": container_id,
        "host_pid": host_pid,
        "sandbox_cgroup": sandbox_cgroup,
    })
}

#[test]
fn hook_rejects_missing_required_fields() {
    let node = active_node();
    let cases: [(Value, &str); 4] = [
        (
            json!({"host_pid": 4242, "sandbox_cgroup": SANDBOX}),
            "container_id",
        ),
        (
            json!({"container_id": CONTAINER_ID, "sandbox_cgroup": SANDBOX}),
            "host_pid",
        ),
        (
            json!({"container_id": CONTAINER_ID, "host_pid": 4242}),
            "sandbox_cgroup",
        ),
        (json!({}), "container_id"),
    ];
    for (body, field) in cases {
        let (status, answer) = register(&node, &body);
        assert_eq!(status, 400, "{answer}");
        assert!(
            answer.get("code").is_none(),
            "400 has no machine code: {answer}"
        );
        let error = answer["error"].as_str().unwrap_or("");
        assert!(error.contains(field), "error missing {field:?}: {answer}");
    }
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

#[test]
fn hook_rejects_a_useless_host_pid() {
    let node = active_node();
    let invalid_pids = [
        json!(0),
        json!(-1),
        json!(-999),
        json!("abc"),
        json!("1.5"),
        json!(""),
        Value::Null,
    ];
    for host_pid in invalid_pids {
        let body = body_with(host_pid.clone(), json!(SANDBOX), json!(CONTAINER_ID));
        let (status, answer) = register(&node, &body);
        assert_eq!(status, 400, "host_pid={host_pid}: {answer}");
        let error = answer["error"].as_str().unwrap_or("");
        assert!(error.contains("host_pid"), "host_pid={host_pid}: {answer}");
    }
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

#[test]
fn hook_rejects_blank_required_strings() {
    let node = active_node();
    let pid = std::process::id();
    let cases: [(&str, Value); 7] = [
        ("container_id", json!("")),
        ("container_id", json!("   ")),
        ("container_id", json!("\t\n")),
        ("container_id", Value::Null),
        ("sandbox_cgroup", json!("")),
        ("sandbox_cgroup", json!("   ")),
        ("sandbox_cgroup", Value::Null),
    ];
    for (field, value) in cases {
        let (container_id, sandbox) = if field == "container_id" {
            (value, json!(SANDBOX))
        } else {
            (json!(CONTAINER_ID), value)
        };
        let body = body_with(json!(pid), sandbox, container_id);
        let (status, answer) = register(&node, &body);
        assert_eq!(status, 400, "{field}: {answer}");
        let error = answer["error"].as_str().unwrap_or("");
        assert!(error.contains(field), "{field}: {answer}");
    }
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

#[test]
fn hook_rejects_pid_in_the_host_mount_namespace() {
    let node = active_node();
    insert_sandbox(&node.db_path(), SANDBOX, "ACTIVE");
    let body = body_with(
        json!(std::process::id()),
        json!(SANDBOX),
        json!(CONTAINER_ID),
    );
    let (status, answer) = register(&node, &body);
    assert_eq!(status, 409, "{answer}");
    assert_eq!(
        answer["code"],
        json!("docker_container_same_mount_namespace"),
        "{answer}"
    );
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

#[test]
fn hook_rejects_pid_that_is_already_gone() {
    let node = active_node();
    insert_sandbox(&node.db_path(), SANDBOX, "ACTIVE");
    let pid_max_text = fs::read_to_string("/proc/sys/kernel/pid_max")
        .expect("read kernel pid_max for dead PID fixture");
    let dead_pid: i64 = pid_max_text
        .trim()
        .parse::<i64>()
        .expect("pid_max is numeric")
        + 1;
    let body = body_with(json!(dead_pid), json!(SANDBOX), json!(CONTAINER_ID));
    let (status, answer) = register(&node, &body);
    assert_eq!(status, 409, "{answer}");
    assert_eq!(
        answer["code"],
        json!("docker_container_pid_invalid"),
        "{answer}"
    );
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

#[test]
fn sandbox_insert_helper_targets_the_worker_schema() {
    let node = active_node();
    insert_sandbox(&node.db_path(), SANDBOX, "ACTIVE");
    insert_sandbox(&node.db_path(), OTHER_SANDBOX, "CREATING");
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}
