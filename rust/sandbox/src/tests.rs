use std::ffi::OsString;
use std::mem::{offset_of, size_of};

use crate::error::SandboxError;
use crate::ffi::{
    BPF_F_RDONLY_PROG, BPF_MAP_TYPE_ARRAY, BPF_MAP_TYPE_HASH, BPF_OBJ_NAME_LEN, BpfMapInfo,
};
use crate::pinned::{
    BpfInspection, checked_map_id_count, is_rodata_map_name, read_associated_rodata_config_in,
};
use crate::policy::{
    BpfConfig, BpfPolicy, CgroupMajorKey, DeviceId, K_MAX_MANAGED_MAJORS, K_MAX_PROTECTED_DEVICES,
    K_MAX_SHARED_DEVICES, config_from_policy, describe_config_mismatch, normalize_bpf_policy,
    parse_managed_majors, parse_protected_devices, parse_shared_devices, policy_from_config,
};
use crate::reservation::validate_reservation_conflicts;
use crate::{command_kind, parse_cli, parse_device, parse_memory};

fn config_with(
    majors: Vec<u32>,
    shared: Vec<DeviceId>,
    host_mnt: u64,
    host_user: u64,
) -> BpfConfig {
    config_from_policy(
        &BpfPolicy {
            managed_majors: majors,
            shared_devices: shared,
            protected_devices: Vec::new(),
        },
        host_mnt,
        host_user,
    )
    .expect("valid test policy")
}

fn default_config(majors: Vec<u32>, shared: Vec<DeviceId>) -> BpfConfig {
    config_with(majors, shared, 4242, 5000)
}

struct FakeMap {
    id: u32,
    info: BpfMapInfo,
    value: BpfConfig,
    lookup_fails: bool,
}

struct FakeInspection {
    ids: Vec<u32>,
    maps: Vec<FakeMap>,
    map_ids_fail: bool,
    open_fail: bool,
    info_fail: bool,
}

impl BpfInspection for FakeInspection {
    fn map_ids(&self, _program_fd: i32) -> Result<Vec<u32>, SandboxError> {
        if self.map_ids_fail {
            return Err(SandboxError::runtime("map ids unavailable"));
        }
        Ok(self.ids.clone())
    }

    fn open_map(&self, id: u32) -> Result<i32, SandboxError> {
        if self.open_fail {
            return Err(SandboxError::runtime("open failed"));
        }
        for (index, map) in self.maps.iter().enumerate() {
            if map.id == id {
                return Ok(index as i32 + 1);
            }
        }
        Err(SandboxError::runtime("unknown map id"))
    }

    fn close_map(&self, _map_fd: i32) {}

    fn map_info(&self, map_fd: i32) -> Result<BpfMapInfo, SandboxError> {
        if self.info_fail {
            return Err(SandboxError::runtime("info failed"));
        }
        Ok(self.maps[(map_fd - 1) as usize].info)
    }

    fn read_value(&self, map_fd: i32, key: &[u8], value: &mut [u8]) -> Result<(), SandboxError> {
        let map = &self.maps[(map_fd - 1) as usize];
        if map.lookup_fails {
            return Err(SandboxError::runtime("lookup failed"));
        }
        if key.len() < 4 || u32::from_ne_bytes(key[..4].try_into().unwrap()) != 0 {
            return Err(SandboxError::runtime("unexpected key"));
        }
        if value.len() < size_of::<BpfConfig>() {
            return Err(SandboxError::runtime("short value"));
        }
        let source = unsafe {
            std::slice::from_raw_parts(
                (&map.value as *const BpfConfig).cast::<u8>(),
                size_of::<BpfConfig>(),
            )
        };
        value[..source.len()].copy_from_slice(source);
        Ok(())
    }
}

fn rodata_info(name: &str, id: u32, value_size: u32) -> BpfMapInfo {
    let mut info = BpfMapInfo::default();
    let bytes = name.as_bytes();
    let length = bytes.len().min(BPF_OBJ_NAME_LEN);
    info.name[..length].copy_from_slice(&bytes[..length]);
    info.ty = BPF_MAP_TYPE_ARRAY;
    info.key_size = size_of::<u32>() as u32;
    info.value_size = value_size;
    info.max_entries = 1;
    info.map_flags = BPF_F_RDONLY_PROG;
    info.id = id;
    info
}

