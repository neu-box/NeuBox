use crate::cli::Options;
use crate::support::{Deployment, inside_sandbox};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub enum TestOutcome {
    Pass,
    Skip(String),
}

pub type TestFn = fn(&mut Deployment) -> Result<TestOutcome>;

#[derive(Clone, Debug)]
pub struct TestSpec {
    pub id: &'static str,
    pub category: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub restart: bool,
    pub func: TestFn,
}

impl TestSpec {
    pub fn search_text(&self) -> String {
        format!(
            "{} {} {} {}",
            self.id, self.category, self.name, self.description
        )
    }
}

#[derive(Clone, Debug)]
pub enum RecordOutcome {
    Passed,
    Skipped(String),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct TestRecord {
    pub id: String,
    pub category: String,
    pub name: String,
    pub outcome: RecordOutcome,
    pub duration: Duration,
}

pub fn registry() -> Vec<TestSpec> {
    crate::tests::registry()
}

pub fn selected_specs(options: &Options) -> Vec<TestSpec> {
    let mut specs: Vec<TestSpec> = registry()
        .into_iter()
        .filter(|spec| options.accepts(&spec.search_text()))
        .collect();
    let (mut ordinary, restart): (Vec<TestSpec>, Vec<TestSpec>) =
        specs.drain(..).partition(|spec| !spec.restart);
    ordinary.extend(restart);
    ordinary
}

pub fn verify_registry(specs: &[TestSpec]) -> Result<()> {
    if specs.is_empty() {
        bail!("test registry is empty");
    }
    let mut seen = HashSet::new();
    for spec in specs {
        if !seen.insert(spec.id) {
            bail!("duplicate test id in registry: {}", spec.id);
        }
        if spec.id.is_empty() || spec.name.is_empty() {
            bail!("empty test id or name in registry");
        }
    }
    Ok(())
}

pub fn preflight(deployment: &mut Deployment) -> Result<()> {
    if inside_sandbox() {
        bail!(
            "acceptance process is inside a NeuBox sandbox; run the acceptance suite from the deployment host, outside sandboxes"
        );
    }
    if !deployment.config_path.is_empty() {
        let _ = deployment.config();
    }
    let health = deployment.client.healthz().with_context(|| {
        format!(
            "Worker health check failed ({}); start it with `neubox node setup` and verify /healthz is reachable",
            deployment.url
        )
    })?;
    if health.status != 200 {
        bail!(
            "{}/healthz returned HTTP {}; Worker is not ready:\n{}",
            deployment.url,
            health.status,
            health.text.chars().take(1000).collect::<String>()
        );
    }
    let payload = health.json()?;
    let api_version = payload.get("api_version").and_then(Value::as_i64);
    if !matches!(api_version, Some(version) if version >= 2) {
        bail!(
            "/healthz api_version={:?}, this acceptance suite requires >= 2",
            payload.get("api_version")
        );
    }
    if payload.get("role").and_then(Value::as_str) != Some("worker") {
        bail!(
            "/healthz role={:?}, expected \"worker\"",
            payload.get("role")
        );
    }
    let account = crate::support::user_account(&deployment.user);
    match account {
        None => bail!(
            "precondition unmet: task user {:?} does not exist; pass --user with a real Linux account",
            deployment.user
        ),
        Some(ref user) if user.uid == 0 => bail!(
            "ordinary command tasks must not use root/UID0 account {:?}; pass --user with a non-root account",
            deployment.user
        ),
        Some(_) => {}
    }
    let status = deployment.status()?;
    for field in [
        "total_devices",
        "idle_devices",
        "active_sandboxes",
        "dev_status",
    ] {
        if status.get(field).is_none() {
            bail!("/status is missing field {field:?}: {status}");
        }
    }
    deployment.manifest()?;
    Ok(())
}

pub fn finalize_suite_result(records: &mut Vec<TestRecord>, all_ok: bool) -> bool {
    if records.is_empty() {
        records.push(TestRecord {
            id: "selection::empty".to_string(),
            category: "selection".to_string(),
            name: "empty".to_string(),
            outcome: RecordOutcome::Failed(
                "no tests selected; refusing to report success for an empty suite".to_string(),
            ),
            duration: Duration::ZERO,
        });
        return false;
    }
    let all_skipped = records
        .iter()
        .all(|record| matches!(record.outcome, RecordOutcome::Skipped(_)));
    if all_skipped {
        records.push(TestRecord {
            id: "selection::all_skipped".to_string(),
            category: "selection".to_string(),
            name: "all_skipped".to_string(),
            outcome: RecordOutcome::Failed(
                "all selected tests were skipped; required acceptance coverage did not run"
                    .to_string(),
            ),
            duration: Duration::ZERO,
        });
        return false;
    }
    all_ok
}

pub fn run(options: &Options) -> (Vec<TestRecord>, bool) {
    let specs = selected_specs(options);
    let mut records = Vec::new();
    if specs.is_empty() {
        let ok = finalize_suite_result(&mut records, true);
        return (records, ok);
    }
    let deployment_result = Deployment::new(options);
    let mut deployment = match deployment_result {
        Ok(deployment) => deployment,
        Err(error) => {
            records.push(TestRecord {
                id: "preflight::deployment-init".to_string(),
                category: "preflight".to_string(),
                name: "deployment-init".to_string(),
                outcome: RecordOutcome::Failed(format!("{error:#}")),
                duration: Duration::ZERO,
            });
            return (records, false);
        }
    };
    if let Err(error) = preflight(&mut deployment) {
        let message = format!("{error:#}");
        if !options.quiet {
            eprintln!("safety preflight failed: {message}");
        }
        records.push(TestRecord {
            id: "preflight::safety".to_string(),
            category: "preflight".to_string(),
            name: "safety".to_string(),
            outcome: RecordOutcome::Failed(message),
            duration: Duration::ZERO,
        });
        return (records, false);
    }
    if !options.quiet {
        println!("target: {}", deployment.url);
        println!("task user: {}", deployment.user);
        println!("reaper interval: {:.0}s", deployment.reaper_interval());
    }
    let mut all_ok = true;
    let total = specs.len();
    for (index, spec) in specs.iter().enumerate() {
        if !options.quiet {
            if options.verbose {
                println!("{}/{} {} — {}", index + 1, total, spec.id, spec.description);
            }
            println!("RUN  {}", spec.id);
        }
        let mark = deployment.mark();
        let started = Instant::now();
        let raw = catch_unwind(AssertUnwindSafe(|| (spec.func)(&mut deployment)));
        let duration = started.elapsed();
        let outcome = match raw {
            Ok(Ok(TestOutcome::Pass)) => RecordOutcome::Passed,
            Ok(Ok(TestOutcome::Skip(reason))) => RecordOutcome::Skipped(reason),
            Ok(Err(error)) => {
                let message = format!("{error:#}");
                if message.starts_with("precondition unmet:") || message.starts_with("skipped:") {
                    RecordOutcome::Skipped(message)
                } else {
                    all_ok = false;
                    RecordOutcome::Failed(message)
                }
            }
            Err(panic) => {
                all_ok = false;
                let message = if let Some(text) = panic.downcast_ref::<&str>() {
                    (*text).to_string()
                } else if let Some(text) = panic.downcast_ref::<String>() {
                    text.clone()
                } else {
                    "panic with non-string payload".to_string()
                };
                RecordOutcome::Failed(format!("panic: {message}"))
            }
        };
        let recycled = deployment.cleanup_since(&mark);
        if options.verbose && !recycled.is_empty() {
            println!("  cleanup: {}", recycled.join(", "));
        }
        match &outcome {
            RecordOutcome::Passed => {
                if !options.quiet {
                    println!("PASS {} ({:.2}s)", spec.id, duration.as_secs_f64());
                } else {
                    print!(".");
                }
            }
            RecordOutcome::Skipped(reason) => {
                if !options.quiet {
                    println!(
                        "SKIP {} ({:.2}s) — {}",
                        spec.id,
                        duration.as_secs_f64(),
                        reason
                    );
                } else {
                    print!("s");
                }
            }
            RecordOutcome::Failed(message) => {
                if !options.quiet {
                    println!(
                        "FAIL {} ({:.2}s)\n{}\n",
                        spec.id,
                        duration.as_secs_f64(),
                        message
                    );
                } else {
                    print!("F");
                }
            }
        }
        records.push(TestRecord {
            id: spec.id.to_string(),
            category: spec.category.to_string(),
            name: spec.name.to_string(),
            outcome,
            duration,
        });
    }
    deployment.cleanup();
    if options.quiet {
        println!();
    }
    let ok = finalize_suite_result(&mut records, all_ok);
    (records, ok)
}

pub fn print_summary(records: &[TestRecord], quiet: bool) {
    let passed = records
        .iter()
        .filter(|record| matches!(record.outcome, RecordOutcome::Passed))
        .count();
    let skipped = records
        .iter()
        .filter(|record| matches!(record.outcome, RecordOutcome::Skipped(_)))
        .count();
    let failed = records
        .iter()
        .filter(|record| matches!(record.outcome, RecordOutcome::Failed(_)))
        .count();
    if quiet {
        println!("{passed} passed, {skipped} skipped, {failed} failed");
    } else {
        println!(
            "\nSUMMARY: {passed} passed, {skipped} skipped, {failed} failed, {} total",
            records.len()
        );
        for record in records {
            if let RecordOutcome::Skipped(reason) = &record.outcome {
                println!("SKIP {} — {}", record.id, reason);
            }
        }
    }
}

fn xml_escape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            ch if (ch as u32) < 0x20 && ch != '\n' && ch != '\r' && ch != '\t' => {
                output.push(' ');
            }
            ch => output.push(ch),
        }
    }
    output
}

