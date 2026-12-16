mod cancel;
mod check;
mod devices;
mod docker;
mod docker_lifecycle;
mod errors;
mod exec;
mod help;
mod node;
mod options;
mod output;
mod retired;
mod sandbox;
mod submit;
mod task_health;
mod tasks;
mod wait;

#[cfg(test)]
mod tests;

use std::io::{Read, Write};

use crate::api;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_WORKER_URL: &str = "http://127.0.0.1:59075";

#[derive(Clone)]
pub(crate) struct Config {
    pub worker_url: String,
    pub username: String,
}

pub trait StartedCommand: Send + Sync {
    fn wait(&self) -> Result<i32, String>;
    fn kill(&self) -> Result<(), String>;
}

pub(crate) type LookPathFn = Box<dyn FnMut(&str) -> Result<String, String>>;
pub(crate) type ExecFn = Box<dyn FnMut(&str, &[String], &[String]) -> Result<(), String>>;
pub(crate) type OutputFn = Box<dyn FnMut(&str, &[String]) -> Result<Vec<u8>, String>>;
pub(crate) type RunFn = Box<dyn FnMut(&str, &[String], &[String]) -> Result<i32, String>>;
pub(crate) type StartFn =
    Box<dyn FnMut(&str, &[String], &[String]) -> Result<Box<dyn StartedCommand>, String>>;
pub(crate) type GetenvFn = Box<dyn FnMut(&str) -> String>;
pub(crate) type ReadFileFn = Box<dyn FnMut(&str) -> Result<Vec<u8>, String>>;

pub(crate) struct App<'a> {
    pub config: Config,
    pub input: Option<Box<dyn Read>>,
    pub out: Box<dyn Write + 'a>,
    pub err_out: Box<dyn Write + 'a>,
    pub json_output: bool,
    pub worker: api::Client,
    pub get_pid: Box<dyn FnMut() -> i64>,
    #[allow(dead_code)]
    pub get_ppid: Box<dyn FnMut() -> i64>,
    pub get_euid: Box<dyn FnMut() -> i64>,
    pub getenv: Option<GetenvFn>,
    pub getwd: Box<dyn FnMut() -> Result<String, String>>,
    pub environ: Option<Box<dyn FnMut() -> Vec<String>>>,
    pub inside_container: Box<dyn FnMut() -> bool>,
    pub read_file: ReadFileFn,
    pub look_path: LookPathFn,
    pub exec_fn: ExecFn,
    pub output_fn: OutputFn,
    pub probe_fn: Option<OutputFn>,
    pub run_fn: RunFn,
    pub start_fn: StartFn,
    pub node: Option<node::NodeConfig>,
    pub node_worker_client: Option<api::Client>,
    pub stdout_is_terminal: bool,
}

pub fn run<'a>(args: &[String], out: &'a mut dyn Write, err_out: &'a mut dyn Write) -> i32 {
    let config = config_from_environment();
    let mut application = App::new_with_writers(
        config,
        Box::new(OwnedWriter(out)),
        Box::new(OwnedWriter(err_out)),
    );
    application.stdout_is_terminal = is_terminal_stdout();
    application.run(args)
}

struct OwnedWriter<'a>(&'a mut dyn Write);

