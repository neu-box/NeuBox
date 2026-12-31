use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsString, c_char};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process;

mod bpf;
mod cgroup;
mod constants;
mod error;
mod ffi;
mod fsutil;
mod libbpf;
mod maps;
mod pinned;
mod policy;
mod reservation;
mod state;
mod sys;
#[cfg(test)]
mod tests;

use crate::cgroup::{
    cgroup_exists, cgroup_id, cgroup_names, create_cgroup, destroy_cgroup, join_cgroup,
    mount_namespace_of, show_cgroup_processes, show_cgroup_status, validate_sandbox_name,
};
use crate::constants::K_CGROUP_ROOT;
use crate::error::{SandboxError, errno_now, system_from_errno};
use crate::fsutil::cstring_str;
use crate::maps::{
    dump_bpf_maps, register_container_owner, release_all_devices, reserve_devices,
    unregister_container_owner,
};
use crate::policy::{
    BpfPolicy, DeviceId, normalize_bpf_policy, parse_decimal_u64, parse_managed_majors,
    parse_protected_devices, parse_shared_devices,
};
use crate::state::{
    ProcessLock, read_state_cgroup_id, remove_all_state, remove_state, state_exists, state_names,
    write_state_cgroup_id,
};

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Protection,
    Load,
    Create,
    Join,
    BindContainer,
    UnbindContainer,
    Status,
    Destroy,
    List,
    Cleanup,
    Unknown,
}

fn command_kind(command: &str) -> Command {
    match command {
        "protection" => Command::Protection,
        "load" => Command::Load,
        "create" => Command::Create,
        "join" => Command::Join,
        "bind-container" => Command::BindContainer,
        "unbind-container" => Command::UnbindContainer,
        "status" => Command::Status,
        "destroy" => Command::Destroy,
        "list" => Command::List,
        "cleanup" => Command::Cleanup,
        _ => Command::Unknown,
    }
}

fn parse_cli_unsigned(text: &str, description: &str) -> Result<u64, SandboxError> {
    if text.is_empty() {
        return Err(SandboxError::invalid_argument(format!(
            "{description}不能为空"
        )));
    }
    parse_decimal_u64(text)
        .ok_or_else(|| SandboxError::invalid_argument(format!("非法{description}: {text}")))
}

fn parse_memory(text: &str) -> Result<u64, SandboxError> {
    if text == "0" {
        return Ok(0);
    }
    if text.is_empty() {
        return Err(SandboxError::invalid_argument("内存限制不能为空"));
    }

    let suffix = text.as_bytes()[text.len() - 1];
    let (multiplier, number_text) = match suffix {
        b'K' | b'k' => (1024_u64, &text[..text.len() - 1]),
        b'M' | b'm' => (1024_u64 * 1024, &text[..text.len() - 1]),
        b'G' | b'g' => (1024_u64 * 1024 * 1024, &text[..text.len() - 1]),
        _ => {
            return Err(SandboxError::invalid_argument(
                "无法识别的内存单位（支持 K/M/G，0 表示不限）",
            ));
        }
    };
    let number = parse_cli_unsigned(number_text, "内存限制")?;
    if number > u64::MAX / multiplier {
        return Err(SandboxError::invalid_argument("内存限制溢出"));
    }
    Ok(number * multiplier)
}

fn parse_device(text: &str) -> Result<DeviceId, SandboxError> {
    let Some(colon) = text.find(':') else {
        return Err(SandboxError::invalid_argument(format!(
            "非法设备号（需要 major:minor）: {text}"
        )));
    };
    let major_text = &text[..colon];
    let minor_text = &text[colon + 1..];
    let major = parse_cli_unsigned(major_text, "设备 major")?;
    if major > u64::from(u32::MAX) {
        return Err(SandboxError::invalid_argument(
            "设备 major 超出 uint32 范围",
        ));
    }
    let minor = parse_cli_unsigned(minor_text, "设备 minor")?;
    if minor > u64::from(u32::MAX) {
        return Err(SandboxError::invalid_argument(
            "设备 minor 超出 uint32 范围",
        ));
    }
    Ok(DeviceId {
        major: major as u32,
        minor: minor as u32,
    })
}