pub fn render_junit(records: &[TestRecord]) -> String {
    let tests = records.len();
    let failures = records
        .iter()
        .filter(|record| matches!(record.outcome, RecordOutcome::Failed(_)))
        .count();
    let skipped = records
        .iter()
        .filter(|record| matches!(record.outcome, RecordOutcome::Skipped(_)))
        .count();
    let total_time: f64 = records
        .iter()
        .map(|record| record.duration.as_secs_f64())
        .sum();
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(&format!(
        "<testsuites>\n  <testsuite name=\"neubox-acceptance\" tests=\"{tests}\" failures=\"{failures}\" errors=\"0\" skipped=\"{skipped}\" time=\"{total_time:.6}\">\n"
    ));
    for record in records {
        xml.push_str(&format!(
            "    <testcase classname=\"{}\" name=\"{}\" time=\"{:.6}\"",
            xml_escape(&record.category),
            xml_escape(&record.name),
            record.duration.as_secs_f64()
        ));
        match &record.outcome {
            RecordOutcome::Passed => xml.push_str(" />\n"),
            RecordOutcome::Skipped(reason) => {
                xml.push_str(&format!(
                    ">\n      <skipped message=\"{}\" />\n    </testcase>\n",
                    xml_escape(reason)
                ));
            }
            RecordOutcome::Failed(message) => {
                xml.push_str(&format!(
                    ">\n      <failure message=\"{}\">{}</failure>\n    </testcase>\n",
                    xml_escape(message.lines().next().unwrap_or("test failed")),
                    xml_escape(message)
                ));
            }
        }
    }
    xml.push_str("  </testsuite>\n</testsuites>\n");
    xml
}

