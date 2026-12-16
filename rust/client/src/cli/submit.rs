use std::io::Read;

use serde::Serialize;
use serde_json::Value;

use crate::api;
use crate::dockerargs::{join_path, path_is_absolute};

use super::App;
use super::options::{
    ResourceOptions, SubmitOptions, consume_resource_option, format_timeout_seconds,
    non_negative_integer, null_default, option_value, parse_go_duration, validate_resource_options,
};
use super::output::{OutputField, format_cpu, format_devices, format_memory, nullable_string};

#[derive(Clone, Serialize, PartialEq, Eq)]
pub(crate) struct CommandMount {
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Serialize)]
struct CommandTarget<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workdir: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    env: &'a std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "is_empty_slice")]
    mounts: &'a [CommandMount],
}

#[derive(Serialize)]
struct CommandRequest<'a> {
    user_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command_argv: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    script: Option<&'a str>,
    device_num: i64,
    device_ids: Option<&'a [String]>,
    cpu: i64,
    memory: i64,
    mem_unit: &'a str,
    priority: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a CommandTarget<'a>>,
}

#[derive(Default)]
struct CommandResponse {
    task_id: String,
    queue_position: Option<QueuePosition>,
    timeout_seconds: Option<f64>,
    effective_timeout_seconds: Option<f64>,
}

#[derive(Clone, Default, serde::Deserialize)]
pub(crate) struct QueuePosition {
    #[serde(default, deserialize_with = "null_default")]
    pub priority: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub rank: i64,
}

impl<'de> serde::Deserialize<'de> for CommandResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Raw {
            #[serde(default, deserialize_with = "null_default")]
            task_id: String,
            #[serde(default)]
            queue_position: Option<QueuePosition>,
            #[serde(default)]
            timeout_seconds: Option<f64>,
            #[serde(default)]
            effective_timeout_seconds: Option<f64>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(CommandResponse {
            task_id: raw.task_id,
            queue_position: raw.queue_position,
            timeout_seconds: raw.timeout_seconds,
            effective_timeout_seconds: raw.effective_timeout_seconds,
        })
    }
}

pub(crate) fn format_queue_position(position: &Option<QueuePosition>) -> String {
    match position {
        Some(position) if position.rank > 0 => {
            format!("priority {}, rank {}", position.priority, position.rank)
        }
        _ => "none".to_string(),
    }
}

enum SubmitTargetInfo {
    Docker {
        image: String,
        mounts: Vec<CommandMount>,
    },
    Host {
        workdir: Option<String>,
    },
}

fn is_empty_slice<T>(value: &[T]) -> bool {
    value.is_empty()
}

impl<'a> App<'a> {
    pub(crate) fn run_submit(&mut self, args: &[String]) -> i32 {
        match parse_submit_options(args) {
            Ok(options) => self.submit_command(options),
            Err(error) => self.usage_error(&error),
        }
    }