fn print_usage(output: &mut dyn Write, executable: &str) {
    let mut text = String::new();
    text.push_str("cgroup 版本: v2\n\n用法: ");
    text.push_str(executable);
    text.push_str(
        " [--bpf-object PATH] [--managed-majors LIST] [--shared-devices LIST] [--protected-devices LIST] [--device-major MAJOR] {load|create|join|bind-container|unbind-container|status|destroy|list|cleanup} [参数]\n\n",
    );
    text.push_str("  -h, --help\n");
    text.push_str("  --bpf-object PATH\n");
    text.push_str(
        "  --managed-majors LIST  受管设备 major 清单（逗号分隔，可为空 = 无受管设备）\n",
    );
    text.push_str("  --shared-devices LIST  精确共享设备清单（major:minor，逗号分隔，可为空）\n");
    text.push_str(
        "  --protected-devices LIST  长期保护设备清单（major:minor，逗号分隔，可为空）\n",
    );
    text.push_str("  --device-major MAJOR   单个受管 major（与 --managed-majors 取并集）\n");
    text.push_str("  load\n");
    text.push_str("  create <name> <cpu> <mem> [major:minor ...]\n");
    text.push_str("          cpu    = CPU 核数 (0=不限)\n");
    text.push_str("          mem    = 内存 (512M / 2G / 0=不限)\n");
    text.push_str("          device = 设备号 (major:minor)\n");
    text.push_str("  join <name> <PID>\n");
    text.push_str("  bind-container <name> <mnt-ns>\n");
    text.push_str("         把一个容器的 mount namespace 登记到该 sandbox 的授权上\n");
    text.push_str("         （inum 由调用方 open+fstat 得到，它同时持有那个 fd 当 pin）\n");
    text.push_str("  unbind-container <mnt-ns>\n");
    text.push_str("         删除一条容器登记（容器退出时；destroy 也会一并清理）\n");
    text.push_str("  status <name>\n");
    text.push_str("  destroy <name>\n");
    text.push_str("  list\n");
    text.push_str("  cleanup\n");
    let _ = output.write_all(text.as_bytes());
}

fn executable_path() -> Result<PathBuf, SandboxError> {
    let path = cstring_str("/proc/self/exe")?;
    let mut buffer = [0_u8; 4096];
    let length = unsafe {
        sys::readlink(
            path.as_ptr(),
            buffer.as_mut_ptr().cast::<c_char>(),
            buffer.len() - 1,
        )
    };
    if length < 0 {
        let errno = errno_now();
        return Err(system_from_errno(errno, "读取 /proc/self/exe"));
    }
    let length = length as usize;
    Ok(PathBuf::from(OsString::from_vec(buffer[..length].to_vec())))
}

fn find_bpf_object(explicit: Option<&Path>) -> Result<PathBuf, SandboxError> {
    if let Some(path) = explicit {
        if path.is_absolute() {
            return Ok(path.to_path_buf());
        }
        let current =
            env::current_dir().map_err(|error| SandboxError::from_io("读取当前工作目录", error))?;
        return Ok(current.join(path));
    }
    let executable = executable_path()?;
    let parent = executable.parent().unwrap_or_else(|| Path::new(""));
    Ok(parent.join("device_block.o"))
}

fn require_privilege() -> Result<(), SandboxError> {
    let root_processes = Path::new(K_CGROUP_ROOT).join("cgroup.procs");
    let path = cstring_str(&root_processes.to_string_lossy())?;
    if unsafe { sys::geteuid() } != 0 && unsafe { sys::access(path.as_ptr(), libc::W_OK) } != 0 {
        return Err(SandboxError::runtime("需要 root 或等效 cgroup/BPF 权限"));
    }
    Ok(())
}

fn destroy_one(name: &str) -> Result<(), SandboxError> {
    validate_sandbox_name(name)?;
    let has_state = state_exists(name)?;
    let has_live_cgroup = cgroup_exists(name)?;

    let mut stored_owner: Option<u64> = None;
    let mut state_error = String::new();
    if has_state {
        match read_state_cgroup_id(name) {
            Ok(owner) => stored_owner = Some(owner),
            Err(error) => state_error = error.to_string(),
        }
    }
    if has_state && stored_owner.is_none() {
        return Err(SandboxError::runtime(format!(
            "sandbox 状态损坏，无法确认 BPF map 已清理: {state_error}"
        )));
    }

    if !has_live_cgroup {
        if let Some(owner) = stored_owner {
            release_all_devices(owner)?;
            remove_state(name)?;
        }
        return Ok(());
    }

    let live_owner = cgroup_id(name)?;
    if let Some(owner) = stored_owner
        && owner != live_owner
    {
        release_all_devices(owner)?;
    }

    write_state_cgroup_id(name, live_owner)?;
    destroy_cgroup(name)?;
    release_all_devices(live_owner)?;
    remove_state(name)?;
    Ok(())
}