fn non_rodata_map(id: u32, name: &str) -> BpfMapInfo {
    let mut info = rodata_info(name, id, size_of::<BpfConfig>() as u32);
    info.ty = BPF_MAP_TYPE_HASH;
    info.key_size = 8;
    info
}

fn expect_throws(name: &str, result: Result<(), SandboxError>) {
    assert!(result.is_err(), "{name}: expected an error");
}

#[test]
fn test_rodata_name_matching() {
    assert!(is_rodata_map_name(b".rodata"), "plain .rodata");
    assert!(
        is_rodata_map_name(b"device_b.rodata"),
        "libbpf object-prefixed .rodata"
    );
    assert!(
        is_rodata_map_name(b"long_object_name.rodata"),
        "long prefixed .rodata"
    );
    assert!(
        !is_rodata_map_name(b"device_block.ro"),
        "truncated mid-suffix is not .rodata"
    );
    assert!(!is_rodata_map_name(b".bss"), ".bss is not .rodata");
    assert!(!is_rodata_map_name(b".data"), ".data is not .rodata");
    assert!(!is_rodata_map_name(b"rodata"), "bare rodata is not .rodata");
    assert!(!is_rodata_map_name(b"xrodata"), "xrodata is not .rodata");
    assert!(!is_rodata_map_name(b""), "empty name");
    assert!(
        is_rodata_map_name(b".rodata"),
        "unterminated .rodata inside a full buffer"
    );
    assert!(
        !is_rodata_map_name(b".rodata."),
        ".rodata followed by junk is not the rodata suffix"
    );
    assert!(
        is_rodata_map_name(b".rodata\0junk"),
        "NUL-terminated prefix ends logical name"
    );
}

#[test]
fn test_reads_prefixed_rodata_from_associated_map() {
    let expected = default_config(
        vec![195],
        vec![DeviceId {
            major: 195,
            minor: 255,
        }],
    );
    let inspection = FakeInspection {
        ids: vec![11, 12],
        maps: vec![
            FakeMap {
                id: 11,
                info: non_rodata_map(11, "reserved_devices"),
                value: BpfConfig::default(),
                lookup_fails: false,
            },
            FakeMap {
                id: 12,
                info: rodata_info("device_b.rodata", 12, size_of::<BpfConfig>() as u32),
                value: expected,
                lookup_fails: false,
            },
        ],
        map_ids_fail: false,
        open_fail: false,
        info_fail: false,
    };
    let actual = read_associated_rodata_config_in(&inspection, 3).expect("read rodata");
    assert_eq!(
        unsafe {
            std::slice::from_raw_parts(
                (&actual as *const BpfConfig).cast::<u8>(),
                size_of::<BpfConfig>(),
            )
        },
        unsafe {
            std::slice::from_raw_parts(
                (&expected as *const BpfConfig).cast::<u8>(),
                size_of::<BpfConfig>(),
            )
        }
    );
}

#[test]
fn test_missing_rodata_is_rejected() {
    let inspection = FakeInspection {
        ids: vec![11],
        maps: vec![FakeMap {
            id: 11,
            info: rodata_info("reserved_devices", 11, size_of::<BpfConfig>() as u32),
            value: BpfConfig::default(),
            lookup_fails: false,
        }],
        map_ids_fail: false,
        open_fail: false,
        info_fail: false,
    };
    let error = read_associated_rodata_config_in(&inspection, 3).unwrap_err();
    assert!(error.is_reload_required());
}

#[test]
fn test_multiple_rodata_candidates_are_rejected() {
    let inspection = FakeInspection {
        ids: vec![11, 12],
        maps: vec![
            FakeMap {
                id: 11,
                info: rodata_info("a.rodata", 11, size_of::<BpfConfig>() as u32),
                value: BpfConfig::default(),
                lookup_fails: false,
            },
            FakeMap {
                id: 12,
                info: rodata_info("b.rodata", 12, size_of::<BpfConfig>() as u32),
                value: BpfConfig::default(),
                lookup_fails: false,
            },
        ],
        map_ids_fail: false,
        open_fail: false,
        info_fail: false,
    };
    let error = read_associated_rodata_config_in(&inspection, 3).unwrap_err();
    assert!(error.is_reload_required());
}