    fn submit_command(&mut self, options: SubmitOptions) -> i32 {
        if options.wait && self.json_output {
            return self.usage_error("submit --wait 会连续输出日志，不支持 --json");
        }
        let mut script = String::new();
        if !options.script_path.is_empty() {
            let raw = if options.script_path == "-" {
                if let Some(mut input) = self.input.take() {
                    let mut raw = Vec::new();
                    input
                        .read_to_end(&mut raw)
                        .map(|_| raw)
                        .map_err(|error| error.to_string())
                } else {
                    let mut raw = Vec::new();
                    std::io::stdin()
                        .read_to_end(&mut raw)
                        .map(|_| raw)
                        .map_err(|error| error.to_string())
                }
            } else {
                (self.read_file)(&options.script_path)
            };
            let raw = match raw {
                Ok(raw) => raw,
                Err(error) => {
                    return self
                        .usage_error(&format!("读取脚本 {} 失败: {}", options.script_path, error));
                }
            };
            if std::str::from_utf8(&raw).is_err() || raw.contains(&0) {
                return self.usage_error("脚本必须是 UTF-8 文本，不能包含 NUL 字节");
            }
            script = String::from_utf8_lossy(&raw).to_string();
            if script.trim().is_empty() {
                return self.usage_error("脚本不能为空");
            }
        }
        let working_directory = match (self.getwd)() {
            Ok(directory) => directory,
            Err(error) => return self.usage_error(&format!("无法读取当前工作目录: {}", error)),
        };

        let device_ids = if options.resource.device_ids.is_empty() {
            None
        } else {
            Some(options.resource.device_ids.as_slice())
        };
        let timeout_value = options.timeout.map(|timeout| {
            let seconds = timeout.as_secs_f64();
            if seconds.fract() == 0.0 && seconds.abs() <= 9_007_199_254_740_991.0 {
                Value::from(seconds as i64)
            } else {
                serde_json::Number::from_f64(seconds)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
        });
        let script_value = if script.is_empty() {
            None
        } else {
            Some(script.as_str())
        };

        let (payload, target_info) = if !options.image.is_empty() {
            let mut payload_command = if options.command.is_empty() {
                None
            } else {
                Some(options.command.clone())
            };
            let mut payload_argv: Option<&[String]> = if options.command_argv.is_empty() {
                None
            } else {
                Some(options.command_argv.as_slice())
            };
            if !options.command_argv.is_empty() {
                payload_command = Some(join_command_arguments(&options.command_argv));
                payload_argv = None;
            }
            let (mounts, workdir) = match self.docker_submit_mounts(&options, &working_directory) {
                Ok(result) => result,
                Err(error) => return self.usage_error(&error),
            };
            let workdir_value = nullable_string(&workdir);
            let user_value = nullable_string(&options.container_user);
            let target = CommandTarget {
                kind: "docker",
                image: Some(options.image.as_str()),
                workdir: workdir_value.as_deref(),
                user: user_value.as_deref(),
                env: &options.environment,
                mounts: &mounts,
            };
            let payload = CommandRequest {
                user_id: &self.config.username,
                command: payload_command.as_deref(),
                command_argv: payload_argv,
                script: script_value,
                device_num: options.resource.device_num,
                device_ids,
                cpu: options.resource.cpu,
                memory: options.resource.memory,
                mem_unit: "GB",
                priority: options.priority,
                timeout: timeout_value,
                target: Some(&target),
            };
            let value = match serde_json::to_value(&payload) {
                Ok(value) => value,
                Err(error) => {
                    return self.internal_error(
                        "invalid_worker_response",
                        &format!("编码请求 JSON: {}", error),
                    );
                }
            };
            (
                value,
                SubmitTargetInfo::Docker {
                    image: options.image.clone(),
                    mounts,
                },
            )
        } else {
            let mut workdir = working_directory.clone();
            if !options.workdir.is_empty() {
                workdir = options.workdir.clone();
            }
            if !path_is_absolute(&workdir) {
                workdir = join_path(&working_directory, &workdir);
            }
            let workdir_value = nullable_string(&workdir);
            let payload_command = if options.command.is_empty() {
                None
            } else {
                Some(options.command.clone())
            };
            let payload_argv: Option<&[String]> = if options.command_argv.is_empty() {
                None
            } else {
                Some(options.command_argv.as_slice())
            };
            let target = CommandTarget {
                kind: "host",
                image: None,
                workdir: workdir_value.as_deref(),
                user: None,
                env: &options.environment,
                mounts: &[],
            };
            let payload = CommandRequest {
                user_id: &self.config.username,
                command: payload_command.as_deref(),
                command_argv: payload_argv,
                script: script_value,
                device_num: options.resource.device_num,
                device_ids,
                cpu: options.resource.cpu,
                memory: options.resource.memory,
                mem_unit: "GB",
                priority: options.priority,
                timeout: timeout_value,
                target: Some(&target),
            };
            let value = match serde_json::to_value(&payload) {
                Ok(value) => value,
                Err(error) => {
                    return self.internal_error(
                        "invalid_worker_response",
                        &format!("编码请求 JSON: {}", error),
                    );
                }
            };
            (
                value,
                SubmitTargetInfo::Host {
                    workdir: workdir_value,
                },
            )
        };

        let (status, raw) = match self.worker.request("POST", "/tasks", None, Some(&payload)) {
            Ok(result) => result,
            Err(error) => return self.request_error(&error),
        };
        if api::response_error(status, &raw).is_some() {
            return self.worker_failure(status, &raw);
        }
        let response: CommandResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        if response.task_id.is_empty() {
            return self.internal_error("invalid_worker_response", "Worker 响应缺少 task_id");
        }
        if self.json_output {
            let _ = self.print_json(&raw);
            return 0;
        }
        let mut fields = vec![
            OutputField::new("result", "submitted"),
            OutputField::new("task", &response.task_id),
        ];
        if response.queue_position.is_some() {
            fields.push(OutputField::new(
                "position",
                &format_queue_position(&response.queue_position),
            ));
        }
        if let Some(timeout) = response.timeout_seconds {
            fields.push(OutputField::new(
                "timeout",
                &format_timeout_seconds(timeout),
            ));
        }
        if let Some(effective) = response.effective_timeout_seconds
            && (response.timeout_seconds.is_none()
                || effective != response.timeout_seconds.unwrap())
        {
            fields.push(OutputField::new(
                "effective_timeout",
                &format_timeout_seconds(effective),
            ));
        }
        let mut device_text = format_devices(&options.resource.device_ids);
        if options.resource.device_ids.is_empty() && options.resource.device_num > 0 {
            device_text = format!("requested {}", options.resource.device_num);
        }
        let memory_text = if options.resource.memory > 0 {
            format!("{}G", options.resource.memory)
        } else {
            "0".to_string()
        };
        fields.push(OutputField::new("devices", &device_text));
        fields.push(OutputField::new("cpu", &format_cpu(options.resource.cpu)));
        fields.push(OutputField::new("memory", &format_memory(&memory_text)));
        match &target_info {
            SubmitTargetInfo::Docker { image, mounts } => {
                fields.push(OutputField::new("image", image));
                for mount in mounts {
                    let mode = if mount.read_only {
                        "read-only"
                    } else {
                        "writable"
                    };
                    fields.push(OutputField::new(
                        "mount",
                        &format!("{} → {} ({})", mount.source, mount.target, mode),
                    ));
                }
            }
            SubmitTargetInfo::Host { workdir } => {
                if let Some(workdir) = workdir {
                    fields.push(OutputField::new("workdir", workdir));
                }
            }
        }
        if !options.script_path.is_empty() {
            fields.push(OutputField::new("script", &options.script_path));
        } else if !options.command_argv.is_empty() {
            fields.push(OutputField::new(
                "command",
                &join_command_arguments(&options.command_argv),
            ));
        } else {
            fields.push(OutputField::new("command", &options.command));
        }
        self.print_fields(&fields);
        if options.wait {
            return self.run_wait(&[response.task_id]);
        }
        0
    }

    fn docker_submit_mounts(
        &mut self,
        options: &SubmitOptions,
        cwd: &str,
    ) -> Result<(Vec<CommandMount>, String), String> {
        let mut mounts = Vec::with_capacity(options.mounts.len() + 2);
        let mut workdir = options.workdir.clone();
        if options.project {
            mounts.push(CommandMount {
                source: cwd.to_string(),
                target: "/workspace".to_string(),
                read_only: false,
            });
            if workdir.is_empty() {
                workdir = "/workspace".to_string();
            }
        }
        for spec in &options.mounts {
            let parts: Vec<&str> = spec.split(':').collect();
            if parts.len() < 2 || parts.len() > 3 || !parts[1].starts_with('/') {
                return Err(format!(
                    "--mount 格式为 宿主路径:容器绝对路径[:ro|rw]: {}",
                    super::output::go_quote(spec)
                ));
            }
            let mode = if parts.len() == 3 { parts[2] } else { "ro" };
            if mode != "ro" && mode != "rw" {
                return Err(format!(
                    "--mount 只接受 ro 或 rw: {}",
                    super::output::go_quote(spec)
                ));
            }
            let source = absolute_mount_source(parts[0], cwd)?;
            mounts.push(CommandMount {
                source,
                target: parts[1].to_string(),
                read_only: mode == "ro",
            });
        }
        if !options.output.is_empty() {
            let parts: Vec<&str> = options.output.split(':').collect();
            if parts.len() > 2 || parts[0].is_empty() {
                return Err("--output 格式为 宿主目录[:容器绝对目录]".to_string());
            }
            let mut target = "/outputs".to_string();
            if parts.len() == 2 {
                target = parts[1].to_string();
            }
            if !target.starts_with('/') {
                return Err("--output 容器目录必须是绝对路径".to_string());
            }
            let source = absolute_output_source(parts[0], cwd);
            use std::os::unix::fs::DirBuilderExt;
            if let Err(error) = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(&source)
            {
                return Err(format!("创建输出目录 {} 失败: {}", source, error));
            }
            mounts.push(CommandMount {
                source,
                target,
                read_only: false,
            });
        }
        Ok((mounts, workdir))
    }
}

fn absolute_mount_source(source: &str, cwd: &str) -> Result<String, String> {
    if source.trim().is_empty() {
        return Err("挂载源路径不能为空".to_string());
    }
    let absolute = if path_is_absolute(source) {
        crate::dockerargs::clean_path(source)
    } else {
        join_path(cwd, source)
    };
    if let Err(error) = std::fs::metadata(&absolute) {
        return Err(format!("挂载源 {} 不可访问: {}", absolute, error));
    }
    Ok(absolute)
}

fn absolute_output_source(source: &str, cwd: &str) -> String {
    if path_is_absolute(source) {
        crate::dockerargs::clean_path(source)
    } else {
        join_path(cwd, source)
    }
}

fn parse_submit_options(args: &[String]) -> Result<SubmitOptions, String> {
    let mut options = SubmitOptions {
        resource: ResourceOptions::default(),
        priority: 0,
        timeout: None,
        timeout_set: false,
        wait: false,
        command: String::new(),
        command_set: false,
        command_argv: Vec::new(),
        script_path: String::new(),
        image: String::new(),
        workdir: String::new(),
        container_user: String::new(),
        environment: std::collections::BTreeMap::new(),
        mounts: Vec::new(),
        project: false,
        output: String::new(),
    };
    let mut index = 0usize;
    while index < args.len() {
        let argument = args[index].clone();
        if argument == "--" {
            if options.command_set || !options.script_path.is_empty() {
                return Err("submit 只能指定一个命令".to_string());
            }
            if index + 1 >= args.len() || args[index + 1].is_empty() {
                return Err("submit 缺少命令；请在 -- 后指定命令".to_string());
            }
            options.command_argv = args[index + 1..].to_vec();
            break;
        }
        if consume_resource_option(args, &mut index, &mut options.resource)? {
            index += 1;
            continue;
        }
        match argument.as_str() {
            "--command" => {
                if options.command_set || !options.script_path.is_empty() {
                    return Err("submit 只能指定一个命令".to_string());
                }
                let raw = option_value(args, &mut index)?;
                options.command = raw.trim().to_string();
                options.command_set = true;
            }
            "--script" => {
                if options.command_set || !options.script_path.is_empty() {
                    return Err("submit 只能指定一个命令".to_string());
                }
                let raw = option_value(args, &mut index)?;
                if raw.trim().is_empty() {
                    return Err("--script 需要文件路径或 -（标准输入）".to_string());
                }
                options.script_path = raw;
            }
            "--container" => {
                return Err("submit 不支持 --container。新容器请在 -- 后运行 neubox docker run；已有的停止容器请在脚本中使用 neubox docker start".to_string());
            }
            "--image" => {
                let raw = option_value(args, &mut index)?;
                options.image = raw.trim().to_string();
                if options.image.is_empty() {
                    return Err("--image 不能为空".to_string());
                }
            }
            "--priority" => {
                let raw = option_value(args, &mut index)?;
                options.priority = non_negative_integer("--priority", &raw)?;
            }
            "--timeout" => {
                let raw = option_value(args, &mut index)?;
                match parse_go_duration(&raw) {
                    Ok(value) if value > 0 => {
                        options.timeout = Some(std::time::Duration::from_nanos(value as u64));
                        options.timeout_set = true;
                    }
                    _ => {
                        return Err(format!(
                            "--timeout 必须是正 duration，例如 30m 或 90s: {}",
                            super::output::go_quote(&raw)
                        ));
                    }
                }
            }
            "--wait" => options.wait = true,
            "--workdir" => {
                options.workdir = option_value(args, &mut index)?;
            }
            "--container-user" => {
                options.container_user = option_value(args, &mut index)?;
            }
            "--mount" => {
                options.mounts.push(option_value(args, &mut index)?);
            }
            "--project" => options.project = true,
            "--output" => {
                options.output = option_value(args, &mut index)?;
            }
            "--env" => {
                let raw = option_value(args, &mut index)?;
                let (key, value) = match raw.split_once('=') {
                    Some((key, value)) => (key.to_string(), value.to_string()),
                    None => {
                        let key = raw.clone();
                        match std::env::var(&key) {
                            Ok(value) => (key, value),
                            Err(_) => {
                                return Err(format!("本地环境变量 {} 不存在", key));
                            }
                        }
                    }
                };
                if key.trim().is_empty() {
                    return Err(format!("--env 必须是 KEY 或 KEY=VALUE: {}", raw));
                }
                options.environment.insert(key, value);
            }
            _ => {
                if argument.starts_with('-') {
                    return Err(format!("未知 submit 选项: {}", argument));
                }
                return Err(format!(
                    "无法识别 submit 参数 {}；命令必须放在 -- 后",
                    super::output::go_quote(&argument)
                ));
            }
        }
        index += 1;
    }

    if options.script_path.is_empty()
        && options.command_argv.is_empty()
        && options.command.trim().is_empty()
    {
        return Err("submit 缺少命令；请在 -- 后指定命令，或使用 --script FILE|-".to_string());
    }
    if options.image.is_empty()
        && (!options.container_user.is_empty()
            || !options.mounts.is_empty()
            || options.project
            || !options.output.is_empty())
    {
        return Err("--container-user/--mount/--project/--output 必须配合 --image".to_string());
    }
    if !options.image.is_empty() && !options.script_path.is_empty() {
        return Err(
            "--script 仅用于宿主机任务；容器任务请在脚本中使用 neubox docker run".to_string(),
        );
    }
    validate_resource_options(&mut options.resource)?;
    Ok(options)
}

pub(crate) fn join_command_arguments(arguments: &[String]) -> String {
    let quoted: Vec<String> = arguments
        .iter()
        .map(|argument| quote_command_argument(argument))
        .collect();
    quoted.join(" ")
}

fn quote_command_argument(argument: &str) -> String {
    if argument.is_empty() {
        return "''".to_string();
    }
    let safe = argument
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character));
    if safe {
        return argument.to_string();
    }
    format!("'{}'", argument.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_command_arguments_like_go() {
        assert_eq!(quote_command_argument(""), "''");
        assert_eq!(quote_command_argument("simple_1.2-3"), "simple_1.2-3");
        assert_eq!(quote_command_argument("a b"), "'a b'");
        assert_eq!(quote_command_argument("it's"), "'it'\"'\"'s'");
    }
}
