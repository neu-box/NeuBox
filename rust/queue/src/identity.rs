use std::ffi::CString;

pub(crate) enum IdentityError {
    Root(String),
    Unknown(String),
}

pub(crate) fn require_non_root_task_user(
    user_id: &str,
    require_exists: bool,
) -> Result<(), IdentityError> {
    let uid = lookup_uid(user_id);
    match uid {
        Ok(Some(0)) => Err(IdentityError::Root(
            "普通任务不允许以 root（UID 0）身份提交；节点维护请使用 neubox node 管理命令"
                .to_string(),
        )),
        Ok(Some(_)) => Ok(()),
        Ok(None) | Err(()) => {
            if require_exists {
                Err(IdentityError::Unknown(format!("系统用户 {user_id} 不存在")))
            } else {
                Ok(())
            }
        }
    }
}

fn lookup_uid(user_id: &str) -> Result<Option<u32>, ()> {
    let name = CString::new(user_id).map_err(|_| ())?;
    let initial_size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut size = if initial_size > 0 {
        usize::try_from(initial_size).unwrap_or(16_384)
    } else {
        16_384
    };
    if size < 1024 {
        size = 1024;
    }
    for _ in 0..8 {
        let mut buffer = vec![0 as libc::c_char; size];
        let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let status = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &mut passwd,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE {
            size = size.saturating_mul(2);
            continue;
        }
        if status != 0 {
            return Err(());
        }
        if result.is_null() {
            return Ok(None);
        }
        return Ok(Some(passwd.pw_uid));
    }
    Err(())
}