#[test]
fn test_wrong_shape_is_rejected() {
    let expect_rejected = |name: &str, info: BpfMapInfo| {
        let inspection = FakeInspection {
            ids: vec![11],
            maps: vec![FakeMap {
                id: 11,
                info,
                value: BpfConfig::default(),
                lookup_fails: false,
            }],
            map_ids_fail: false,
            open_fail: false,
            info_fail: false,
        };
        let error = read_associated_rodata_config_in(&inspection, 3).expect_err(name);
        assert!(
            error.is_reload_required(),
            "{name}: expected reload-required error"
        );
    };

    expect_rejected(
        "legacy value_size",
        rodata_info("device_b.rodata", 11, (size_of::<BpfConfig>() / 2) as u32),
    );
    let mut wrong_key = rodata_info("device_b.rodata", 11, size_of::<BpfConfig>() as u32);
    wrong_key.key_size = 8;
    expect_rejected("wrong key_size", wrong_key);
    let mut wrong_entries = rodata_info("device_b.rodata", 11, size_of::<BpfConfig>() as u32);
    wrong_entries.max_entries = 2;
    expect_rejected("wrong max_entries", wrong_entries);
    let mut not_array = rodata_info("device_b.rodata", 11, size_of::<BpfConfig>() as u32);
    not_array.ty = BPF_MAP_TYPE_HASH;
    expect_rejected("not an array", not_array);
    let mut writable = rodata_info("device_b.rodata", 11, size_of::<BpfConfig>() as u32);
    writable.map_flags = 0;
    expect_rejected("missing read-only flag", writable);
}

#[test]
fn test_map_id_count_reconciliation() {
    assert_eq!(checked_map_id_count(8, 3).unwrap(), 3);
    assert_eq!(checked_map_id_count(8, 8).unwrap(), 8);
    assert!(checked_map_id_count(8, 9).is_err());
}

#[test]
fn test_associated_map_id_mismatch_is_rejected() {
    let inspection = FakeInspection {
        ids: vec![11],
        maps: vec![FakeMap {
            id: 11,
            info: rodata_info("device_b.rodata", 12, size_of::<BpfConfig>() as u32),
            value: BpfConfig::default(),
            lookup_fails: false,
        }],
        map_ids_fail: false,
        open_fail: false,
        info_fail: false,
    };
    assert!(read_associated_rodata_config_in(&inspection, 3).is_err());
}

#[test]
fn test_metadata_and_lookup_failures_are_rejected() {
    let base_map = |lookup_fails: bool| FakeMap {
        id: 11,
        info: rodata_info("device_b.rodata", 11, size_of::<BpfConfig>() as u32),
        value: BpfConfig::default(),
        lookup_fails,
    };
    let cases = [
        FakeInspection {
            ids: Vec::new(),
            maps: Vec::new(),
            map_ids_fail: true,
            open_fail: false,
            info_fail: false,
        },
        FakeInspection {
            ids: vec![11],
            maps: vec![base_map(false)],
            map_ids_fail: false,
            open_fail: true,
            info_fail: false,
        },
        FakeInspection {
            ids: vec![11],
            maps: vec![base_map(false)],
            map_ids_fail: false,
            open_fail: false,
            info_fail: true,
        },
        FakeInspection {
            ids: vec![11],
            maps: vec![base_map(true)],
            map_ids_fail: false,
            open_fail: false,
            info_fail: false,
        },
        FakeInspection {
            ids: Vec::new(),
            maps: Vec::new(),
            map_ids_fail: false,
            open_fail: false,
            info_fail: false,
        },
    ];
    for inspection in &cases {
        assert!(read_associated_rodata_config_in(inspection, 3).is_err());
    }
}

#[test]
fn test_managed_major_parsing() {
    let parsed = parse_managed_majors("236, 195,195").expect("parse majors");
    assert_eq!(parsed, vec![236, 195, 195]);
    assert!(parse_managed_majors("").unwrap().is_empty());
    assert!(parse_managed_majors("  ").unwrap().is_empty());
    assert!(parse_managed_majors("195,abc").is_err());
    assert!(parse_managed_majors("-1").is_err());
    assert!(parse_managed_majors("4294967296").is_err());
    assert_eq!(parse_managed_majors("4294967295").unwrap(), vec![u32::MAX]);
}

