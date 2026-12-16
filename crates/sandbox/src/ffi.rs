// Direct C-ABI declarations for the small libbpf surface used by the helper.
// Types and constants are declared here from the first-party call sites only;
// no third-party headers or generated bindings are included.
use std::ffi::{c_char, c_int, c_long, c_void};

pub const BPF_MAP_TYPE_HASH: u32 = 1;
pub const BPF_MAP_TYPE_ARRAY: u32 = 2;
pub const BPF_OBJ_NAME_LEN: usize = 16;
pub const BPF_TAG_SIZE: usize = 8;
pub const BPF_F_RDONLY_PROG: u32 = 1 << 7;
pub const BPF_CGROUP_DEVICE: u32 = 6;
pub const BPF_F_ALLOW_MULTI: u32 = 1 << 1;
pub const BPF_ANY: u64 = 0;

#[repr(C)]
pub struct BpfObject {
    _private: [u8; 0],
}

#[repr(C)]
pub struct BpfProgram {
    _private: [u8; 0],
}

#[repr(C)]
pub struct BpfMap {
    _private: [u8; 0],
}

// Prefix layout of the Linux UAPI structs queried by the first-party helper.
// Trailing fields are kept as opaque storage so the queried prefix layout is
// exact while the buffer remains large enough for current kernels.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BpfMapInfo {
    pub ty: u32,
    pub id: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub map_flags: u32,
    pub name: [u8; BPF_OBJ_NAME_LEN],
    pub ifindex: u32,
    pub btf_vmlinux_value_type_id: u32,
    pub netns_dev: u64,
    pub netns_ino: u64,
    pub btf_id: u32,
    pub btf_key_type_id: u32,
    pub btf_value_type_id: u32,
    pub map_extra: u64,
}

impl Default for BpfMapInfo {
    fn default() -> Self {
        Self {
            ty: 0,
            id: 0,
            key_size: 0,
            value_size: 0,
            max_entries: 0,
            map_flags: 0,
            name: [0; BPF_OBJ_NAME_LEN],
            ifindex: 0,
            btf_vmlinux_value_type_id: 0,
            netns_dev: 0,
            netns_ino: 0,
            btf_id: 0,
            btf_key_type_id: 0,
            btf_value_type_id: 0,
            map_extra: 0,
        }
    }
}

// The queried fields (type/id/tag/jited_xlated lengths/load_time/created_by_uid/
// nr_map_ids/map_ids and name) occupy the stable prefix. The tail keeps the
// request size in the same ballpark as a full current kernel bpf_prog_info.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BpfProgInfo {
    pub ty: u32,
    pub id: u32,
    pub tag: [u8; BPF_TAG_SIZE],
    pub jited_prog_len: u32,
    pub xlated_prog_len: u32,
    pub jited_prog_insns: u64,
    pub xlated_prog_insns: u64,
    pub load_time: u64,
    pub created_by_uid: u32,
    pub nr_map_ids: u32,
    pub map_ids: u64,
    pub name: [u8; BPF_OBJ_NAME_LEN],
    pub ifindex: u32,
    pub gpl_compatible: u32,
    pub netns_dev: u64,
    pub netns_ino: u64,
    pub tail: [u8; 120],
}

impl Default for BpfProgInfo {
    fn default() -> Self {
        Self {
            ty: 0,
            id: 0,
            tag: [0; BPF_TAG_SIZE],
            jited_prog_len: 0,
            xlated_prog_len: 0,
            jited_prog_insns: 0,
            xlated_prog_insns: 0,
            load_time: 0,
            created_by_uid: 0,
            nr_map_ids: 0,
            map_ids: 0,
            name: [0; BPF_OBJ_NAME_LEN],
            ifindex: 0,
            gpl_compatible: 0,
            netns_dev: 0,
            netns_ino: 0,
            tail: [0; 120],
        }
    }
}

unsafe extern "C" {
    pub fn bpf_object__open_file(path: *const c_char, options: *const c_void) -> *mut BpfObject;
    pub fn libbpf_get_error(pointer: *const c_void) -> c_long;
    pub fn bpf_object__close(object: *mut BpfObject);
    pub fn bpf_object__load(object: *mut BpfObject) -> c_int;
    pub fn bpf_object__find_program_by_name(
        object: *const BpfObject,
        name: *const c_char,
    ) -> *mut BpfProgram;
    pub fn bpf_object__find_map_by_name(
        object: *const BpfObject,
        name: *const c_char,
    ) -> *mut BpfMap;
    pub fn bpf_object__next_map(object: *const BpfObject, map: *const BpfMap) -> *mut BpfMap;
    pub fn bpf_program__fd(program: *const BpfProgram) -> c_int;
    pub fn bpf_program__pin(program: *mut BpfProgram, path: *const c_char) -> c_int;
    pub fn bpf_map__pin(map: *mut BpfMap, path: *const c_char) -> c_int;
    pub fn bpf_map__name(map: *const BpfMap) -> *const c_char;
    pub fn bpf_map__value_size(map: *const BpfMap) -> u32;
    pub fn bpf_map__set_initial_value(map: *mut BpfMap, data: *const c_void, size: usize) -> c_int;
    pub fn bpf_obj_get(path: *const c_char) -> c_int;
    pub fn bpf_obj_get_info_by_fd(
        descriptor: c_int,
        info: *mut c_void,
        info_len: *mut u32,
    ) -> c_int;
    pub fn bpf_map_get_fd_by_id(id: u32) -> c_int;
    pub fn bpf_map_lookup_elem(descriptor: c_int, key: *const c_void, value: *mut c_void) -> c_int;
    pub fn bpf_map_update_elem(
        descriptor: c_int,
        key: *const c_void,
        value: *const c_void,
        flags: u64,
    ) -> c_int;
    pub fn bpf_map_delete_elem(descriptor: c_int, key: *const c_void) -> c_int;
    pub fn bpf_map_get_next_key(
        descriptor: c_int,
        key: *const c_void,
        next_key: *mut c_void,
    ) -> c_int;
    pub fn bpf_prog_query(
        target_descriptor: c_int,
        attach_type: u32,
        query_flags: u32,
        attach_flags: *mut u32,
        program_ids: *mut u32,
        program_count: *mut u32,
    ) -> c_int;
    pub fn bpf_prog_attach(
        program_descriptor: c_int,
        target_descriptor: c_int,
        attach_type: u32,
        flags: u32,
    ) -> c_int;
    pub fn bpf_prog_detach2(
        program_descriptor: c_int,
        target_descriptor: c_int,
        attach_type: u32,
    ) -> c_int;
}
