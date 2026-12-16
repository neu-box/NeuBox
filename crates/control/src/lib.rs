mod commands;
mod config;
mod db_cli;
mod docker_config;
mod markers;
mod migrations;
mod paths;
mod pause;
mod runtime_config;
mod setup;
mod worker_config;

#[cfg(test)]
mod tests;

pub use config::{
    configured_path, database_path as db_path, env_int, env_text, load_role_environment,
    resolve_path, sandbox_executable_path, user_data_dir,
};
use db_cli::DbCommand;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const API_VERSION: u32 = 2;
pub const SCHEMA_VERSION: u32 = migrations::LATEST_SCHEMA_VERSION;

const ACTIONS: &[&str] = &["setup", "pause", "resume", "db", "sandbox", "test"];
const CAPABILITIES: &[&str] = &[
    "node-local-maintenance",
    "worker-api-v2",
    "sandbox-v2",
    "containers-v2",
];

pub fn load_worker_env(explicit: Option<&str>) -> anyhow::Result<()> {
    load_role_environment("worker", explicit).map(|_| ())
}

pub fn check_database(path: &Path) -> anyhow::Result<()> {
    migrations::require_current_schema(path)
}

pub fn database_version(path: &Path) -> anyhow::Result<u32> {
    Ok(migrations::schema_status(path)?.current)
}

pub fn pause_marker() -> PathBuf {
    config::pause_marker_path()
}

enum ParsedCommand {
    Help,
    Setup {
        timeout: i64,
        real_runc: Option<String>,
        restart_docker: bool,
    },
    Pause {
        timeout: i64,
    },
    Resume,
    SelfCheck {
        json: bool,
    },
    Db(DbCommand),
    Sandbox {
        args: Vec<String>,
    },
    Test {
        args: Vec<String>,
    },
}

struct ParsedArgs {
    config: Option<String>,
    command: ParsedCommand,
}

fn print_help() {
    println!(
        "usage: neubox node [-h] [--config CONFIG] {{setup,pause,resume,self-check,db,sandbox,test}} ...\n\nNeu Box 本机维护模式（由 neubox node 调用）\n\noptions:\n  -h, --help         show this help message and exit\n  --config CONFIG    环境配置文件；默认使用 NEU_BOX_CONFIG 或 /etc/neu-box/worker.env"
    );
}

fn parse_error(message: impl Into<String>) -> anyhow::Error {
    anyhow::anyhow!("{}", message.into())
}

fn take_option_value(args: &[String], index: &mut usize, name: &str) -> anyhow::Result<String> {
    let token = &args[*index];
    if let Some(value) = token.strip_prefix(&format!("{name}=")) {
        return Ok(value.to_string());
    }
    *index += 1;
    if *index >= args.len() {
        return Err(parse_error(format!(
            "argument {name}: expected one argument"
        )));
    }
    Ok(args[*index].clone())
}

fn parse_int(value: &str, name: &str) -> anyhow::Result<i64> {
    config::parse_python_int(value)
        .ok_or_else(|| parse_error(format!("argument {name}: invalid int value: '{value}'")))
}

fn parse_setup_rest(args: &[String]) -> anyhow::Result<ParsedCommand> {
    let mut timeout = 60;
    let mut real_runc = None;
    let mut restart_docker = false;
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        if token == "-h" || token == "--help" {
            return Ok(ParsedCommand::Help);
        } else if token == "--timeout" || token.starts_with("--timeout=") {
            let value = take_option_value(args, &mut i, "--timeout")?;
            timeout = parse_int(&value, "--timeout")?;
        } else if token == "--real-runc" || token.starts_with("--real-runc=") {
            let value = take_option_value(args, &mut i, "--real-runc")?;
            real_runc = Some(value);
        } else if token == "--restart-docker" {
            restart_docker = true;
        } else {
            return Err(parse_error(format!("unrecognized arguments: {token}")));
        }
        i += 1;
    }
    Ok(ParsedCommand::Setup {
        timeout,
        real_runc,
        restart_docker,
    })
}