struct ParsedCli {
    executable: String,
    bpf_object: Option<PathBuf>,
    policy: Option<BpfPolicy>,
    arguments: Vec<String>,
}

fn parse_cli<I>(arguments: I) -> Result<ParsedCli, SandboxError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut arguments = arguments.into_iter();
    let executable = arguments
        .next()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let raw: Vec<OsString> = arguments.collect();

    let mut bpf_object: Option<PathBuf> = None;
    let mut managed_majors: Option<Vec<u32>> = None;
    let mut shared_devices: Option<Vec<DeviceId>> = None;
    let mut protected_devices: Option<Vec<DeviceId>> = None;
    let mut device_major: Option<u32> = None;

    let mut index = 0_usize;
    while index < raw.len() {
        let option = raw[index].as_bytes();
        if option == b"--bpf-object" {
            if index + 1 >= raw.len() {
                return Err(SandboxError::invalid_argument("--bpf-object 缺少路径"));
            }
            bpf_object = Some(PathBuf::from(&raw[index + 1]));
            index += 2;
            continue;
        }
        if option == b"--device-major" {
            if index + 1 >= raw.len() {
                return Err(SandboxError::invalid_argument("--device-major 缺少值"));
            }
            let value_text = raw[index + 1].to_string_lossy();
            let value = parse_cli_unsigned(&value_text, "设备 major")?;
            if value > u64::from(u32::MAX) {
                return Err(SandboxError::invalid_argument(
                    "设备 major 超出 uint32 范围",
                ));
            }
            device_major = Some(value as u32);
            index += 2;
            continue;
        }
        if option == b"--managed-majors" {
            if index + 1 >= raw.len() {
                return Err(SandboxError::invalid_argument(
                    "--managed-majors 缺少值（显式空清单请传空串）",
                ));
            }
            managed_majors = Some(parse_managed_majors(&raw[index + 1].to_string_lossy())?);
            index += 2;
            continue;
        }
        if option == b"--shared-devices" {
            if index + 1 >= raw.len() {
                return Err(SandboxError::invalid_argument(
                    "--shared-devices 缺少值（显式空清单请传空串）",
                ));
            }
            shared_devices = Some(parse_shared_devices(&raw[index + 1].to_string_lossy())?);
            index += 2;
            continue;
        }
        if option == b"--protected-devices" {
            if index + 1 >= raw.len() {
                return Err(SandboxError::invalid_argument(
                    "--protected-devices 缺少值（显式空清单请传空串）",
                ));
            }
            protected_devices = Some(parse_protected_devices(&raw[index + 1].to_string_lossy())?);
            index += 2;
            continue;
        }
        break;
    }

    let mut policy = None;
    if managed_majors.is_some() || device_major.is_some() || protected_devices.is_some() {
        let mut values = BpfPolicy {
            managed_majors: managed_majors.unwrap_or_default(),
            shared_devices: shared_devices.unwrap_or_default(),
            protected_devices: protected_devices.unwrap_or_default(),
        };
        if let Some(major) = device_major
            && major != 0
        {
            values.managed_majors.push(major);
        }
        policy = Some(normalize_bpf_policy(&values)?);
    } else if shared_devices.is_some() {
        return Err(SandboxError::invalid_argument(
            "--shared-devices 需要同时给出 --managed-majors（或 --device-major）",
        ));
    }

    let arguments: Vec<String> = raw[index..]
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    Ok(ParsedCli {
        executable,
        bpf_object,
        policy,
        arguments,
    })
}

