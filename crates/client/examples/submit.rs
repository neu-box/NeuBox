//! Submit a CPU-only job to an explicitly chosen Worker, then poll and fetch its log.
use serde_json::{Value, json};
use std::{env, error::Error, thread, time::Duration};

fn main() -> Result<(), Box<dyn Error>> {
    let [worker, user]: [String; 2] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: submit WORKER_URL USER")?;
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .try_proxy_from_env(false)
        .redirects(0)
        .build();
    let tasks = format!("{}/tasks", worker.trim_end_matches('/'));
    let submitted: Value = agent
        .post(&tasks)
        .send_json(json!({
            "user_id":user, "device_num":0, "command_argv":["/usr/bin/printf", "hello NeuBox"]
        }))?
        .into_json()?;
    let id = submitted["task_id"].as_str().ok_or("missing task_id")?;
    let url = format!("{tasks}/{id}");
    eprintln!("task_id={id}");
    for _ in 0..150 {
        let task: Value = agent.get(&url).call()?.into_json()?;
        let status = task["status"].as_str().ok_or("missing status")?;
        if matches!(status, "completed" | "failed" | "cancelled") {
            let log = agent
                .get(&format!("{url}/log"))
                .query("raw", "1")
                .call()?
                .into_string()?;
            println!("{log}");
            if status == "completed" {
                return Ok(());
            }
            return Err(format!("task {id}: {}", task["result"]).into());
        }
        thread::sleep(Duration::from_secs(2));
    }
    Err(format!("stopped polling; check task {id} before resubmitting").into())
}