fn parse_pause_rest(args: &[String]) -> anyhow::Result<ParsedCommand> {
    let mut timeout = 0;
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        if token == "-h" || token == "--help" {
            return Ok(ParsedCommand::Help);
        } else if token == "--timeout" || token.starts_with("--timeout=") {
            let value = take_option_value(args, &mut i, "--timeout")?;
            timeout = parse_int(&value, "--timeout")?;
        } else {
            return Err(parse_error(format!("unrecognized arguments: {token}")));
        }
        i += 1;
    }
    Ok(ParsedCommand::Pause { timeout })
}

fn parse_self_check_rest(args: &[String]) -> anyhow::Result<ParsedCommand> {
    let mut json = false;
    for token in args {
        match token.as_str() {
            "--json" => json = true,
            "-h" | "--help" => return Ok(ParsedCommand::Help),
            other => return Err(parse_error(format!("unrecognized arguments: {other}"))),
        }
    }
    Ok(ParsedCommand::SelfCheck { json })
}

fn parse_db_rest(args: &[String]) -> anyhow::Result<ParsedCommand> {
    if args.is_empty() {
        return Err(parse_error(
            "the following arguments are required: db_command",
        ));
    }
    if args[0] == "-h" || args[0] == "--help" {
        return Ok(ParsedCommand::Help);
    }
    let action = args[0].as_str();
    let rest = &args[1..];
    match action {
        "status" | "migrate" | "check" => {
            if let Some(extra) = rest.first() {
                if extra == "-h" || extra == "--help" {
                    return Ok(ParsedCommand::Help);
                }
                return Err(parse_error(format!("unrecognized arguments: {extra}")));
            }
            let command = match action {
                "status" => DbCommand::Status,
                "migrate" => DbCommand::Migrate,
                _ => DbCommand::Check,
            };
            Ok(ParsedCommand::Db(command))
        }
        "backup" => {
            let mut output_dir = None;
            let mut i = 0;
            while i < rest.len() {
                let token = rest[i].as_str();
                if token == "-h" || token == "--help" {
                    return Ok(ParsedCommand::Help);
                } else if token == "--output-dir" || token.starts_with("--output-dir=") {
                    output_dir = Some(take_option_value(rest, &mut i, "--output-dir")?);
                } else {
                    return Err(parse_error(format!("unrecognized arguments: {token}")));
                }
                i += 1;
            }
            Ok(ParsedCommand::Db(DbCommand::Backup { output_dir }))
        }
        "restore" => {
            let mut input = None;
            let mut output_dir = None;
            let mut i = 0;
            while i < rest.len() {
                let token = rest[i].as_str();
                if token == "-h" || token == "--help" {
                    return Ok(ParsedCommand::Help);
                } else if token == "--input" || token.starts_with("--input=") {
                    input = Some(take_option_value(rest, &mut i, "--input")?);
                } else if token == "--output-dir" || token.starts_with("--output-dir=") {
                    output_dir = Some(take_option_value(rest, &mut i, "--output-dir")?);
                } else {
                    return Err(parse_error(format!("unrecognized arguments: {token}")));
                }
                i += 1;
            }
            let Some(input) = input else {
                return Err(parse_error("the following arguments are required: --input"));
            };
            Ok(ParsedCommand::Db(DbCommand::Restore { input, output_dir }))
        }
        other => Err(parse_error(format!(
            "invalid choice: '{other}' (choose from 'status', 'migrate', 'check', 'backup', 'restore')"
        ))),
    }
}

fn parse_args(args: &[String]) -> anyhow::Result<ParsedArgs> {
    let mut config = None;
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        if token == "-h" || token == "--help" {
            return Ok(ParsedArgs {
                config,
                command: ParsedCommand::Help,
            });
        }
        if token == "--config" || token.starts_with("--config=") {
            config = Some(take_option_value(args, &mut i, "--config")?);
            i += 1;
            continue;
        }
        if token.starts_with('-') {
            return Err(parse_error(format!("unrecognized arguments: {token}")));
        }
        let rest = &args[i + 1..];
        let command = match token {
            "setup" => parse_setup_rest(rest)?,
            "pause" => parse_pause_rest(rest)?,
            "resume" => {
                if let Some(extra) = rest.first() {
                    if extra == "-h" || extra == "--help" {
                        ParsedCommand::Help
                    } else {
                        return Err(parse_error(format!("unrecognized arguments: {extra}")));
                    }
                } else {
                    ParsedCommand::Resume
                }
            }
            "self-check" => parse_self_check_rest(rest)?,
            "db" => parse_db_rest(rest)?,
            "sandbox" => ParsedCommand::Sandbox {
                args: rest.to_vec(),
            },
            "test" => ParsedCommand::Test {
                args: rest.to_vec(),
            },
            other => {
                return Err(parse_error(format!(
                    "argument command: invalid choice: '{other}'"
                )));
            }
        };
        return Ok(ParsedArgs { config, command });
    }
    Err(parse_error("the following arguments are required: command"))
}