#[test]
fn test_shared_device_parsing() {
    let parsed = parse_shared_devices("195:255,236:0").unwrap();
    assert_eq!(
        parsed,
        vec![
            DeviceId {
                major: 195,
                minor: 255
            },
            DeviceId {
                major: 236,
                minor: 0
            }
        ]
    );
    assert!(parse_shared_devices("").unwrap().is_empty());
    assert!(parse_shared_devices("195:*").is_err());
    assert!(parse_shared_devices("195").is_err());
    assert!(parse_shared_devices("195:").is_err());
    assert!(parse_shared_devices(":255").is_err());
    assert!(parse_shared_devices("195:255:1").is_err());
    assert!(parse_protected_devices("195:*").is_err());
    assert!(parse_protected_devices("195").is_err());
    assert!(parse_protected_devices("195:").is_err());
    assert_eq!(
        parse_protected_devices("236:0,236:0").unwrap(),
        vec![
            DeviceId {
                major: 236,
                minor: 0
            },
            DeviceId {
                major: 236,
                minor: 0
            }
        ]
    );
}

#[test]
fn test_normalisation_is_deduped_and_sorted() {
    let normalized = normalize_bpf_policy(&BpfPolicy {
        managed_majors: vec![236, 195, 195, 1],
        shared_devices: vec![
            DeviceId {
                major: 195,
                minor: 255,
            },
            DeviceId {
                major: 236,
                minor: 0,
            },
            DeviceId {
                major: 195,
                minor: 255,
            },
        ],
        protected_devices: Vec::new(),
    })
    .unwrap();
    assert_eq!(normalized.managed_majors, vec![1, 195, 236]);
    assert_eq!(
        normalized.shared_devices,
        vec![
            DeviceId {
                major: 195,
                minor: 255
            },
            DeviceId {
                major: 236,
                minor: 0
            }
        ]
    );
}

#[test]
fn test_protected_policy_must_be_managed_and_not_shared() {
    expect_throws(
        "protected major outside managed scope",
        normalize_bpf_policy(&BpfPolicy {
            managed_majors: vec![195],
            shared_devices: Vec::new(),
            protected_devices: vec![DeviceId {
                major: 236,
                minor: 0,
            }],
        })
        .map(|_| ()),
    );
    expect_throws(
        "protected device also shared",
        normalize_bpf_policy(&BpfPolicy {
            managed_majors: vec![195],
            shared_devices: vec![DeviceId {
                major: 195,
                minor: 0,
            }],
            protected_devices: vec![DeviceId {
                major: 195,
                minor: 0,
            }],
        })
        .map(|_| ()),
    );
    let ok = normalize_bpf_policy(&BpfPolicy {
        managed_majors: vec![195, 236],
        shared_devices: vec![DeviceId {
            major: 195,
            minor: 255,
        }],
        protected_devices: vec![DeviceId {
            major: 236,
            minor: 0,
        }],
    })
    .unwrap();
    assert_eq!(
        ok.protected_devices,
        vec![DeviceId {
            major: 236,
            minor: 0
        }]
    );
}

#[test]
fn test_capacity_is_counted_after_normalisation() {
    let mut majors = Vec::new();
    let mut shared = Vec::new();
    for index in 0..K_MAX_MANAGED_MAJORS {
        let major = 100 + index as u32;
        majors.push(major);
        majors.push(major);
        shared.push(DeviceId { major, minor: 0 });
        shared.push(DeviceId { major, minor: 0 });
    }
    let normalized = normalize_bpf_policy(&BpfPolicy {
        managed_majors: majors.clone(),
        shared_devices: shared.clone(),
        protected_devices: Vec::new(),
    })
    .unwrap();
    assert_eq!(normalized.managed_majors.len(), K_MAX_MANAGED_MAJORS);
    assert_eq!(normalized.shared_devices.len(), K_MAX_SHARED_DEVICES);

    let mut too_many_majors = majors;
    too_many_majors.push(999);
    assert!(
        normalize_bpf_policy(&BpfPolicy {
            managed_majors: too_many_majors,
            shared_devices: Vec::new(),
            protected_devices: Vec::new(),
        })
        .is_err()
    );
    let mut too_many_shared = shared;
    too_many_shared.push(DeviceId {
        major: 999,
        minor: 0,
    });
    assert!(
        normalize_bpf_policy(&BpfPolicy {
            managed_majors: Vec::new(),
            shared_devices: too_many_shared,
            protected_devices: Vec::new(),
        })
        .is_err()
    );

    let mut protected = Vec::new();
    for index in 0..=K_MAX_PROTECTED_DEVICES {
        protected.push(DeviceId {
            major: 100 + index as u32,
            minor: 0,
        });
    }
    let many_majors: Vec<u32> = (100..100 + K_MAX_PROTECTED_DEVICES as u32 + 1).collect();
    assert!(
        normalize_bpf_policy(&BpfPolicy {
            managed_majors: many_majors,
            shared_devices: Vec::new(),
            protected_devices: protected,
        })
        .is_err()
    );
}

