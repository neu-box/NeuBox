// Direct C-ABI declarations for the libc entry points used by the helper.
// Only signatures inferred from the first-party C++ userspace helper are
// declared here; no system headers are included or inspected.
use std::ffi::{c_char, c_int, c_void};

unsafe extern "C" {
    pub fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    pub fn close(fd: c_int) -> c_int;
    pub fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
    pub fn fsync(fd: c_int) -> c_int;
    pub fn rename(old_path: *const c_char, new_path: *const c_char) -> c_int;
    pub fn flock(fd: c_int, operation: c_int) -> c_int;
    pub fn getpid() -> c_int;
    pub fn geteuid() -> u32;
    pub fn access(path: *const c_char, mode: c_int) -> c_int;
    pub fn kill(pid: c_int, signal: c_int) -> c_int;
    pub fn readlink(path: *const c_char, buffer: *mut c_char, size: usize) -> isize;
    pub fn strerror(error: c_int) -> *mut c_char;
}