#[derive(Serialize)]
struct SelfCheckPayload {
    component: &'static str,
    role: &'static str,
    version: &'static str,
    api_version: u32,
    schema_version: u32,
    sqlite_version: String,
    maintenance_mode: &'static str,
    actions: &'static [&'static str],
    capabilities: &'static [&'static str],
}

fn self_check(as_json: bool) -> anyhow::Result<i32> {
    let payload = SelfCheckPayload {
        component: "neuboxd",
        role: "worker",
        version: VERSION,
        api_version: API_VERSION,
        schema_version: SCHEMA_VERSION,
        sqlite_version: rusqlite::version().to_string(),
        maintenance_mode: "embedded",
        actions: ACTIONS,
        capabilities: CAPABILITIES,
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("role: {}", payload.role);
        println!("version: {}", payload.version);
        println!("api_version: {}", payload.api_version);
        println!("schema_version: {}", payload.schema_version);
        println!("sqlite_version: {}", payload.sqlite_version);
        println!("maintenance: {}", payload.maintenance_mode);
        println!("capabilities: {}", payload.capabilities.join(", "));
    }
    Ok(0)
}

fn exec_forward(path: &Path, args: &[String]) -> anyhow::Result<i32> {
    match Command::new(path).args(args).status() {
        Ok(status) => {
            if let Some(code) = status.code() {
                Ok(code)
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    Ok(128 + status.signal().unwrap_or(1))
                }
                #[cfg(not(unix))]
                {
                    Ok(1)
                }
            }
        }
        Err(err) => {
            eprintln!("neubox node: 无法执行 {}: {err}", path.display());
            Ok(1)
        }
    }
}

pub fn maintenance(args: &[String]) -> anyhow::Result<i32> {
    if args.first().map(String::as_str) == Some("help") {
        print_help();
        return Ok(0);
    }
    let parsed = parse_args(args)?;
    if let ParsedCommand::Help = parsed.command {
        print_help();
        return Ok(0);
    }
    if let ParsedCommand::SelfCheck { json } = parsed.command {
        return self_check(json);
    }
    let config = load_role_environment("worker", parsed.config.as_deref())?;
    match parsed.command {
        ParsedCommand::Help | ParsedCommand::SelfCheck { .. } => unreachable!(),
        ParsedCommand::Db(command) => {
            let database = config::database_path();
            db_cli::run_database_command(&command, &database)
        }
        ParsedCommand::Setup {
            timeout,
            real_runc,
            restart_docker,
        } => {
            if timeout <= 0 {
                anyhow::bail!("pause 超时必须 >= 0；setup 超时必须 > 0");
            }
            let _ = &timeout;
            let port = env_int("NEU_BOX_PORT", 59075)?;
            let _ = port;
            let complete = setup::setup(
                timeout,
                config.as_deref(),
                real_runc.as_deref(),
                if restart_docker { Some(true) } else { None },
            )?;
            Ok(if complete { 0 } else { 2 })
        }
        ParsedCommand::Pause { timeout } => {
            if timeout < 0 {
                anyhow::bail!("pause 超时必须 >= 0；setup 超时必须 > 0");
            }
            let port = env_int("NEU_BOX_PORT", 59075)?;
            pause::pause(port, timeout, config.as_deref())?;
            Ok(0)
        }
        ParsedCommand::Resume => {
            let port = env_int("NEU_BOX_PORT", 59075)?;
            setup::resume(port)?;
            Ok(0)
        }
        ParsedCommand::Sandbox { args } => {
            let path = config::sandbox_executable_path();
            exec_forward(&path, &args)
        }
        ParsedCommand::Test { mut args } => {
            if args.first().map(String::as_str) == Some("--") {
                args.remove(0);
            }
            exec_forward(Path::new(paths::ACCEPTANCE), &args)
        }
    }
}