#[test]
fn test_mismatch_matches_exact_policy() {
    let policy = BpfPolicy {
        managed_majors: vec![195],
        shared_devices: vec![DeviceId {
            major: 195,
            minor: 255,
        }],
        protected_devices: Vec::new(),
    };
    let actual = default_config(
        vec![195],
        vec![DeviceId {
            major: 195,
            minor: 255,
        }],
    );
    assert!(describe_config_mismatch(&actual, &policy, 4242, 5000).is_empty());
}

#[test]
fn test_mismatch_accepts_unsorted_duplicate_expectation() {
    let messy = BpfPolicy {
        managed_majors: vec![236, 195, 195],
        shared_devices: vec![
            DeviceId {
                major: 236,
                minor: 0,
            },
            DeviceId {
                major: 195,
                minor: 255,
            },
            DeviceId {
                major: 195,
                minor: 255,
            },
        ],
        protected_devices: Vec::new(),
    };
    let actual = default_config(
        vec![195, 236],
        vec![
            DeviceId {
                major: 195,
                minor: 255,
            },
            DeviceId {
                major: 236,
                minor: 0,
            },
        ],
    );
    assert!(describe_config_mismatch(&actual, &messy, 4242, 5000).is_empty());
}

#[test]
fn test_mismatch_detects_real_differences() {
    let policy = BpfPolicy {
        managed_majors: vec![195],
        shared_devices: vec![DeviceId {
            major: 195,
            minor: 255,
        }],
        protected_devices: Vec::new(),
    };
    let differs = |actual: &BpfConfig, host_mnt: u64, host_user: u64| {
        !describe_config_mismatch(actual, &policy, host_mnt, host_user).is_empty()
    };
    assert!(differs(
        &default_config(
            vec![195, 236],
            vec![DeviceId {
                major: 195,
                minor: 255
            }]
        ),
        4242,
        5000
    ));
    assert!(differs(&default_config(vec![195], Vec::new()), 4242, 5000));
    assert!(differs(
        &default_config(
            vec![195],
            vec![
                DeviceId {
                    major: 195,
                    minor: 255
                },
                DeviceId {
                    major: 195,
                    minor: 0
                }
            ]
        ),
        4242,
        5000
    ));
    assert!(differs(&default_config(Vec::new(), Vec::new()), 4242, 5000));
    assert!(differs(
        &default_config(
            vec![195],
            vec![DeviceId {
                major: 195,
                minor: 255
            }]
        ),
        99,
        5000
    ));
    assert!(differs(
        &default_config(
            vec![195],
            vec![DeviceId {
                major: 195,
                minor: 255
            }]
        ),
        4242,
        99
    ));

    let legacy = BpfConfig {
        major_count: K_MAX_MANAGED_MAJORS as u32 + 1,
        ..BpfConfig::default()
    };
    assert!(differs(&legacy, 4242, 5000));
    let legacy_shared = BpfConfig {
        shared_count: K_MAX_SHARED_DEVICES as u32 + 1,
        ..BpfConfig::default()
    };
    assert!(differs(&legacy_shared, 4242, 5000));

    assert!(policy_from_config(&legacy).is_err());
    assert!(policy_from_config(&legacy_shared).is_err());
}

#[test]
fn test_config_roundtrip() {
    let policy = BpfPolicy {
        managed_majors: vec![236, 195],
        shared_devices: vec![DeviceId {
            major: 195,
            minor: 255,
        }],
        protected_devices: Vec::new(),
    };
    let config = config_with(
        policy.managed_majors.clone(),
        policy.shared_devices.clone(),
        7,
        8,
    );
    assert_eq!(config.major_count, 2);
    assert_eq!(config.majors[0], 195);
    assert_eq!(config.majors[1], 236);
    assert_eq!(config.shared_count, 1);
    let back = policy_from_config(&config).unwrap();
    assert_eq!(back.managed_majors, vec![195, 236]);
    assert_eq!(
        back.shared_devices,
        vec![DeviceId {
            major: 195,
            minor: 255
        }]
    );
}