fn dispatch(
    arguments: &[String],
    bpf_object: Option<&Path>,
    explicit_policy: Option<&BpfPolicy>,
    executable: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32, SandboxError> {
    if arguments.is_empty() {
        print_usage(stderr, executable);
        return Ok(2);
    }

    let command = arguments[0].as_str();
    if command == "--help" || command == "-h" {
        if arguments.len() != 1 {
            return Err(SandboxError::invalid_argument("help 不接受参数"));
        }
        print_usage(stdout, executable);
        return Ok(0);
    }

    require_privilege()?;
    let _lock = ProcessLock::acquire()?;
    let object_path = find_bpf_object(bpf_object)?;

    let policy = || -> Result<&BpfPolicy, SandboxError> {
        explicit_policy.ok_or_else(|| {
            SandboxError::invalid_argument("load/create 需要 --managed-majors（或 --device-major）")
        })
    };

    match command_kind(command) {
        Command::List => {
            if arguments.len() != 1 {
                return Err(SandboxError::invalid_argument("list 不接受参数"));
            }
            crate::bpf::validate_bpf_list_ready(&object_path)?;
            let mut names = BTreeSet::new();
            for name in cgroup_names()? {
                names.insert(name);
            }
            for name in state_names()? {
                names.insert(name);
            }
            if names.is_empty() {
                let _ = writeln!(stdout, "(无)");
            } else {
                for name in names {
                    let _ = writeln!(stdout, "{name}");
                }
            }
            Ok(0)
        }
        Command::Status => {
            if arguments.len() != 2 {
                return Err(SandboxError::invalid_argument("用法: status <name>"));
            }
            crate::bpf::validate_bpf_status_ready(&object_path)?;
            show_cgroup_status(&arguments[1], stdout)?;
            let _ = writeln!(stdout, "--- 设备预留 ---");
            dump_bpf_maps(stdout)?;
            let _ = writeln!(stdout, "\n--- 进程列表 ---");
            show_cgroup_processes(&arguments[1], stdout)?;
            Ok(0)
        }
        Command::Protection => {
            // ProcessLock serializes this comparison and the single-key update with create/destroy.
            crate::bpf::validate_bpf_status_ready(&object_path)?;
            if arguments.len() == 1 {
                for device in maps::pinned_protected_devices()? {
                    writeln!(stdout, "{}:{}", device.major, device.minor)
                        .map_err(|_| SandboxError::runtime("无法输出保护卡"))?;
                }
                return Ok(0);
            }
            let [_, op, id] = arguments else {
                return Err(SandboxError::invalid_argument(
                    "protection [add|remove major:minor]",
                ));
            };
            let device = &parse_device(id)?;
            let previous = policy()?;
            let mut next = previous.clone();
            match op.as_str() {
                "add" if !previous.protected_devices.contains(device) => {
                    next.protected_devices.push(*device)
                }
                "remove" if previous.protected_devices.contains(device) => {
                    next.protected_devices.retain(|d| d != device)
                }
                _ => return Err(SandboxError::invalid_argument("保护卡变更无效")),
            }
            let next = normalize_bpf_policy(&next)?;
            crate::bpf::ensure_bpf_ready(&object_path, previous)?;
            maps::update_protection(device, op == "add")?;
            maps::validate_pinned_protected_devices(&next)?;
            Ok(0)
        }
        Command::Load => {
            if arguments.len() != 1 {
                return Err(SandboxError::invalid_argument("load 不接受参数"));
            }
            crate::bpf::ensure_bpf_ready(&object_path, policy()?)?;
            let _ = writeln!(stdout, "BPF 程序已加载并挂载");
            Ok(0)
        }
        Command::Create => {
            if arguments.len() < 4 {
                return Err(SandboxError::invalid_argument(
                    "用法: create <name> <cpu> <mem> [major:minor ...]",
                ));
            }
            let name = arguments[1].as_str();
            validate_sandbox_name(name)?;
            let cpu = parse_cli_unsigned(&arguments[2], "CPU 数量")?;
            let memory = parse_memory(&arguments[3])?;
            let mut devices = Vec::new();
            for argument in &arguments[4..] {
                devices.push(parse_device(argument)?);
            }

            if state_exists(name)? {
                return Err(SandboxError::runtime(format!(
                    "sandbox 存在待清理状态，请先执行 destroy: {name}"
                )));
            }

            crate::bpf::ensure_bpf_ready(&object_path, policy()?)?;
            let owner = create_cgroup(name, cpu, memory)?;
            let creation = (|| -> Result<(), SandboxError> {
                write_state_cgroup_id(name, owner)?;
                reserve_devices(owner, &devices)?;
                Ok(())
            })();
            if let Err(create_error) = creation {
                match destroy_one(name) {
                    Ok(()) => return Err(create_error),
                    Err(rollback_error) => {
                        return Err(SandboxError::runtime(format!(
                            "create 失败且回滚不完整；已保留状态供 destroy 重试。 原因: {create_error}; 回滚: {rollback_error}"
                        )));
                    }
                }
            }
            let _ = writeln!(stdout, "sandbox '{name}' 已创建");
            Ok(0)
        }
        Command::Join => {
            if arguments.len() != 3 {
                return Err(SandboxError::invalid_argument("用法: join <name> <PID>"));
            }
            let parsed_pid = parse_cli_unsigned(&arguments[2], "PID")?;
            if parsed_pid > i32::MAX as u64 {
                return Err(SandboxError::invalid_argument("PID 超出范围"));
            }
            crate::bpf::require_bpf_ready()?;
            join_cgroup(&arguments[1], parsed_pid as i32)?;
            let _ = writeln!(
                stdout,
                "PID {} 已加入 sandbox '{}'",
                parsed_pid, arguments[1]
            );
            Ok(0)
        }
        Command::BindContainer => {
            if arguments.len() != 3 {
                return Err(SandboxError::invalid_argument(
                    "用法: bind-container <name> <mnt-ns>",
                ));
            }
            let mount_namespace = parse_cli_unsigned(&arguments[2], "mount namespace")?;
            if mount_namespace == 0 {
                return Err(SandboxError::invalid_argument("mount namespace 不能为 0"));
            }
            let name = arguments[1].as_str();
            validate_sandbox_name(name)?;
            crate::bpf::require_bpf_ready()?;
            if !cgroup_exists(name)? {
                return Err(SandboxError::runtime(format!("sandbox 不存在: {name}")));
            }
            let host_namespace = mount_namespace_of(unsafe { sys::getpid() })?;
            if mount_namespace == host_namespace {
                return Err(SandboxError::runtime(format!(
                    "mnt ns {mount_namespace} 是宿主机自己的 mount namespace，不是容器"
                )));
            }
            let owner = cgroup_id(name)?;
            register_container_owner(mount_namespace, owner)?;
            let _ = writeln!(
                stdout,
                "容器 mnt ns {} 已登记到 sandbox '{}'",
                mount_namespace, name
            );
            Ok(0)
        }
        Command::UnbindContainer => {
            if arguments.len() != 2 {
                return Err(SandboxError::invalid_argument(
                    "用法: unbind-container <mnt-ns>",
                ));
            }
            let mount_namespace = parse_cli_unsigned(&arguments[1], "mount namespace")?;
            if mount_namespace == 0 {
                return Err(SandboxError::invalid_argument("mount namespace 不能为 0"));
            }
            crate::bpf::require_bpf_ready()?;
            unregister_container_owner(mount_namespace)?;
            let _ = writeln!(stdout, "mnt ns {mount_namespace} 的容器登记已删除");
            Ok(0)
        }
        Command::Destroy => {
            if arguments.len() != 2 {
                return Err(SandboxError::invalid_argument("用法: destroy <name>"));
            }
            destroy_one(&arguments[1])?;
            let _ = writeln!(stdout, "sandbox '{}' 已销毁", arguments[1]);
            Ok(0)
        }
        Command::Cleanup => {
            if arguments.len() != 1 {
                return Err(SandboxError::invalid_argument("cleanup 不接受参数"));
            }
            let mut names = BTreeSet::new();
            for name in cgroup_names()? {
                names.insert(name);
            }
            for name in state_names()? {
                names.insert(name);
            }
            let mut failures = 0_usize;
            for name in names {
                if let Err(error) = destroy_one(&name) {
                    failures += 1;
                    let _ = writeln!(stderr, "清理 sandbox '{name}' 失败: {error}");
                }
            }
            let remaining_cgroups = cgroup_names()?;
            let remaining_state = state_names()?;
            if failures != 0 || !remaining_cgroups.is_empty() || !remaining_state.is_empty() {
                return Err(SandboxError::runtime(format!(
                    "cleanup 有 {failures} 项失败或仍有残留 cgroup；保留 BPF 隔离"
                )));
            }
            crate::bpf::unload_bpf()?;
            remove_all_state()?;
            let _ = writeln!(stdout, "cleanup 完成");
            Ok(0)
        }
        Command::Unknown => Err(SandboxError::invalid_argument(format!(
            "未知命令: {command}"
        ))),
    }
}

fn real_main() -> i32 {
    let parsed = match parse_cli(env::args_os()) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = writeln!(io::stderr(), "错误: {error}");
            return 1;
        }
    };
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    match dispatch(
        &parsed.arguments,
        parsed.bpf_object.as_deref(),
        parsed.policy.as_ref(),
        &parsed.executable,
        &mut stdout,
        &mut stderr,
    ) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(stderr, "错误: {error}");
            1
        }
    }
}

fn main() {
    process::exit(real_main());
}