pub fn write_junit(path: &Path, records: &[TestRecord]) -> Result<()> {
    let xml = render_junit(records);
    fs::write(path, xml).with_context(|| format!("write JUnit XML report {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_well_formed_and_categories_present() {
        let specs = registry();
        verify_registry(&specs).unwrap();
        let categories: HashSet<&str> = specs.iter().map(|spec| spec.category).collect();
        for expected in [
            "basic",
            "host",
            "multi",
            "scheduling",
            "isolation",
            "docker",
            "submit",
            "maintenance",
        ] {
            assert!(categories.contains(expected), "missing category {expected}");
        }
    }

    #[test]
    fn filter_selects_tests_and_restart_stays_last() {
        let mut options = Options::default();
        options
            .filters
            .push(crate::cli::parse_filter("maintenance").unwrap());
        let selected = selected_specs(&options);
        assert!(!selected.is_empty());
        assert!(selected.iter().all(|spec| spec.category == "maintenance"));
        assert!(selected.iter().all(|spec| spec.restart));
        let mut options = Options::default();
        options
            .filters
            .push(crate::cli::parse_filter("docker").unwrap());
        let selected = selected_specs(&options);
        let restart_positions: Vec<usize> = selected
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.restart)
            .map(|(index, _)| index)
            .collect();
        if let Some(first_restart) = restart_positions.first() {
            assert!(selected[*first_restart..].iter().all(|spec| spec.restart));
        }
    }

    #[test]
    fn junit_xml_escapes_messages_and_counts_outcomes() {
        let records = vec![
            TestRecord {
                id: "a".to_string(),
                category: "basic".to_string(),
                name: "one".to_string(),
                outcome: RecordOutcome::Passed,
                duration: Duration::from_millis(10),
            },
            TestRecord {
                id: "b".to_string(),
                category: "basic".to_string(),
                name: "two".to_string(),
                outcome: RecordOutcome::Skipped("no <docker> & image".to_string()),
                duration: Duration::from_millis(20),
            },
            TestRecord {
                id: "c".to_string(),
                category: "basic".to_string(),
                name: "three".to_string(),
                outcome: RecordOutcome::Failed("bad\n<value>".to_string()),
                duration: Duration::from_millis(30),
            },
        ];
        let xml = render_junit(&records);
        assert!(xml.contains("tests=\"3\""));
        assert!(xml.contains("failures=\"1\""));
        assert!(xml.contains("skipped=\"1\""));
        assert!(xml.contains("no &lt;docker&gt; &amp; image"));
        assert!(xml.contains("&lt;value&gt;"));
    }

    #[test]
    fn junit_xml_is_written_to_disk_without_live_operations() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().join("report.xml");
        let records = vec![TestRecord {
            id: "basic::one".to_string(),
            category: "basic".to_string(),
            name: "one".to_string(),
            outcome: RecordOutcome::Passed,
            duration: Duration::from_millis(5),
        }];
        write_junit(&path, &records).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("<testsuite name=\"neubox-acceptance\""));
        assert!(written.contains("<testcase classname=\"basic\" name=\"one\""));
    }

    fn record(outcome: RecordOutcome) -> TestRecord {
        TestRecord {
            id: "t".to_string(),
            category: "basic".to_string(),
            name: "t".to_string(),
            outcome,
            duration: Duration::ZERO,
        }
    }

    #[test]
    fn empty_and_all_skipped_suites_fail_closed() {
        let mut empty = Vec::new();
        assert!(!finalize_suite_result(&mut empty, true));
        assert_eq!(empty.len(), 1);
        assert!(
            matches!(&empty[0].outcome, RecordOutcome::Failed(message) if message.contains("no tests selected"))
        );

        let mut all_skipped = vec![record(RecordOutcome::Skipped(
            "optional missing".to_string(),
        ))];
        assert!(!finalize_suite_result(&mut all_skipped, true));
        assert_eq!(all_skipped.len(), 2);
        assert!(matches!(
            &all_skipped[1].outcome,
            RecordOutcome::Failed(message) if message.contains("all selected tests were skipped")
        ));

        let mut mixed = vec![
            record(RecordOutcome::Passed),
            record(RecordOutcome::Skipped("optional missing".to_string())),
        ];
        assert!(finalize_suite_result(&mut mixed, true));

        let mut failed = vec![record(RecordOutcome::Failed("boom".to_string()))];
        assert!(!finalize_suite_result(&mut failed, false));
    }
}
