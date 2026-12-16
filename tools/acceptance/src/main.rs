mod cli;
mod client;
mod runner;
mod support;
mod tests;

use cli::{Options, usage};
use std::collections::BTreeSet;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(run_main(&args))
}

fn run_main(args: &[String]) -> u8 {
    let options = match Options::parse_from(args.iter().cloned()) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("error: {error:#}\n\n{}", usage());
            return 1;
        }
    };
    if options.help {
        print!("{}", usage());
        return 0;
    }
    if options.version {
        println!("neu-box-deployment-tests {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if options.self_check {
        return self_check(&options);
    }
    if options.collect_only {
        return collect_only_exit(&options);
    }
    let (records, ok) = runner::run(&options);
    if let Some(path) = &options.junit_xml
        && let Err(error) = runner::write_junit(path, &records)
    {
        eprintln!("failed to write JUnit XML {}: {error:#}", path.display());
        return 1;
    }
    runner::print_summary(&records, options.quiet);
    if ok { 0 } else { 1 }
}

fn collect_only_exit(options: &Options) -> u8 {
    let specs = runner::selected_specs(options);
    if specs.is_empty() {
        if options.quiet {
            println!("0");
        }
        eprintln!("no tests selected; refusing to report success for an empty suite");
        return 1;
    }
    if options.quiet {
        println!("{}", specs.len());
    } else {
        for spec in &specs {
            if options.verbose {
                println!("{} — [{}] {}", spec.id, spec.category, spec.description);
            } else {
                println!("{}", spec.id);
            }
        }
    }
    0
}

fn self_check(options: &Options) -> u8 {
    let specs = runner::registry();
    println!("neu-box-deployment-tests: Rust acceptance suite");
    println!("package: neubox-acceptance {}", env!("CARGO_PKG_VERSION"));
    println!(
        "platform: {} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Err(error) = runner::verify_registry(&specs) {
        eprintln!("suite registry check failed: {error:#}");
        return 1;
    }
    let categories: BTreeSet<&str> = specs.iter().map(|spec| spec.category).collect();
    let selected = runner::selected_specs(options);
    println!("tests: {}", specs.len());
    println!(
        "categories: {}",
        categories.into_iter().collect::<Vec<_>>().join(", ")
    );
    println!("selected tests: {}", selected.len());
    println!("filters: {}", options.filters.len());
    println!("live operations performed: 0 (self-check is read-only)");
    for expected in [
        "basic",
        "host",
        "docker",
        "scheduling",
        "isolation",
        "maintenance",
    ] {
        if !specs.iter().any(|spec| spec.category == expected) {
            eprintln!("suite is missing required category {expected}");
            return 1;
        }
    }
    if specs.iter().any(|spec| spec.func as usize == 0) {
        eprintln!("suite contains a null test entry");
        return 1;
    }
    0
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[test]
    fn collect_only_empty_selection_fails() {
        let options =
            Options::parse_from(["--collect-only", "-q", "-k", "no_such_test_zzzz"]).unwrap();
        assert_eq!(collect_only_exit(&options), 1);
    }

    #[test]
    fn collect_only_nonempty_selection_succeeds() {
        let options = Options::parse_from(["--collect-only", "-q", "-k", "healthz"]).unwrap();
        assert_eq!(collect_only_exit(&options), 0);
    }
}
