use anyhow::{Context, Result, bail};
use std::path::PathBuf;

pub const DEFAULT_URL: &str = "http://127.0.0.1:59075";
pub const DEFAULT_CONFIG: &str = "/etc/neu-box/worker.env";
pub const DEFAULT_MANIFEST: &str = "/usr/share/neu-box/manifest.json";
pub const DEFAULT_SERVICE: &str = "neuboxd.service";
pub const DEFAULT_NEUBOX: &str = "/usr/local/bin/neubox";
pub const DEFAULT_TASK_TIMEOUT: f64 = 60.0;
pub const DEFAULT_REAPER_TIMEOUT: f64 = 120.0;

#[derive(Clone, Debug, PartialEq)]
pub enum FilterExpr {
    Term(String),
    Not(Box<FilterExpr>),
    And(Box<FilterExpr>, Box<FilterExpr>),
    Or(Box<FilterExpr>, Box<FilterExpr>),
}

impl FilterExpr {
    pub fn matches(&self, haystack: &str) -> bool {
        match self {
            FilterExpr::Term(term) => haystack.to_ascii_lowercase().contains(term),
            FilterExpr::Not(inner) => !inner.matches(haystack),
            FilterExpr::And(left, right) => left.matches(haystack) && right.matches(haystack),
            FilterExpr::Or(left, right) => left.matches(haystack) || right.matches(haystack),
        }
    }
}

pub fn parse_filter(expression: &str) -> Result<FilterExpr> {
    let mut tokens = Vec::new();
    for raw in expression.split_whitespace() {
        let mut current = String::new();
        for ch in raw.chars() {
            if ch == '(' || ch == ')' {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                tokens.push(ch.to_string());
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            tokens.push(current);
        }
    }
    if tokens.is_empty() {
        bail!("-k filter expression is empty");
    }
    let lowered: Vec<String> = tokens.into_iter().map(|t| t.to_ascii_lowercase()).collect();
    let mut cursor = 0;
    let expr = parse_or(&lowered, &mut cursor)?;
    if cursor != lowered.len() {
        bail!("unexpected token in -k expression: {:?}", lowered[cursor]);
    }
    Ok(expr)
}

fn parse_or(tokens: &[String], cursor: &mut usize) -> Result<FilterExpr> {
    let mut left = parse_and(tokens, cursor)?;
    while tokens.get(*cursor).map(String::as_str) == Some("or") {
        *cursor += 1;
        let right = parse_and(tokens, cursor)?;
        left = FilterExpr::Or(Box::new(left), Box::new(right));
    }
    Ok(left)
}

fn parse_and(tokens: &[String], cursor: &mut usize) -> Result<FilterExpr> {
    let mut left = parse_not(tokens, cursor)?;
    while tokens.get(*cursor).map(String::as_str) == Some("and") {
        *cursor += 1;
        let right = parse_not(tokens, cursor)?;
        left = FilterExpr::And(Box::new(left), Box::new(right));
    }
    Ok(left)
}

fn parse_not(tokens: &[String], cursor: &mut usize) -> Result<FilterExpr> {
    if tokens.get(*cursor).map(String::as_str) == Some("not") {
        *cursor += 1;
        return Ok(FilterExpr::Not(Box::new(parse_not(tokens, cursor)?)));
    }
    parse_primary(tokens, cursor)
}

fn parse_primary(tokens: &[String], cursor: &mut usize) -> Result<FilterExpr> {
    let Some(token) = tokens.get(*cursor) else {
        bail!("unexpected end of -k expression");
    };
    if token == "(" {
        *cursor += 1;
        let expr = parse_or(tokens, cursor)?;
        if tokens.get(*cursor).map(String::as_str) != Some(")") {
            bail!("missing ')' in -k expression");
        }
        *cursor += 1;
        return Ok(expr);
    }
    if token == ")" || token == "and" || token == "or" {
        bail!("unexpected token in -k expression: {token:?}");
    }
    *cursor += 1;
    Ok(FilterExpr::Term(token.clone()))
}

#[derive(Clone, Debug)]
pub struct Options {
    pub url: String,
    pub user: String,
    pub config: String,
    pub manifest: String,
    pub service: String,
    pub neubox: String,
    pub task_timeout: f64,
    pub reaper_timeout: f64,
    pub quiet: bool,
    pub verbose: bool,
    pub filters: Vec<FilterExpr>,
    pub collect_only: bool,
    pub self_check: bool,
    pub junit_xml: Option<PathBuf>,
    pub help: bool,
    pub version: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_string(),
            user: String::new(),
            config: DEFAULT_CONFIG.to_string(),
            manifest: DEFAULT_MANIFEST.to_string(),
            service: DEFAULT_SERVICE.to_string(),
            neubox: DEFAULT_NEUBOX.to_string(),
            task_timeout: DEFAULT_TASK_TIMEOUT,
            reaper_timeout: DEFAULT_REAPER_TIMEOUT,
            quiet: false,
            verbose: false,
            filters: Vec::new(),
            collect_only: false,
            self_check: false,
            junit_xml: None,
            help: false,
            version: false,
        }
    }
}

