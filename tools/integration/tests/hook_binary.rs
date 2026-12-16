use std::net::TcpListener;
use std::path::Path;
use std::time::Duration;

use neubox_integration::{
    CONTAINER_ID, FakeWorker, LiveProcess, Node, PLACEHOLDER_SANDBOX, SANDBOX,
    assert_contract_body, assert_no_escaped_chinese, assert_nonzero_hook, count_rows, hook_binary,
    insert_sandbox, oci_state, run_hook, write_bundle,
};
use serde_json::json;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().expect("create temporary fixture directory")
}

#[test]
fn hook_registers_with_state_annotation_before_bundle() {
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("bundle"), Some(PLACEHOLDER_SANDBOX));
    let process = LiveProcess::sleep("600");
    let server = FakeWorker::start(
        201,
        Some(json!({
            "sandbox_name": SANDBOX,
            "container_id": CONTAINER_ID,
            "mount_namespace": 123,
            "container_cgroup": "/system.slice/docker-fixture.scope",
            "status": "registered",
        })),
        false,
    );
    let state = oci_state(process.pid, &bundle, Some(SANDBOX), true);
    let run = run_hook(
        &hook_binary(),
        &server.url(),
        Some(&state),
        None,
        Duration::from_secs(30),
    );
    assert!(!run.timed_out, "successful hook timed out");
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "");
    assert_contract_body(&server.only_request(), process.pid, SANDBOX);
}

#[test]
fn hook_is_idempotent_when_runc_retries() {
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("bundle"), Some(PLACEHOLDER_SANDBOX));
    let process = LiveProcess::sleep("600");
    let state = oci_state(process.pid, &bundle, Some(SANDBOX), true);
    for status in [201_u16, 200_u16] {
        let server = FakeWorker::start(
            status,
            Some(
                json!({"status": if status == 201 { "registered" } else { "already_registered" }}),
            ),
            false,
        );
        let run = run_hook(
            &hook_binary(),
            &server.url(),
            Some(&state),
            None,
            Duration::from_secs(30),
        );
        assert!(!run.timed_out, "retry hook timed out");
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(run.stdout, "");
        assert_contract_body(&server.only_request(), process.pid, SANDBOX);
    }
}

#[test]
fn hook_reads_the_annotation_out_of_the_bundle() {
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("fallback-bundle"), Some(SANDBOX));
    let process = LiveProcess::sleep("600");
    let server = FakeWorker::start(
        201,
        Some(json!({"status": "registered", "sandbox_name": SANDBOX})),
        false,
    );
    let state = oci_state(process.pid, &bundle, None, false);
    let run = run_hook(
        &hook_binary(),
        &server.url(),
        Some(&state),
        None,
        Duration::from_secs(30),
    );
    assert!(!run.timed_out, "bundle hook timed out");
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, "");
    assert_contract_body(&server.only_request(), process.pid, SANDBOX);
}

#[test]
fn hook_rejects_a_pid_in_the_host_mount_namespace_against_real_worker() {
    // Ensure admission is active before talking to the container endpoint.
    let node = Node::new();
    let resumed = node.request("POST", "/maintenance/resume", None);
    assert_eq!(resumed.status, 200, "{}", resumed.body);
    insert_sandbox(&node.db_path(), SANDBOX, "ACTIVE");
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("bundle"), Some(PLACEHOLDER_SANDBOX));
    let process = LiveProcess::sleep("600");
    let state = oci_state(process.pid, &bundle, Some(SANDBOX), true);
    let run = run_hook(
        &hook_binary(),
        &format!("http://127.0.0.1:{}", node.port()),
        Some(&state),
        None,
        Duration::from_secs(30),
    );
    assert_nonzero_hook(&run, "host mount namespace");
    assert!(
        run.stderr.contains("docker_container_same_mount_namespace"),
        "stderr should carry rejection code: {}",
        run.stderr
    );
    assert_eq!(count_rows(&node.db_path(), "containers"), 0);
}

#[test]
fn hook_fails_closed_when_the_worker_is_unreachable() {
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("bundle"), Some(PLACEHOLDER_SANDBOX));
    let process = LiveProcess::sleep("600");
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("reserve dead loopback port");
    let dead_port = probe.local_addr().expect("reserved port").port();
    drop(probe);
    let state = oci_state(process.pid, &bundle, Some(SANDBOX), true);
    let run = run_hook(
        &hook_binary(),
        &format!("http://127.0.0.1:{dead_port}"),
        Some(&state),
        None,
        Duration::from_secs(30),
    );
    assert_nonzero_hook(&run, "unreachable worker");
    assert!(
        !run.stderr.is_empty(),
        "hook must explain unreachable worker"
    );
}

#[test]
fn registration_rejection_is_not_ascii_escaped() {
    let node = Node::new();
    let response = node.post_raw("/container/register", b"{}");
    assert_no_escaped_chinese(&response);
}

