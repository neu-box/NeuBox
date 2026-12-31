//! neuboxd has two mutually exclusive entry points. Local maintenance never
//! enters the server, creates a scheduler, or applies accelerator policy.
mod admin;
mod http;
mod node;

use anyhow::{Context, Result, bail, ensure};
use neubox_control::{self as control, API_VERSION, SCHEMA_VERSION, VERSION};
use neubox_queue::Queue;
use node::Node;
use std::{env, path::PathBuf, process::ExitCode, sync::Arc, time::Duration};

const MAINTENANCE: &str = "__node_maintenance__";

fn variable(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|s| s.trim().trim_matches(['\'', '"']).to_owned())
        .filter(|s| !s.is_empty())
}

fn log_directory() -> Result<PathBuf> {
    let expand = |value: String| -> Result<PathBuf> {
        if let Some(suffix) = value.strip_prefix("~/") {
            Ok(PathBuf::from(env::var("HOME")?).join(suffix))
        } else {
            Ok(PathBuf::from(value))
        }
    };
    if let Some(dir) = variable("NEU_BOX_TASK_LOG_DIR") {
        return expand(dir);
    }
    let data = match variable("XDG_DATA_HOME") {
        Some(dir) => expand(dir)?,
        None => PathBuf::from(env::var("HOME")?).join(".local/share"),
    };
    Ok(data.join("neu-box/worker/task-logs"))
}

fn serve(config: Option<&str>, test_root: Option<&std::path::Path>) -> Result<()> {
    control::load_worker_env(config)?;
    let db = control::db_path();
    control::check_database(&db)?;
    let logs = log_directory()?;
    let host = variable("NEU_BOX_LISTEN").unwrap_or_else(|| "0.0.0.0".into());
    let port = variable("NEU_BOX_PORT")
        .as_deref()
        .unwrap_or("59075")
        .parse::<u16>()
        .context("NEU_BOX_PORT 必须为合法端口")?;
    let threads = variable("NEU_BOX_HTTP_THREADS")
        .as_deref()
        .unwrap_or("8")
        .parse::<usize>()
        .context("NEU_BOX_HTTP_THREADS 必须为正整数")?;
    ensure!(threads > 0, "NEU_BOX_HTTP_THREADS 必须为正整数");
    let interval = variable("NEU_BOX_SANDBOX_REAPER_INTERVAL")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(30)
        .max(1);
    if let Some(root) = test_root {
        ensure!(
            host == "127.0.0.1" && db.parent() == Some(root),
            "测试节点需要回环地址和临时数据库"
        );
        ensure!(
            variable("NEU_BOX_DEVICE_FILTER").as_deref() == Some("^$"),
            "测试节点不能管理设备"
        );
        ensure!(
            variable("NEU_BOX_SANDBOX_EXECUTABLE").map(PathBuf::from)
                == Some(root.join("neu-box-sandbox")),
            "测试节点需要模拟沙盒"
        );
        ensure!(
            variable("DOCKER_HOST") == Some(format!("unix://{}/no-docker.sock", root.display())),
            "测试节点需要独立 Docker 地址"
        );
    }
    // Establish exclusive ownership of the endpoint before any recovery.
    let server = tiny_http::Server::http((host.as_str(), port))
        .map_err(|e| anyhow::anyhow!("无法监听 {host}:{port}: {e}"))?;
    let node = Arc::new(Node::new(&db, test_root)?);
    node.devices.load_bpf()?;
    node.isolation.recover()?;
    let paused = control::pause_marker().try_exists()?;
    let queue = Arc::new(Queue::new(&db, &logs, node.clone(), paused)?);
    node.start_reaper(Duration::from_secs(interval))?;
    node.admin.start(node.clone(), queue.clone())?;
    queue.start();
    eprintln!("neuboxd {VERSION} 已监听 {host}:{port}, paused={paused}");
    http::run(server, threads, node, queue)
}

fn run(mut args: Vec<String>) -> Result<i32> {
    if let Some(index) = args.iter().position(|arg| arg == MAINTENANCE) {
        args.remove(index);
        return control::maintenance(&args);
    }
    let mut config = None;
    let mut requested = false;
    #[cfg(debug_assertions)]
    let mut test_root = None;
    #[cfg(not(debug_assertions))]
    let test_root = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            #[cfg(debug_assertions)]
            "--test-root" => {
                test_root = Some(std::path::Path::new(args.next().context("缺少测试目录")?))
            }
            "--config" => config = Some(args.next().context("--config 缺少路径")?.as_str()),
            s if s.starts_with("--config=") => config = s.strip_prefix("--config="),
            "--version" => {
                println!("{VERSION}");
                return Ok(0);
            }
            "--help" | "-h" => {
                println!(
                    "用法  neuboxd [--config FILE] serve\n      neuboxd --version\n\n本机维护请使用 neubox node。"
                );
                return Ok(0);
            }
            "serve" if !requested => requested = true,
            _ => bail!("未知参数 {arg}，请查看 neuboxd --help"),
        }
    }
    ensure!(requested, "需要 serve 子命令");
    serve(config, test_root)?;
    Ok(0)
}

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("neuboxd: {e:#}");
            ExitCode::FAILURE
        }
    }
}