#[test]
fn test_host_identity_abi_and_zero_rejection() {
    assert_eq!(
        size_of::<BpfConfig>(),
        4 + 4 * K_MAX_MANAGED_MAJORS + 4 + 8 * K_MAX_SHARED_DEVICES + 8 + 8
    );
    assert_eq!(
        offset_of!(BpfConfig, host_mnt_ns),
        4 + 4 * K_MAX_MANAGED_MAJORS + 4 + 8 * K_MAX_SHARED_DEVICES
    );
    assert_eq!(
        offset_of!(BpfConfig, host_user_ns),
        offset_of!(BpfConfig, host_mnt_ns) + 8
    );
    assert_eq!(offset_of!(BpfConfig, majors), 4);
    assert_eq!(offset_of!(BpfConfig, shared_count), 68);
    assert_eq!(offset_of!(BpfConfig, shared), 72);
    assert_eq!(size_of::<DeviceId>(), 8);
    assert_eq!(size_of::<CgroupMajorKey>(), 16);
    assert_eq!(offset_of!(CgroupMajorKey, major), 8);
    assert_eq!(offset_of!(CgroupMajorKey, padding), 12);

    expect_throws(
        "zero host mount namespace is rejected",
        config_from_policy(&BpfPolicy::default(), 0, 5000).map(|_| ()),
    );
    expect_throws(
        "zero host user namespace is rejected",
        config_from_policy(&BpfPolicy::default(), 4242, 0).map(|_| ()),
    );

    let policy = BpfPolicy {
        managed_majors: vec![195],
        shared_devices: vec![DeviceId {
            major: 195,
            minor: 255,
        }],
        protected_devices: Vec::new(),
    };
    let mut zero_user = default_config(
        vec![195],
        vec![DeviceId {
            major: 195,
            minor: 255,
        }],
    );
    zero_user.host_user_ns = 0;
    assert!(!describe_config_mismatch(&zero_user, &policy, 4242, 5000).is_empty());
}

#[test]
fn test_reservation_conflicts() {
    let owner_a = 1001_u64;
    let owner_b = 2002_u64;
    let device_0 = DeviceId {
        major: 234,
        minor: 0,
    };
    let device_1 = DeviceId {
        major: 234,
        minor: 1,
    };
    assert!(validate_reservation_conflicts(owner_b, &[device_0], &[(device_0, owner_a)]).is_err());
    assert!(validate_reservation_conflicts(owner_b, &[device_1], &[(device_0, owner_a)]).is_ok());
    assert!(validate_reservation_conflicts(owner_a, &[device_0], &[(device_0, owner_a)]).is_ok());
    assert!(
        validate_reservation_conflicts(
            owner_b,
            &[DeviceId {
                major: 195,
                minor: 0
            }],
            &[(device_0, owner_a)]
        )
        .is_ok()
    );
}

fn mount_identity_ok(mount_read_ok: i32, mnt_ns: u64) -> i32 {
    i32::from(mount_read_ok != 0 && mnt_ns != 0)
}

fn host_root_exempt(
    config: &BpfConfig,
    identity_ok: i32,
    mnt_ns: u64,
    user_ns: u64,
    euid: u32,
) -> i32 {
    i32::from(
        identity_ok != 0
            && config.host_mnt_ns != 0
            && config.host_user_ns != 0
            && mnt_ns == config.host_mnt_ns
            && user_ns == config.host_user_ns
            && euid == 0,
    )
}

#[allow(clippy::too_many_arguments)]
fn device_access_decision(
    config_ok: i32,
    managed: i32,
    shared: i32,
    is_container: i32,
    container_registered: i32,
    container_owner_matches: i32,
    root_exempt: i32,
    exact_reserved: i32,
    exact_owner_matches: i32,
    host_protected: i32,
    major_reserved: i32,
) -> i32 {
    if config_ok == 0 {
        return 0;
    }
    if managed == 0 {
        return 1;
    }
    if shared != 0 {
        return 1;
    }
    if is_container != 0 {
        return i32::from(container_registered != 0 && container_owner_matches != 0);
    }
    if root_exempt != 0 {
        return 1;
    }
    if exact_reserved != 0 {
        return i32::from(exact_owner_matches != 0);
    }
    if host_protected != 0 || major_reserved != 0 {
        return 0;
    }
    1
}

