use super::{container_prereqs, pass, plain};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{Deployment, Prerequisite, run_container};
use anyhow::{Result, bail};

pub fn registry() -> Vec<TestSpec> {
    vec![plain(
        "docker::release_stops_registered_container",
        "docker",
        "release_stops_registered_container",
        "releasing a sandbox stops its registered container without deleting it and unregisters it",
        test_release_stops_container,
    )]
}

fn test_release_stops_container(d: &mut Deployment) -> Result<TestOutcome> {
    let image = match container_prereqs(d)? {
        Prerequisite::Ready(image) => image,
        Prerequisite::Skip(reason) => return super::skip(reason),
    };
    let device = d.require_idle(1)?[0];
    let baseline = d.idle_devices()?;
    d.with_task_sandbox(&[device], 0, 300, |d, name| {
        let (reference, result) = run_container(d, &image, Some(name), "sleep 600", true, 180.0)?;
        if result.returncode != Some(0) {
            bail!(
                "annotated container failed to start:\n{}",
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        let container_id = d.container_id_of(&reference)?;
        if d.wait_container_registered(&container_id, 60.0)? != name {
            bail!("container did not register to sandbox {name}");
        }
        d.wait_idle_at_most(baseline - 1, 30.0)?;
        let released = d.client.release(name, None, Some(d.task_timeout))?;
        if released.status != 200 {
            bail!("sandbox release failed: {}", released.text);
        }
        d.wait_container_stopped(&reference, d.reaper_timeout)?;
        let status = d.sandbox_of_container(&container_id)?.json()?;
        let registered = status
            .get("sandbox_name")
            .map(|value| !value.is_null())
            .unwrap_or(false);
        if registered {
            bail!("sandbox release left container {container_id} registered: {status}");
        }
        d.wait_sandbox_gone(name, d.reaper_timeout)?;
        Ok(())
    })?;
    pass()
}