#[test]
fn hook_fails_closed_when_the_worker_says_no() {
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("bundle"), Some(PLACEHOLDER_SANDBOX));
    let process = LiveProcess::sleep("600");
    let cases: [(u16, &str, Option<&str>); 4] = [
        (404, "404 Not Found", Some("sandbox_not_found")),
        (500, "500 Internal Server Error", None),
        (400, "400 Bad Request", None),
        (409, "409 Conflict", Some("runtime_identity_changed")),
    ];
    for (status, status_text, code) in cases {
        let mut detail = json!({"error": "fake worker: this sandbox is not available"});
        if let Some(code) = code {
            detail["code"] = json!(code);
        }
        let server = FakeWorker::start(status, Some(detail.clone()), false);
        let state = oci_state(process.pid, &bundle, Some(SANDBOX), true);
        let run = run_hook(
            &hook_binary(),
            &server.url(),
            Some(&state),
            None,
            Duration::from_secs(30),
        );
        assert_nonzero_hook(&run, &format!("worker status {status}"));
        assert!(
            run.stderr.contains(status_text),
            "stderr missing status line {status_text:?}: {}",
            run.stderr
        );
        assert!(
            run.stderr
                .contains("fake worker: this sandbox is not available"),
            "stderr missing worker error: {}",
            run.stderr
        );
        if let Some(code) = code {
            assert!(
                run.stderr.contains(code),
                "stderr missing worker code {code:?}: {}",
                run.stderr
            );
        }
        assert_contract_body(&server.only_request(), process.pid, SANDBOX);
    }
}

#[test]
fn hook_times_out_before_runc_can_kill_it() {
    let dir = tempdir();
    let bundle = write_bundle(&dir.path().join("bundle"), Some(PLACEHOLDER_SANDBOX));
    let process = LiveProcess::sleep("600");
    let server = FakeWorker::start(200, None, true);
    let state = oci_state(process.pid, &bundle, Some(SANDBOX), true);
    let run = run_hook(
        &hook_binary(),
        &server.url(),
        Some(&state),
        None,
        Duration::from_secs(25),
    );
    assert_nonzero_hook(&run, "hanging worker");
    assert_contract_body(&server.only_request(), process.pid, SANDBOX);
    assert!(
        run.stderr.contains("Timeout") || run.stderr.contains("deadline"),
        "stderr should identify timeout/deadline: {}",
        run.stderr
    );
    let elapsed = run.elapsed.as_secs_f64();
    assert!(
        elapsed >= 7.9,
        "HTTP timeout returned before 8s ({elapsed:.2}s)"
    );
    assert!(
        elapsed < 10.0,
        "HTTP timeout must stay inside the 10s hook budget ({elapsed:.2}s)"
    );
}

#[test]
fn hook_rejects_a_broken_oci_state_without_hanging() {
    let server = FakeWorker::start(201, Some(json!({"status": "registered"})), false);
    let run = run_hook(
        &hook_binary(),
        &server.url(),
        None,
        Some("{"),
        Duration::from_secs(10),
    );
    assert_nonzero_hook(&run, "broken OCI state");
    assert!(!run.stderr.is_empty(), "hook must explain broken state");
    assert!(
        run.elapsed.as_secs_f64() < 5.0,
        "broken state should fail immediately ({:.2}s)",
        run.elapsed.as_secs_f64()
    );
    assert!(
        server.requests().is_empty(),
        "state failure must not contact worker"
    );
}

#[test]
fn hook_rejects_a_state_with_no_annotation_anywhere() {
    let dir = tempdir();
    let server = FakeWorker::start(200, None, false);
    let process = LiveProcess::sleep("600");

    let bare_bundle = write_bundle(&dir.path().join("bare-bundle"), None);
    let no_annotation_state = oci_state(process.pid, &bare_bundle, None, false);
    let without_annotation = run_hook(
        &hook_binary(),
        &server.url(),
        Some(&no_annotation_state),
        None,
        Duration::from_secs(30),
    );
    let missing_bundle_state = oci_state(process.pid, Path::new(""), None, false);
    let without_bundle = run_hook(
        &hook_binary(),
        &server.url(),
        Some(&missing_bundle_state),
        None,
        Duration::from_secs(30),
    );

    let expected_without_annotation = format!(
        "容器配置 {}/config.json 缺少 Neu Box 管理信息",
        bare_bundle.display()
    );
    let expected_without_bundle = "容器缺少 Neu Box 管理信息".to_string();
    for (run, reason) in [
        (&without_annotation, expected_without_annotation),
        (&without_bundle, expected_without_bundle),
    ] {
        assert_nonzero_hook(run, "missing annotation");
        assert!(run.stderr.contains(&reason), "stderr: {}", run.stderr);
    }
    assert!(
        server.requests().is_empty(),
        "no request may be sent without sandbox name"
    );
}