#[test]
fn test_bpf_policy_contract() {
    assert_eq!(mount_identity_ok(0, 100), 0);
    assert_eq!(mount_identity_ok(1, 0), 0);
    assert_eq!(mount_identity_ok(1, 100), 1);

    let mut config = BpfConfig {
        host_mnt_ns: 100,
        host_user_ns: 200,
        ..BpfConfig::default()
    };
    assert_eq!(host_root_exempt(&config, 1, 100, 200, 0), 1);
    assert_eq!(host_root_exempt(&config, 1, 100, 200, 1000), 0);
    assert_eq!(host_root_exempt(&config, 0, 100, 200, 0), 0);
    assert_eq!(host_root_exempt(&config, 1, 101, 200, 0), 0);
    assert_eq!(host_root_exempt(&config, 1, 100, 201, 0), 0);
    config.host_user_ns = 0;
    assert_eq!(host_root_exempt(&config, 1, 100, 0, 0), 0);
    config.host_mnt_ns = 0;
    config.host_user_ns = 200;
    assert_eq!(host_root_exempt(&config, 1, 0, 200, 0), 0);

    let d = |args: [i32; 11]| {
        device_access_decision(
            args[0], args[1], args[2], args[3], args[4], args[5], args[6], args[7], args[8],
            args[9], args[10],
        )
    };
    assert_eq!(d([0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
    assert_eq!(d([1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1]), 1);
    assert_eq!(d([1, 1, 1, 0, 0, 0, 0, 1, 0, 0, 1]), 1);
    assert_eq!(d([1, 1, 1, 1, 0, 0, 0, 1, 0, 0, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0]), 0);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 1, 1, 0, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1]), 0);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 1, 1, 0, 0, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 1, 0, 0, 0, 1]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 1, 1, 1, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0]), 0);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 1);
    assert_eq!(d([1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1]), 0);
    assert_eq!(d([1, 1, 0, 1, 0, 0, 1, 0, 0, 0, 0]), 0);
    assert_eq!(d([1, 1, 0, 1, 1, 0, 1, 1, 0, 0, 0]), 0);
    assert_eq!(d([1, 1, 0, 1, 1, 1, 1, 1, 1, 0, 0]), 1);
}

#[test]
fn test_memory_and_device_parsing() {
    assert_eq!(parse_memory("0").unwrap(), 0);
    assert_eq!(parse_memory("1K").unwrap(), 1024);
    assert_eq!(parse_memory("512M").unwrap(), 512 * 1024 * 1024);
    assert_eq!(parse_memory("2G").unwrap(), 2 * 1024 * 1024 * 1024);
    assert_eq!(parse_memory("0k").unwrap(), 0);
    assert!(parse_memory("").is_err());
    assert!(parse_memory("1T").is_err());
    assert!(parse_memory("00").is_err());
    assert!(parse_memory("18446744073709551616G").is_err());
    assert!(parse_memory("18446744073709551615K").is_err());

    assert_eq!(
        parse_device("195:255").unwrap(),
        DeviceId {
            major: 195,
            minor: 255
        }
    );
    assert_eq!(
        parse_device("4294967295:4294967295").unwrap(),
        DeviceId {
            major: u32::MAX,
            minor: u32::MAX
        }
    );
    assert!(parse_device("195").is_err());
    assert!(parse_device("195:*").is_err());
    assert!(parse_device(":1").is_err());
    assert!(parse_device("195:").is_err());
    assert!(parse_device("195:255:1").is_err());
    assert!(parse_device("4294967296:0").is_err());
    assert!(parse_device("0:4294967296").is_err());
    assert!(parse_device("+1:2").is_err());
}

