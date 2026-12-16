use std::ffi::{CStr, CString};
use std::os::unix::fs::MetadataExt;

#[derive(Clone, Debug)]
pub(crate) struct UserInfo {
    pub(crate) uid: libc::uid_t,
    pub(crate) gid: libc::gid_t,
    pub(crate) dir: String,
}

pub(crate) fn lookup_user(name: &str) -> Result<Option<UserInfo>, String> {
    let c_name = CString::new(name).map_err(|_| "user name contains NUL".to_string())?;
    let mut size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    if size <= 0 {
        size = 16384;
    }
    let mut size = size as usize;
    loop {
        let mut buffer = vec![0u8; size];
        let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                c_name.as_ptr(),
                &mut passwd,
                buffer.as_mut_ptr() as *mut libc::c_char,
                buffer.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            size = size.saturating_mul(2);
            if size > 1024 * 1024 {
                return Err("user database entry too large".to_string());
            }
            continue;
        }
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc).to_string());
        }
        if result.is_null() {
            return Ok(None);
        }
        let dir = unsafe { CStr::from_ptr(passwd.pw_dir) }
            .to_string_lossy()
            .into_owned();
        return Ok(Some(UserInfo {
            uid: passwd.pw_uid,
            gid: passwd.pw_gid,
            dir,
        }));
    }
}

pub(crate) fn user_groups(
    name: &str,
    primary_gid: libc::gid_t,
) -> Result<Vec<libc::gid_t>, String> {
    let c_name = CString::new(name).map_err(|_| "user name contains NUL".to_string())?;
    let mut count: libc::c_int = 32;
    loop {
        let mut groups = vec![0 as libc::gid_t; count.max(1) as usize];
        let rc = unsafe {
            libc::getgrouplist(
                c_name.as_ptr(),
                primary_gid,
                groups.as_mut_ptr(),
                &mut count,
            )
        };
        if rc == -1 {
            if count <= 0 || count > 65536 {
                return Err("group list too large".to_string());
            }
            continue;
        }
        groups.truncate(count.max(0) as usize);
        return Ok(groups);
    }
}

pub(crate) fn process_state(pid: i32) -> String {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return String::new();
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("State:")
            && let Some(token) = rest.split_whitespace().next()
        {
            return token.to_string();
        }
    }
    String::new()
}

pub(crate) fn process_start_time(pid: i32) -> Result<i64, String> {
    let raw =
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|err| err.to_string())?;
    let trimmed = raw.trim();
    let Some((_, rest)) = trimmed.rsplit_once(')') else {
        return Err("invalid stat".to_string());
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let Some(value) = fields.get(19) else {
        return Err("missing starttime".to_string());
    };
    value.parse::<i64>().map_err(|err| err.to_string())
}

pub(crate) fn mount_namespace_of(pid: i32) -> Result<u64, String> {
    let metadata =
        std::fs::metadata(format!("/proc/{pid}/ns/mnt")).map_err(|err| err.to_string())?;
    Ok(metadata.ino())
}

pub(crate) fn read_unified_cgroup(pid: i32) -> Result<String, String> {
    let text =
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|err| err.to_string())?;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let hierarchy = parts.next().unwrap_or("");
        let _controllers = parts.next();
        let Some(path) = parts.next() else {
            continue;
        };
        if hierarchy == "0" {
            return Ok(path.to_string());
        }
    }
    Err(format!("PID {pid} 没有 cgroup v2 记录"))
}
