use neubox_executor::normalize_target;
use serde_json::json;
use std::path::Path;

#[test]
fn defaults_and_host_normalization() {
    assert_eq!(
        normalize_target(&json!(null)).unwrap(),
        json!({"type": "host"})
    );
    assert_eq!(
        normalize_target(&json!({})).unwrap(),
        json!({"type": "host"})
    );
    assert_eq!(
        normalize_target(&json!({"type": false})).unwrap(),
        json!({"type": "host", "workdir": "", "env": {}})
    );
    assert_eq!(
        normalize_target(&json!({"type": 0})).unwrap(),
        json!({"type": "host", "workdir": "", "env": {}})
    );
    let normalized = normalize_target(&json!({
        "type": " HOST ",
        "workdir": "/a/./b/../c//",
        "env": {"A": true, "B": 2, "C": 1.5, "D": "x"}
    }))
    .unwrap();
    assert_eq!(normalized["type"], "host");
    assert_eq!(normalized["workdir"], "/a/c");
    assert_eq!(normalized["env"]["A"], "True");
    assert_eq!(normalized["env"]["B"], "2");
    assert_eq!(normalized["env"]["C"], "1.5");
    assert_eq!(normalized["env"]["D"], "x");
}

#[test]
fn rejects_unknown_and_bad_fields() {
    assert!(normalize_target(&json!({"type": "host", "image": "x"})).is_err());
    assert!(normalize_target(&json!({"type": "other"})).is_err());
    assert!(normalize_target(&json!({"type": "host", "workdir": "relative"})).is_err());
    assert!(normalize_target(&json!({"type": "host", "workdir": "/x\0y"})).is_err());
    assert!(normalize_target(&json!({"type": "host", "env": {"1BAD": "x"}})).is_err());
    assert!(normalize_target(&json!({"type": "host", "env": {"A": null}})).is_err());
    assert!(normalize_target(&json!({"type": "host", "env": {"A": true}})).is_ok());
    assert!(normalize_target(&json!({"type": "host", "env": {"A\n": "x"}})).is_err());
    assert!(normalize_target(&json!({"type": "host", "env": []})).is_err());
    assert!(normalize_target(&json!([])).is_err());
}

#[test]
fn docker_target_and_mounts() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("data");
    std::fs::create_dir(&source).unwrap();
    let raw = json!({
        "type": "docker",
        "image": " repo/image:tag ",
        "workdir": "/work/../data",
        "env": {"KEY": "value"},
        "user": " 1000:1000 ",
        "mounts": [
            {"source": source, "target": "/mnt/data", "read_only": false},
            {"source": source, "target": "/ro"}
        ]
    });
    let normalized = normalize_target(&raw).unwrap();
    assert_eq!(normalized["type"], "docker");
    assert_eq!(normalized["image"], "repo/image:tag");
    assert_eq!(normalized["workdir"], "/data");
    assert_eq!(normalized["user"], "1000:1000");
    let mounts = normalized["mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 2);
    assert_eq!(mounts[0]["target"], "/mnt/data");
    assert_eq!(mounts[0]["read_only"], false);
    assert_eq!(mounts[1]["read_only"], true);
    assert_eq!(
        normalize_target(&json!({"type": "host", "workdir": "//foo//bar"})).unwrap()["workdir"],
        "//foo/bar"
    );
}

#[test]
fn docker_validation_failures() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("data");
    std::fs::write(&source, b"x").unwrap();
    assert!(normalize_target(&json!({"type": "docker"})).is_err());
    assert!(normalize_target(&json!({"type": "docker", "image": "bad image"})).is_err());
    assert!(normalize_target(&json!({"type": "docker", "image": "ok", "extra": 1})).is_err());
    assert!(normalize_target(&json!({"type": "docker", "image": "ok", "user": "  "})).is_err());
    assert!(
        normalize_target(&json!({
            "type": "docker",
            "image": "ok",
            "mounts": [{"source": "/definitely/missing", "target": "/x"}]
        }))
        .is_err()
    );
    assert!(
        normalize_target(&json!({
            "type": "docker",
            "image": "ok",
            "mounts": [
                {"source": source, "target": "/dup"},
                {"source": source, "target": "/dup"}
            ]
        }))
        .is_err()
    );
    assert!(
        normalize_target(&json!({
            "type": "docker",
            "image": "ok",
            "mounts": [{"source": source, "target": "/x", "bogus": true}]
        }))
        .is_err()
    );
    assert!(
        normalize_target(&json!({
            "type": "docker",
            "image": "ok",
            "mounts": [{"source": "rel", "target": "/x"}]
        }))
        .is_err()
    );
    assert!(Path::new("/").exists());
}