#[test]
fn test_sandbox_name_validation() {
    for good in ["a", "A0_-", "abc.def", "x-1_2"] {
        assert!(crate::cgroup::validate_sandbox_name(good).is_ok());
    }
    for bad in ["", ".", "..", "a/b", "a b", "a:b", "é"] {
        assert!(crate::cgroup::validate_sandbox_name(bad).is_err());
    }
    let long = "a".repeat(129);
    assert!(crate::cgroup::validate_sandbox_name(&long).is_err());
    let max = "a".repeat(128);
    assert!(crate::cgroup::validate_sandbox_name(&max).is_ok());
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[test]
fn test_cli_command_wiring() {
    use crate::Command;
    assert_eq!(command_kind("load"), Command::Load);
    assert_eq!(command_kind("create"), Command::Create);
    assert_eq!(command_kind("join"), Command::Join);
    assert_eq!(command_kind("bind-container"), Command::BindContainer);
    assert_eq!(command_kind("unbind-container"), Command::UnbindContainer);
    assert_eq!(command_kind("status"), Command::Status);
    assert_eq!(command_kind("destroy"), Command::Destroy);
    assert_eq!(command_kind("list"), Command::List);
    assert_eq!(command_kind("cleanup"), Command::Cleanup);
    assert_eq!(command_kind("nope"), Command::Unknown);
}

#[test]
fn test_cli_option_parsing() {
    let parsed = parse_cli(args(&[
        "neu-box-sandbox",
        "--bpf-object",
        "custom.o",
        "--managed-majors",
        "236,195",
        "--shared-devices",
        "195:255",
        "--protected-devices",
        "236:0",
        "--device-major",
        "195",
        "create",
        "box",
        "2",
        "512M",
        "195:1",
    ]))
    .unwrap();
    assert_eq!(parsed.executable, "neu-box-sandbox");
    assert_eq!(
        parsed.bpf_object.as_deref(),
        Some(std::path::Path::new("custom.o"))
    );
    let policy = parsed.policy.unwrap();
    assert_eq!(policy.managed_majors, vec![195, 236]);
    assert_eq!(
        policy.shared_devices,
        vec![DeviceId {
            major: 195,
            minor: 255
        }]
    );
    assert_eq!(
        policy.protected_devices,
        vec![DeviceId {
            major: 236,
            minor: 0
        }]
    );
    assert_eq!(
        parsed.arguments,
        vec!["create", "box", "2", "512M", "195:1"]
    );

    let zero_device_major = parse_cli(args(&[
        "exe",
        "--device-major",
        "0",
        "--shared-devices",
        "195:255",
        "load",
    ]))
    .unwrap();
    let policy = zero_device_major.policy.unwrap();
    assert!(policy.managed_majors.is_empty());
    assert_eq!(
        policy.shared_devices,
        vec![DeviceId {
            major: 195,
            minor: 255
        }]
    );

    let explicit_empty = parse_cli(args(&[
        "exe",
        "--managed-majors",
        "",
        "--shared-devices",
        "",
        "load",
    ]))
    .unwrap();
    assert!(explicit_empty.policy.is_some());
    assert!(explicit_empty.policy.unwrap().managed_majors.is_empty());

    let no_policy = parse_cli(args(&["exe", "list"])).unwrap();
    assert!(no_policy.policy.is_none());
    assert_eq!(no_policy.arguments, vec!["list"]);

    assert!(parse_cli(args(&["exe", "--shared-devices", "195:255", "load"])).is_err());
    assert!(parse_cli(args(&["exe", "--bpf-object"])).is_err());
    assert!(parse_cli(args(&["exe", "--managed-majors"])).is_err());
    assert!(parse_cli(args(&["exe", "--device-major"])).is_err());
    assert!(parse_cli(args(&["exe", "--managed-majors", "195,abc", "load"])).is_err());
    assert!(
        parse_cli(args(&[
            "exe",
            "--managed-majors",
            "195",
            "--shared-devices",
            "195:x",
            "load"
        ]))
        .is_err()
    );
    assert!(
        parse_cli(args(&[
            "exe",
            "--managed-majors",
            "195",
            "--protected-devices",
            "236:0",
            "load"
        ]))
        .is_err()
    );
    let unknown_option = parse_cli(args(&["exe", "--unknown", "x"])).unwrap();
    assert!(unknown_option.policy.is_none());
    assert_eq!(unknown_option.arguments, vec!["--unknown", "x"]);
}

#[test]
fn test_usage_mentions_all_commands() {
    let mut buffer = Vec::new();
    crate::print_usage(&mut buffer, "neu-box-sandbox");
    let text = String::from_utf8(buffer).unwrap();
    for command in [
        "load",
        "create",
        "join",
        "bind-container",
        "unbind-container",
        "status",
        "destroy",
        "list",
        "cleanup",
    ] {
        assert!(text.contains(command), "usage missing {command}");
    }
    assert!(text.contains("cgroup 版本: v2"));
}