impl Options {
    pub fn parse_from<I, S>(args: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut options = Self::default();
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            let (name, inline) = match arg.split_once('=') {
                Some((left, right)) if left.starts_with("--") => (left, Some(right.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut take_value = |label: &str| -> Result<String> {
                if let Some(value) = inline.clone() {
                    return Ok(value);
                }
                index += 1;
                args.get(index)
                    .cloned()
                    .with_context(|| format!("{label} requires a value"))
            };
            match name {
                "--url" | "--deployment-url" => options.url = take_value(name)?,
                "--user" | "--deployment-user" => options.user = take_value(name)?,
                "--deployment-config" => options.config = take_value(name)?,
                "--deployment-manifest" => options.manifest = take_value(name)?,
                "--deployment-service" => options.service = take_value(name)?,
                "--deployment-neubox" | "--deployment-ctl" => options.neubox = take_value(name)?,
                "--task-timeout" => {
                    let value = take_value(name)?;
                    options.task_timeout = parse_positive_f64(name, &value)?;
                }
                "--reaper-timeout" => {
                    let value = take_value(name)?;
                    options.reaper_timeout = parse_positive_f64(name, &value)?;
                }
                "-q" | "--quiet" => options.quiet = true,
                "-v" | "--verbose" => options.verbose = true,
                "-k" => {
                    let value = take_value(name)?;
                    options.filters.push(parse_filter(&value)?);
                }
                "--collect-only" => options.collect_only = true,
                "--self-check" => options.self_check = true,
                "--junit-xml" | "--junitxml" => {
                    let value = take_value(name)?;
                    options.junit_xml = Some(PathBuf::from(value));
                }
                "--help" | "-h" => options.help = true,
                "--version" => options.version = true,
                _ if arg.starts_with("-k") && arg.len() > 2 => {
                    options.filters.push(parse_filter(&arg[2..])?);
                }
                _ if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 2 => {
                    for ch in arg[1..].chars() {
                        match ch {
                            'q' => options.quiet = true,
                            'v' => options.verbose = true,
                            _ => bail!("unknown option: -{ch}"),
                        }
                    }
                }
                _ => bail!("unknown argument: {arg}"),
            }
            index += 1;
        }
        if options.url.trim().is_empty() {
            bail!("--url must not be empty");
        }
        options.url = options.url.trim_end_matches('/').to_string();
        Ok(options)
    }

    pub fn accepts(&self, text: &str) -> bool {
        let haystack = text.to_ascii_lowercase();
        self.filters.iter().all(|filter| filter.matches(&haystack))
    }
}

fn parse_positive_f64(name: &str, value: &str) -> Result<f64> {
    let parsed: f64 = value
        .parse()
        .with_context(|| format!("{name} expects a number, got {value:?}"))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        bail!("{name} must be a positive number");
    }
    Ok(parsed)
}

pub fn usage() -> &'static str {
    "neu-box-deployment-tests — live NeuBox deployment acceptance suite\n\
\n\
Usage: neu-box-deployment-tests [OPTIONS]\n\
\n\
Target and deployment options:\n\
  --url, --deployment-url URL            Worker base URL (default http://127.0.0.1:59075)\n\
  --user, --deployment-user USER         Non-root Linux task user (default: current/SUDO_USER)\n\
  --deployment-config PATH               Worker env file (default /etc/neu-box/worker.env)\n\
  --deployment-manifest PATH             Installed manifest (default /usr/share/neu-box/manifest.json)\n\
  --deployment-service UNIT              systemd unit (default neuboxd.service)\n\
  --deployment-neubox, --deployment-ctl PATH\n\
                                         neubox CLI binary (default /usr/local/bin/neubox)\n\
  --task-timeout SECONDS                 Per-task timeout (default 60)\n\
  --reaper-timeout SECONDS               Reaper wait timeout (default 120)\n\
\n\
Execution control:\n\
  --collect-only                         List selected tests without touching Worker or host\n\
  -k EXPR                                Select tests (substring, and/or/not, parentheses)\n\
  -q, --quiet                            Compact output\n\
  -v, --verbose                          Verbose output\n\
  --junit-xml PATH, --junitxml PATH      Write JUnit XML report (same filename accepted)\n\
  --self-check                           Verify suite/binary metadata without live operations\n\
  --version                              Print version\n\
  -h, --help                             Show this help\n\
\n\
A plain run performs a read-only safety preflight and then executes live tests.\n\
cargo test and --self-check/--collect-only/--help never perform live operations.\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aliases_and_equals_forms() {
        let opts = Options::parse_from([
            "--deployment-url=http://127.0.0.1:1234/",
            "--deployment-user",
            "alice",
            "--deployment-config=/tmp/a.env",
            "--deployment-manifest",
            "/tmp/m.json",
            "--deployment-service=unit.service",
            "--deployment-ctl",
            "/tmp/neubox",
            "--task-timeout",
            "12.5",
            "--reaper-timeout=3",
            "-q",
            "-v",
            "--collect-only",
            "--junitxml=/tmp/out.xml",
        ])
        .unwrap();
        assert_eq!(opts.url, "http://127.0.0.1:1234");
        assert_eq!(opts.user, "alice");
        assert_eq!(opts.config, "/tmp/a.env");
        assert_eq!(opts.manifest, "/tmp/m.json");
        assert_eq!(opts.service, "unit.service");
        assert_eq!(opts.neubox, "/tmp/neubox");
        assert_eq!(opts.task_timeout, 12.5);
        assert_eq!(opts.reaper_timeout, 3.0);
        assert!(opts.quiet && opts.verbose && opts.collect_only);
        assert_eq!(opts.junit_xml, Some(PathBuf::from("/tmp/out.xml")));
    }

    #[test]
    fn parses_short_filter_forms() {
        let opts = Options::parse_from(["-ksubmit", "-qv"]).unwrap();
        assert_eq!(opts.filters.len(), 1);
        assert!(opts.quiet && opts.verbose);
        assert!(opts.accepts("submit::client_submit"));
        assert!(!opts.accepts("docker::container"));
        let opts = Options::parse_from(["-k", "docker or host"]).unwrap();
        assert!(opts.accepts("docker::container"));
        assert!(opts.accepts("host::device"));
        assert!(!opts.accepts("basic::healthz"));
    }

    #[test]
    fn filter_supports_boolean_expressions() {
        let filter = parse_filter("(docker or host) and not maintenance").unwrap();
        assert!(filter.matches("host::device"));
        assert!(filter.matches("docker::runs"));
        assert!(!filter.matches("maintenance::docker"));
        assert!(!filter.matches("basic::healthz"));
    }

    #[test]
    fn rejects_bad_options_and_numbers() {
        assert!(Options::parse_from(["--unknown"]).is_err());
        assert!(Options::parse_from(["--task-timeout", "0"]).is_err());
        assert!(Options::parse_from(["--url"]).is_err());
        assert!(parse_filter("foo and").is_err());
        assert!(parse_filter("(foo").is_err());
    }
}