impl Write for OwnedWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn is_terminal_stdout() -> bool {
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

impl<'a> App<'a> {
    fn new_with_writers(
        config: Config,
        out: Box<dyn Write + 'a>,
        err_out: Box<dyn Write + 'a>,
    ) -> Self {
        let worker = api::Client::new(&config.worker_url);

        Self {
            config,
            input: None,
            out,
            err_out,
            json_output: false,
            worker,
            get_pid: Box::new(|| std::process::id() as i64),
            get_ppid: Box::new(|| unsafe { libc::getppid() as i64 }),
            get_euid: Box::new(|| unsafe { libc::geteuid() as i64 }),
            getenv: None,
            getwd: Box::new(|| {
                std::env::current_dir()
                    .map(|path| path.to_string_lossy().to_string())
                    .map_err(|error| error.to_string())
            }),
            environ: Some(Box::new(exec::default_environ)),
            inside_container: Box::new(running_inside_container),
            read_file: Box::new(|path| std::fs::read(path).map_err(|error| error.to_string())),
            look_path: Box::new(exec::default_look_path),
            exec_fn: Box::new(exec::default_exec),
            output_fn: Box::new(exec::default_output),
            probe_fn: Some(Box::new(exec::default_probe)),
            run_fn: Box::new(exec::default_run),
            start_fn: Box::new(exec::default_start),
            node: None,
            node_worker_client: None,
            stdout_is_terminal: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests(
        server_url: &str,
        out: Box<dyn Write + 'a>,
        err_out: Box<dyn Write + 'a>,
    ) -> Self {
        let config = Config {
            worker_url: server_url.to_string(),
            username: "yuxd".to_string(),
        };
        let worker = api::Client::new(server_url);
        Self {
            config,
            input: None,
            out,
            err_out,
            json_output: false,
            worker,
            get_pid: Box::new(|| 222),
            get_ppid: Box::new(|| 111),
            get_euid: Box::new(|| 0),
            getenv: None,
            getwd: Box::new(|| Ok("/home/yuxd/project".to_string())),
            environ: None,
            inside_container: Box::new(|| false),
            read_file: Box::new(|path| std::fs::read(path).map_err(|error| error.to_string())),
            look_path: Box::new(|_| Ok("/usr/bin/docker".to_string())),
            exec_fn: Box::new(|_, _, _| Ok(())),
            output_fn: Box::new(|_, _| Err("测试不该调用 docker inspect".to_string())),
            probe_fn: None,
            run_fn: Box::new(|_, _, _| Err("测试不该直接跑 docker start".to_string())),
            start_fn: Box::new(|_, _, _| Err("测试不该直接启动 docker start -a".to_string())),
            node: None,
            node_worker_client: None,
            stdout_is_terminal: false,
        }
    }

    pub(crate) fn run(&mut self, raw_args: &[String]) -> i32 {
        let (args, json_output) = extract_json_option(raw_args);
        self.json_output = json_output;
        if args.is_empty() {
            self.print_help();
            return 0;
        }
        if args.len() == 2 && (args[1] == "-h" || args[1] == "--help") {
            if args[0] == "node" || args[0] == "n" {
                self.print_node_help();
                return 0;
            }
            self.print_help();
            return 0;
        }
        if args.len() > 2 && (args[1] == "-h" || args[1] == "--help") {
            self.print_help();
            return 0;
        }

        match args[0].as_str() {
            "help" | "-h" | "--help" => {
                if args.len() == 2 && args[1] == "docker" {
                    self.print_help();
                    return 0;
                }
                if args.len() == 3 && args[1] == "docker" && args[2] == "verbose" {
                    self.print_verbose_help();
                    return 0;
                }
                if args.len() == 2 && args[1] == "verbose" {
                    self.print_verbose_help();
                    return 0;
                }
                if args.len() == 2 && args[1] == "node" {
                    self.print_node_help();
                    return 0;
                }
                if args.len() != 1 {
                    return self.usage_error("用法: neubox help [verbose]");
                }
                self.print_help();
                0
            }
            "version" | "-v" | "--version" => {
                if self.json_output {
                    let value = serde_json::json!({
                        "version": VERSION,
                        "api_version": check::REQUIRED_API_VERSION,
                        "capabilities": check::CLIENT_CAPABILITIES,
                    });
                    let _ = self.print_json_value(&value);
                } else {
                    self.print_fields(&[output::OutputField::new("version", VERSION)]);
                }
                0
            }
            "acquire" | "a" | "shell" | "join" | "j" => self.run_retired_terminal_command(&args[0]),
            "submit" | "sub" => self.run_submit(&args[1..]),
            "release" | "r" => self.run_retired_terminal_command(&args[0]),
            "list" | "ls" => self.run_list(&args[1..]),
            "status" | "st" => self.run_retired_terminal_command(&args[0]),
            "devices" | "dv" => self.run_devices(&args[1..]),
            "check" | "ck" => self.run_check(&args[1..]),
            "node" => self.run_node(&args[1..]),
            "docker" | "dk" => self.run_docker(&args[1..]),
            "cancel" | "c" => self.run_cancel(&args[1..]),
            "tasks" | "t" => self.run_tasks(&args[1..]),
            "result" | "res" | "log" | "l" => self.run_result(&args[1..]),
            "wait" | "w" => self.run_wait(&args[1..]),
            _ => {
                if self.json_output {
                    self.print_error("unknown_command", &format!("未知命令: {}", args[0]));
                } else {
                    output::print_fields_to(
                        &mut self.err_out,
                        &[
                            output::OutputField::new("error", &format!("未知命令: {}", args[0])),
                            output::OutputField::new("hint", "neubox help"),
                        ],
                    );
                }
                2
            }
        }
    }

    pub(crate) fn lookup_env(&mut self, name: &str) -> String {
        if let Some(getenv) = self.getenv.as_mut() {
            return getenv(name);
        }
        std::env::var(name).unwrap_or_default()
    }

    pub(crate) fn docker_environment(&self) -> Vec<String> {
        exec::default_environ()
    }
}

fn config_from_environment() -> Config {
    let uid = unsafe { libc::getuid() };
    let mut worker_url = std::env::var("NEU_BOX_URL")
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    if worker_url.is_empty() {
        worker_url = DEFAULT_WORKER_URL.to_string();
    }
    Config {
        worker_url,
        username: current_username(uid),
    }
}

fn current_username(uid: u32) -> String {
    for name in ["NEU_BOX_USER", "USER", "LOGNAME"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    unsafe {
        let passwd = libc::getpwuid(uid);
        if !passwd.is_null() {
            let name = (*passwd).pw_name;
            if !name.is_null()
                && let Ok(value) = std::ffi::CStr::from_ptr(name).to_str()
            {
                let value = value.trim();
                if !value.is_empty() {
                    return value.to_string();
                }
            }
        }
    }
    uid.to_string()
}

fn running_inside_container() -> bool {
    for path in ["/.dockerenv", "/run/.containerenv"] {
        if std::fs::metadata(path).is_ok() {
            return true;
        }
    }
    false
}

fn extract_json_option(args: &[String]) -> (Vec<String>, bool) {
    if args.first().map(|value| value == "--json").unwrap_or(false) {
        return (args[1..].to_vec(), true);
    }
    if args.len() > 1 && args[1] == "--json" {
        let mut filtered = Vec::with_capacity(args.len() - 1);
        filtered.push(args[0].clone());
        filtered.extend_from_slice(&args[2..]);
        return (filtered, true);
    }
    (args.to_vec(), false)
}
