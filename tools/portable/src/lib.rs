//! Portable-runtime closure and ELF baseline checks for Rust production binaries.
//!
//! The release package must run on a declared glibc baseline on both supported
//! architectures. The assembler copies the non-glibc dependency closure into a
//! package-private directory, enforces `$ORIGIN`-relative RUNPATHs, records
//! provenance and static-libbpf notices, writes the portable-runtime metadata,
//! and rejects payloads that violate the portability policy.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const DEFAULT_GLIBC_BASELINE: &str = "2.31";
/// GLIBCXX baseline used only for ELFs that are *not* shipped with a private
/// libstdc++.
pub const DEFAULT_GLIBCXX_BASELINE: &str = "3.4.28";
pub const PRIVATE_LIBRARY_DIR: &str = "usr/libexec/neu-box/lib";
pub const LICENSE_DIR: &str = "usr/share/neu-box/licenses";
pub const METADATA_PATH: &str = "usr/share/neu-box/portable-runtime.json";

const GLIBC_SONAMES: &[&str] = &[
    "libanl.so.1",
    "libBrokenLocale.so.1",
    "libc.so.6",
    "libdl.so.2",
    "libm.so.6",
    "libmemusage.so",
    "libmvec.so.1",
    "libnsl.so.1",
    "libpcprofile.so",
    "libpthread.so.0",
    "libresolv.so.2",
    "librt.so.1",
    "libthread_db.so.1",
    "libutil.so.1",
    "linux-vdso.so.1",
];
const GLIBC_PREFIXES: &[&str] = &["ld-linux", "ld64.so", "libnss_"];
const GLIBC_ABI_PREFIX: &str = "GLIBC_ABI_";

type Version = Vec<u64>;

/// The subset of ELF metadata the packaging contract depends on.
#[derive(Debug, Clone)]
struct ElfInfo {
    path: PathBuf,
    elf_class: String,
    data: String,
    machine: String,
    elf_type: String,
    soname: Option<String>,
    needed: Vec<String>,
    runpath: Vec<String>,
    rpath: Vec<String>,
    glibc_versions: BTreeSet<String>,
    glibcxx_versions: BTreeSet<String>,
    cxxabi_versions: BTreeSet<String>,
    relr: bool,
}

impl ElfInfo {
    fn max_glibc(&self) -> Option<Version> {
        max_version(self.glibc_versions.iter())
    }

    fn max_glibcxx(&self) -> Option<Version> {
        max_version(
            self.glibcxx_versions
                .iter()
                .chain(self.cxxabi_versions.iter()),
        )
    }
}

fn max_version<'a>(versions: impl Iterator<Item = &'a String>) -> Option<Version> {
    versions
        .map(|value| parse_symbol_version(value))
        .max_by(|left, right| left.cmp(right))
}

fn format_version(version: Option<&[u64]>) -> Option<String> {
    version.and_then(|parts| {
        if parts.is_empty() {
            None
        } else {
            Some(
                parts
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join("."),
            )
        }
    })
}

fn py_repr(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Return true for glibc/loader sonames that must never be bundled.
pub fn glibc_family(soname: &str) -> bool {
    GLIBC_SONAMES.contains(&soname)
        || GLIBC_PREFIXES
            .iter()
            .any(|prefix| soname.starts_with(prefix))
}

fn parse_glibc_version_str(value: &str) -> Result<Version> {
    let trimmed = value.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 2
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        bail!("not a major.minor version: {}", py_repr(value));
    }
    let mut parsed = Vec::with_capacity(2);
    for part in parts {
        parsed.push(
            part.parse::<u64>()
                .with_context(|| format!("not a major.minor version: {}", py_repr(value)))?,
        );
    }
    Ok(parsed)
}

fn parse_glibcxx_version_str(value: &str) -> Result<Version> {
    let trimmed = value.trim();
    let parts: Vec<&str> = trimmed.split('.').collect();
    if !(2..=4).contains(&parts.len())
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        bail!(
            "not a GLIBCXX major.minor[.patch] version: {}",
            py_repr(value)
        );
    }
    let mut parsed = Vec::with_capacity(parts.len());
    for part in parts {
        parsed.push(part.parse::<u64>().with_context(|| {
            format!(
                "not a GLIBCXX major.minor[.patch] version: {}",
                py_repr(value)
            )
        })?);
    }
    Ok(parsed)
}

fn version_from_array(value: &Value, glibcxx: bool) -> Result<Version> {
    let array = value
        .as_array()
        .ok_or_else(|| anyhow!("version value is not a string or array"))?;
    if array.is_empty() {
        if glibcxx {
            bail!("not a GLIBCXX major.minor[.patch] version: {value}");
        }
        bail!("not a major.minor version: {value}");
    }
    if !glibcxx && array.len() != 2 {
        bail!("not a major.minor version: {value}");
    }
    let mut parsed = Vec::with_capacity(array.len());
    for item in array {
        let number = item.as_u64().ok_or_else(|| {
            if glibcxx {
                anyhow!("not a GLIBCXX major.minor[.patch] version: {value}")
            } else {
                anyhow!("not a major.minor version: {value}")
            }
        })?;
        parsed.push(number);
    }
    Ok(parsed)
}

fn parse_symbol_version(value: &str) -> Version {
    let suffix = value.split_once('_').map_or(value, |(_, rest)| rest);
    let mut parts = Vec::new();
    for part in suffix.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        match part.parse::<u64>() {
            Ok(number) => parts.push(number),
            Err(_) => break,
        }
    }
    if parts.is_empty() {
        parts.push(0);
    }
    parts
}

fn current_machine() -> String {
    std::env::consts::ARCH.to_string()
}

/// Map a build machine name to the ELF machine string read from ELF headers.
pub fn expected_machine(machine: Option<&str>) -> Result<String> {
    let name = machine.map_or_else(current_machine, str::to_string);
    match name.as_str() {
        "aarch64" => Ok("AArch64".to_string()),
        "x86_64" => Ok("Advanced Micro Devices X86-64".to_string()),
        _ => bail!("unsupported build architecture: {name}"),
    }
}

fn expected_machine_from_name(name: &str) -> Result<String> {
    expected_machine(Some(name))
}

// ── ELF parsing ────────────────────────────────────────────────────────────

fn is_elf(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    match File::open(path) {
        Ok(mut file) => file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF",
        Err(_) => false,
    }
}

struct ElfBytes<'a> {
    data: &'a [u8],
    little: bool,
    path: &'a Path,
}

impl<'a> ElfBytes<'a> {
    fn at(&self, offset: u64, length: usize) -> Result<&'a [u8]> {
        let start = usize::try_from(offset).map_err(|_| {
            anyhow!(
                "failed while reading ELF metadata: {}: offset overflow",
                self.path.display()
            )
        })?;
        let end = start.checked_add(length).ok_or_else(|| {
            anyhow!(
                "failed while reading ELF metadata: {}: offset overflow",
                self.path.display()
            )
        })?;
        if end > self.data.len() {
            bail!(
                "failed while reading ELF metadata: {}: truncated ELF",
                self.path.display()
            );
        }
        Ok(&self.data[start..end])
    }

    fn u16(&self, offset: u64) -> Result<u16> {
        let bytes = self.at(offset, 2)?;
        let value = [bytes[0], bytes[1]];
        Ok(if self.little {
            u16::from_le_bytes(value)
        } else {
            u16::from_be_bytes(value)
        })
    }

    fn u32(&self, offset: u64) -> Result<u32> {
        let bytes = self.at(offset, 4)?;
        let value = [bytes[0], bytes[1], bytes[2], bytes[3]];
        Ok(if self.little {
            u32::from_le_bytes(value)
        } else {
            u32::from_be_bytes(value)
        })
    }

    fn u64(&self, offset: u64) -> Result<u64> {
        let bytes = self.at(offset, 8)?;
        let value = [
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ];
        Ok(if self.little {
            u64::from_le_bytes(value)
        } else {
            u64::from_be_bytes(value)
        })
    }

    fn cstr(&self, strtab_offset: u64, index: u64, limit: Option<u64>) -> String {
        let Some(start) = strtab_offset.checked_add(index) else {
            return String::new();
        };
        let Ok(start) = usize::try_from(start) else {
            return String::new();
        };
        if start >= self.data.len() {
            return String::new();
        }
        let default_end = self.data.len();
        let limit_end = match (limit, usize::try_from(strtab_offset).ok()) {
            (Some(length), Some(base)) => {
                base.saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
            }
            _ => default_end,
        };
        let end = limit_end.min(default_end).max(start);
        let slice = &self.data[start..end];
        let length = slice
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..length]).into_owned()
    }
}

#[derive(Debug, Clone, Copy)]
struct LoadSegment {
    vaddr: u64,
    offset: u64,
    filesz: u64,
}

#[derive(Debug, Clone, Copy)]
struct SectionHeader {
    sh_type: u32,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_info: u32,
}

fn vaddr_to_offset(
    vaddr: u64,
    loads: &[LoadSegment],
    sections: &[SectionHeader],
    file_len: u64,
) -> Option<u64> {
    for segment in loads {
        let end = segment.vaddr.saturating_add(segment.filesz);
        if vaddr >= segment.vaddr && vaddr < end {
            return Some(segment.offset + (vaddr - segment.vaddr));
        }
    }
    for section in sections {
        let end = section.sh_addr.saturating_add(section.sh_size);
        if section.sh_addr != 0 && vaddr >= section.sh_addr && vaddr < end {
            return Some(section.sh_offset + (vaddr - section.sh_addr));
        }
    }
    if loads.is_empty() && sections.is_empty() && vaddr < file_len {
        return Some(vaddr);
    }
    None
}

fn machine_name(machine: u16) -> String {
    match machine {
        3 => "Intel 80386".to_string(),
        8 => "MIPS R3000".to_string(),
        20 => "PowerPC".to_string(),
        21 => "PowerPC".to_string(),
        40 => "ARM".to_string(),
        62 => "Advanced Micro Devices X86-64".to_string(),
        183 => "AArch64".to_string(),
        243 => "RISC-V".to_string(),
        247 => "Linux BPF".to_string(),
        other => format!("<unknown>: {other:#x}"),
    }
}

#[derive(Debug, Default)]
struct VersionNeeds {
    glibc: BTreeSet<String>,
    glibcxx: BTreeSet<String>,
    cxxabi: BTreeSet<String>,
    relr: bool,
}

impl VersionNeeds {
    fn classify(&mut self, name: String) {
        if name.starts_with(GLIBC_ABI_PREFIX) {
            if name.contains("DT_RELR") {
                self.relr = true;
            }
        } else if name.starts_with("GLIBCXX_") {
            self.glibcxx.insert(name);
        } else if name.starts_with("CXXABI_") {
            self.cxxabi.insert(name);
        } else if name.starts_with("GLIBC_") {
            self.glibc.insert(name);
        }
    }
}

fn parse_verneed_table(
    bytes: &ElfBytes<'_>,
    table_offset: u64,
    strtab_offset: u64,
    strtab_limit: Option<u64>,
    declared_count: u64,
    needs: &mut VersionNeeds,
) -> Result<()> {
    let mut offset = table_offset;
    let mut processed = 0u64;
    loop {
        if declared_count > 0 && processed >= declared_count {
            break;
        }
        if processed > 4096 {
            break;
        }
        let _vn_version = bytes.u16(offset)?;
        let vn_cnt = bytes.u16(
            offset
                .checked_add(2)
                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
        )?;
        let _vn_file = bytes.u32(
            offset
                .checked_add(4)
                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
        )?;
        let vn_aux = u64::from(
            bytes.u32(
                offset
                    .checked_add(8)
                    .ok_or_else(|| anyhow!("ELF offset overflow"))?,
            )?,
        );
        let vn_next = u64::from(
            bytes.u32(
                offset
                    .checked_add(12)
                    .ok_or_else(|| anyhow!("ELF offset overflow"))?,
            )?,
        );
        let mut aux_offset = offset
            .checked_add(vn_aux)
            .ok_or_else(|| anyhow!("ELF offset overflow"))?;
        let mut aux_index = 0u16;
        loop {
            if aux_index >= vn_cnt {
                break;
            }
            let vna_name = bytes.u32(
                aux_offset
                    .checked_add(8)
                    .ok_or_else(|| anyhow!("ELF offset overflow"))?,
            )?;
            let vna_next = u64::from(
                bytes.u32(
                    aux_offset
                        .checked_add(12)
                        .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                )?,
            );
            let name = bytes.cstr(strtab_offset, u64::from(vna_name), strtab_limit);
            needs.classify(name);
            aux_index += 1;
            if vna_next == 0 {
                break;
            }
            aux_offset = aux_offset
                .checked_add(vna_next)
                .ok_or_else(|| anyhow!("ELF offset overflow"))?;
        }
        processed += 1;
        if vn_next == 0 {
            break;
        }
        offset = offset
            .checked_add(vn_next)
            .ok_or_else(|| anyhow!("ELF offset overflow"))?;
    }
    Ok(())
}

fn parse_elf_native(path: &Path) -> Result<ElfInfo> {
    let file_data = fs::read(path).map_err(|error| {
        anyhow!(
            "failed while reading ELF metadata: {}: {error}",
            path.display()
        )
    })?;
    if file_data.len() < 16 || &file_data[0..4] != b"\x7fELF" {
        bail!(
            "failed while reading ELF metadata: {}: not an ELF file",
            path.display()
        );
    }
    let elf_class = match file_data[4] {
        1 => "ELF32".to_string(),
        2 => "ELF64".to_string(),
        other => format!("<unknown>: {other}"),
    };
    let (little, data_desc) = match file_data[5] {
        1 => (true, "2's complement, little endian".to_string()),
        2 => (false, "2's complement, big endian".to_string()),
        other => bail!(
            "failed while reading ELF metadata: {}: unknown ELF data encoding {other}",
            path.display()
        ),
    };
    let is_64 = elf_class == "ELF64";
    let bytes = ElfBytes {
        data: &file_data,
        little,
        path,
    };
    let minimum_header = if is_64 { 64 } else { 52 };
    if file_data.len() < minimum_header {
        bail!(
            "failed while reading ELF metadata: {}: truncated ELF header",
            path.display()
        );
    }
    let e_type = bytes.u16(16)?;
    let e_machine = bytes.u16(18)?;
    let (e_phoff, e_shoff, e_phentsize, e_phnum, e_shentsize, e_shnum) = if is_64 {
        (
            bytes.u64(32)?,
            bytes.u64(40)?,
            bytes.u16(54)?,
            bytes.u16(56)?,
            bytes.u16(58)?,
            bytes.u16(60)?,
        )
    } else {
        (
            u64::from(bytes.u32(28)?),
            u64::from(bytes.u32(32)?),
            bytes.u16(42)?,
            bytes.u16(44)?,
            bytes.u16(46)?,
            bytes.u16(48)?,
        )
    };

    let mut loads = Vec::new();
    let mut dynamic_segment = None;
    if e_phnum > 0 {
        if e_phentsize == 0 {
            bail!(
                "failed while reading ELF metadata: {}: zero program header size",
                path.display()
            );
        }
        for index in 0..e_phnum {
            let offset = e_phoff + u64::from(index) * u64::from(e_phentsize);
            let p_type = bytes.u32(offset)?;
            let (p_offset, p_vaddr, p_filesz) = if is_64 {
                (
                    bytes.u64(
                        offset
                            .checked_add(8)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u64(
                        offset
                            .checked_add(16)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u64(
                        offset
                            .checked_add(32)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                )
            } else {
                (
                    u64::from(
                        bytes.u32(
                            offset
                                .checked_add(4)
                                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                        )?,
                    ),
                    u64::from(
                        bytes.u32(
                            offset
                                .checked_add(8)
                                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                        )?,
                    ),
                    u64::from(
                        bytes.u32(
                            offset
                                .checked_add(16)
                                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                        )?,
                    ),
                )
            };
            if p_type == 1 {
                loads.push(LoadSegment {
                    vaddr: p_vaddr,
                    offset: p_offset,
                    filesz: p_filesz,
                });
            } else if p_type == 2 && dynamic_segment.is_none() {
                dynamic_segment = Some((p_offset, p_filesz));
            }
        }
    }

    let mut sections = Vec::new();
    if e_shnum > 0 && e_shoff != 0 {
        if e_shentsize == 0 {
            bail!(
                "failed while reading ELF metadata: {}: zero section header size",
                path.display()
            );
        }
        for index in 0..e_shnum {
            let offset = e_shoff + u64::from(index) * u64::from(e_shentsize);
            let sh_type = bytes.u32(
                offset
                    .checked_add(4)
                    .ok_or_else(|| anyhow!("ELF offset overflow"))?,
            )?;
            let (sh_addr, sh_offset, sh_size, sh_link, sh_info) = if is_64 {
                (
                    bytes.u64(
                        offset
                            .checked_add(16)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u64(
                        offset
                            .checked_add(24)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u64(
                        offset
                            .checked_add(32)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u32(
                        offset
                            .checked_add(40)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u32(
                        offset
                            .checked_add(44)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                )
            } else {
                (
                    u64::from(
                        bytes.u32(
                            offset
                                .checked_add(12)
                                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                        )?,
                    ),
                    u64::from(
                        bytes.u32(
                            offset
                                .checked_add(16)
                                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                        )?,
                    ),
                    u64::from(
                        bytes.u32(
                            offset
                                .checked_add(20)
                                .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                        )?,
                    ),
                    bytes.u32(
                        offset
                            .checked_add(24)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                    bytes.u32(
                        offset
                            .checked_add(28)
                            .ok_or_else(|| anyhow!("ELF offset overflow"))?,
                    )?,
                )
            };
            sections.push(SectionHeader {
                sh_type,
                sh_addr,
                sh_offset,
                sh_size,
                sh_link,
                sh_info,
            });
        }
    }

    let dynamic_location = dynamic_segment.or_else(|| {
        sections
            .iter()
            .find(|section| section.sh_type == 6)
            .map(|section| (section.sh_offset, section.sh_size))
    });
    let mut dynamic_entries: Vec<(u64, u64)> = Vec::new();
    if let Some((offset, size)) = dynamic_location {
        let entry_size = if is_64 { 16 } else { 8 };
        let count = size / entry_size;
        for index in 0..count {
            let entry_offset = offset + index * entry_size;
            let (tag, value) = if is_64 {
                (bytes.u64(entry_offset)?, bytes.u64(entry_offset + 8)?)
            } else {
                (
                    u64::from(bytes.u32(entry_offset)?),
                    u64::from(bytes.u32(entry_offset + 4)?),
                )
            };
            if tag == 0 {
                break;
            }
            dynamic_entries.push((tag, value));
        }
    }

    let mut strtab_vaddr = None;
    let mut strtab_size = None;
    let mut verneed_vaddr = None;
    let mut verneed_count = 0u64;
    let mut flags_1 = 0u64;
    let mut relr = false;
    for (tag, value) in &dynamic_entries {
        match *tag {
            5 => strtab_vaddr = Some(*value),
            10 => strtab_size = Some(*value),
            29 | 15 | 1 | 14 => {}
            35 | 36 => {
                if *value != 0 {
                    relr = true;
                }
            }
            0x6ffffffb => flags_1 = *value,
            0x6ffffffe => verneed_vaddr = Some(*value),
            0x6fffffff => verneed_count = *value,
            _ => {}
        }
    }

    let file_len = file_data.len() as u64;
    let mut strtab_offset =
        strtab_vaddr.and_then(|vaddr| vaddr_to_offset(vaddr, &loads, &sections, file_len));
    if strtab_offset.is_none()
        && let Some(dynamic_section) = sections.iter().find(|section| section.sh_type == 6)
        && let Some(linking) = sections.get(dynamic_section.sh_link as usize)
    {
        strtab_offset = Some(linking.sh_offset);
    }
    let strtab_limit = strtab_size;

    let mut needed = Vec::new();
    let mut soname = None;
    let mut runpath = Vec::new();
    let mut rpath = Vec::new();
    if let Some(strtab_offset) = strtab_offset {
        for (tag, value) in &dynamic_entries {
            match *tag {
                1 => needed.push(bytes.cstr(strtab_offset, *value, strtab_limit)),
                14 => {
                    if soname.is_none() {
                        soname = Some(bytes.cstr(strtab_offset, *value, strtab_limit));
                    }
                }
                15 => {
                    let value = bytes.cstr(strtab_offset, *value, strtab_limit);
                    rpath.extend(
                        value
                            .split(':')
                            .filter(|entry| !entry.is_empty())
                            .map(str::to_string),
                    );
                }
                29 => {
                    let value = bytes.cstr(strtab_offset, *value, strtab_limit);
                    runpath.extend(
                        value
                            .split(':')
                            .filter(|entry| !entry.is_empty())
                            .map(str::to_string),
                    );
                }
                _ => {}
            }
        }
    }

    let mut needs = VersionNeeds {
        relr,
        ..VersionNeeds::default()
    };
    let mut verneed_table =
        verneed_vaddr.and_then(|vaddr| vaddr_to_offset(vaddr, &loads, &sections, file_len));
    let mut verneed_declared = verneed_count;
    let mut verneed_strtab = strtab_offset;
    if verneed_table.is_none()
        && let Some(section) = sections
            .iter()
            .find(|section| section.sh_type == 0x6ffffffe)
    {
        verneed_table = Some(section.sh_offset);
        verneed_declared = u64::from(section.sh_info);
        if let Some(linking) = sections.get(section.sh_link as usize) {
            verneed_strtab = Some(linking.sh_offset);
        }
    }
    if let (Some(table), Some(strtab)) = (verneed_table, verneed_strtab) {
        parse_verneed_table(
            &bytes,
            table,
            strtab,
            strtab_limit,
            verneed_declared,
            &mut needs,
        )?;
    }
    let glibc_versions = needs.glibc;
    let glibcxx_versions = needs.glibcxx;
    let cxxabi_versions = needs.cxxabi;
    relr = needs.relr;

    let is_pie = (flags_1 & 0x0800_0000) != 0;
    let elf_type = match e_type {
        1 => "REL (Relocatable file)".to_string(),
        2 => "EXEC (Executable file)".to_string(),
        3 => {
            if is_pie {
                "DYN (Position-Independent Executable file)".to_string()
            } else {
                "DYN (Shared object file)".to_string()
            }
        }
        4 => "CORE (Core file)".to_string(),
        other => format!("<unknown>: {other:#x}"),
    };

    Ok(ElfInfo {
        path: path.to_path_buf(),
        elf_class,
        data: data_desc,
        machine: machine_name(e_machine),
        elf_type,
        soname,
        needed,
        runpath,
        rpath,
        glibc_versions,
        glibcxx_versions,
        cxxabi_versions,
        relr,
    })
}

fn read_elf_via_readelf(path: &Path) -> Result<ElfInfo> {
    let output = capture_stdout(
        "readelf",
        &[
            "--wide".into(),
            "--file-header".into(),
            "--dynamic".into(),
            "--version-info".into(),
            path.as_os_str().to_os_string(),
        ],
        &format!("reading ELF metadata: {}", path.display()),
    )?;
    let header_re = Regex::new(r"(?m)^\s*(Class|Data|Type|Machine):\s*(.*?)\s*$")?;
    let mut headers = HashMap::new();
    for captures in header_re.captures_iter(&output) {
        headers.insert(
            captures
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default(),
            captures
                .get(2)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default(),
        );
    }
    let needed_re = Regex::new(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]")?;
    let needed: Vec<String> = needed_re
        .captures_iter(&output)
        .filter_map(|captures| captures.get(1).map(|m| m.as_str().to_string()))
        .collect();
    let soname_re = Regex::new(r"\(SONAME\)\s+Library soname: \[([^\]]*)\]")?;
    let soname = soname_re
        .captures(&output)
        .and_then(|captures| captures.get(1).map(|m| m.as_str().to_string()));
    let runpath_re = Regex::new(r"\(RUNPATH\)\s+Library runpath: \[([^\]]*)\]")?;
    let runpath: Vec<String> = runpath_re
        .captures_iter(&output)
        .flat_map(|captures| {
            captures
                .get(1)
                .map(|m| {
                    m.as_str()
                        .split(':')
                        .filter(|part| !part.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect();
    let rpath_re = Regex::new(r"\(RPATH\)\s+Library rpath: \[([^\]]*)\]")?;
    let rpath: Vec<String> = rpath_re
        .captures_iter(&output)
        .flat_map(|captures| {
            captures
                .get(1)
                .map(|m| {
                    m.as_str()
                        .split(':')
                        .filter(|part| !part.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect();

    let needs_text = if let Some((_, rest)) = output.split_once("Version needs section") {
        match rest.split_once("Version definition section") {
            Some((before, _)) => before,
            None => rest,
        }
    } else {
        ""
    };
    let version_re = Regex::new(r"Name:\s+([A-Za-z0-9_.]+)")?;
    let mut glibc = BTreeSet::new();
    let mut glibcxx = BTreeSet::new();
    let mut cxxabi = BTreeSet::new();
    let mut relr = false;
    for captures in version_re.captures_iter(needs_text) {
        let Some(name) = captures.get(1).map(|m| m.as_str()) else {
            continue;
        };
        if name.starts_with(GLIBC_ABI_PREFIX) {
            if name.contains("DT_RELR") {
                relr = true;
            }
            continue;
        }
        if name.starts_with("GLIBCXX_") {
            glibcxx.insert(name.to_string());
        } else if name.starts_with("CXXABI_") {
            cxxabi.insert(name.to_string());
        } else if name.starts_with("GLIBC_") {
            glibc.insert(name.to_string());
        }
    }
    Ok(ElfInfo {
        path: path.to_path_buf(),
        elf_class: headers.remove("Class").unwrap_or_default(),
        data: headers.remove("Data").unwrap_or_default(),
        machine: headers.remove("Machine").unwrap_or_default(),
        elf_type: headers.remove("Type").unwrap_or_default(),
        soname,
        needed,
        runpath,
        rpath,
        glibc_versions: glibc,
        glibcxx_versions: glibcxx,
        cxxabi_versions: cxxabi,
        relr,
    })
}

fn read_elf(path: &Path) -> Result<ElfInfo> {
    match parse_elf_native(path) {
        Ok(info) => Ok(info),
        Err(native_error) => match read_elf_via_readelf(path) {
            Ok(info) => Ok(info),
            Err(_) => Err(native_error),
        },
    }
}

// ── filesystem walking ─────────────────────────────────────────────────────

fn sorted_directory_entries(directory: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let entries = fs::read_dir(directory)
        .with_context(|| format!("failed reading directory {}", directory.display()))?;
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            directories.push(entry.path());
        } else if file_type.is_file() {
            files.push(entry.path());
        }
    }
    directories.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok((directories, files))
}

fn walk_elfs_into(directory: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    let (directories, files) = sorted_directory_entries(directory)?;
    for file in files {
        if is_elf(&file) {
            found.push(file);
        }
    }
    for subdirectory in directories {
        walk_elfs_into(&subdirectory, found)?;
    }
    Ok(())
}

/// All regular ELF files below `root` in deterministic order.
fn walk_elfs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    walk_elfs_into(root, &mut found)?;
    Ok(found)
}

fn collect_regular_files_recursive(directory: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    let (directories, files) = sorted_directory_entries(directory)?;
    found.extend(files);
    for subdirectory in directories {
        collect_regular_files_recursive(&subdirectory, found)?;
    }
    Ok(())
}

fn sorted_regular_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    collect_regular_files_recursive(directory, &mut found)?;
    found.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
    Ok(found)
}

// ── build-environment library discovery ────────────────────────────────────

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = if directory.as_os_str().is_empty() {
            PathBuf::from(program)
        } else {
            directory.join(program)
        };
        if let Ok(metadata) = fs::metadata(&candidate)
            && metadata.is_file()
            && metadata.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

fn capture_stdout(
    program: &str,
    arguments: &[std::ffi::OsString],
    description: &str,
) -> Result<String> {
    let mut command = Command::new(program);
    command.args(arguments).env("LC_ALL", "C");
    let output = match command.output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("missing build command: {program} (needed to {description})")
        }
        Err(error) => bail!("failed while {description}: {error}"),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        if detail.is_empty() {
            bail!("failed while {description}");
        }
        bail!("failed while {description}: {detail}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_ldconfig(output: &str) -> Result<HashMap<String, Vec<PathBuf>>> {
    let line_re = Regex::new(r"^\s*(\S+)\s+\([^)]*\)\s+=>\s+(\S+)\s*$")?;
    let mut cache: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for line in output.lines() {
        if let Some(captures) = line_re.captures(line) {
            let (Some(name), Some(location)) = (captures.get(1), captures.get(2)) else {
                continue;
            };
            cache
                .entry(name.as_str().to_string())
                .or_default()
                .push(PathBuf::from(location.as_str()));
        }
    }
    Ok(cache)
}

fn system_library_cache() -> Result<HashMap<String, Vec<PathBuf>>> {
    if which("ldconfig").is_none() {
        return Ok(HashMap::new());
    }
    let output = capture_stdout("ldconfig", &["-p".into()], "reading the loader cache")?;
    parse_ldconfig(&output)
}

fn library_dirs_from_environment() -> Vec<PathBuf> {
    let raw = std::env::var("NEU_BOX_PORTABLE_LIBRARY_DIRS").unwrap_or_default();
    let mut directories = Vec::new();
    for entry in raw.split(':') {
        if entry.trim().is_empty() {
            continue;
        }
        let expanded = if let Some(rest) = entry.strip_prefix("~/") {
            match std::env::var_os("HOME") {
                Some(home) => PathBuf::from(home).join(rest),
                None => PathBuf::from(entry),
            }
        } else {
            PathBuf::from(entry)
        };
        directories.push(fs::canonicalize(&expanded).unwrap_or(expanded));
    }
    directories
}

fn find_library(
    soname: &str,
    search_dirs: &[PathBuf],
    cache: &HashMap<String, Vec<PathBuf>>,
) -> Result<PathBuf> {
    for directory in search_dirs {
        let candidate = directory.join(soname);
        if candidate.is_file() {
            return fs::canonicalize(&candidate)
                .with_context(|| format!("failed resolving library {}", candidate.display()));
        }
    }
    if let Some(candidates) = cache.get(soname) {
        for candidate in candidates {
            if candidate.is_file() {
                return fs::canonicalize(candidate)
                    .with_context(|| format!("failed resolving library {}", candidate.display()));
            }
        }
    }
    bail!(
        "cannot find build-environment library {}; install its development/runtime package or pass --library-search-dir. The closure helper never downloads libraries.",
        py_repr(soname)
    )
}

// ── provenance and license notices ────────────────────────────────────────

fn license_name_pattern() -> Result<Regex> {
    Ok(Regex::new(
        r"(?i)^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|README|licenses?)([._-].*)?$",
    )?)
}

#[derive(Debug, Clone, Default)]
struct Provenance {
    manager: Option<String>,
    package: Option<String>,
    version: Option<String>,
    source: Option<String>,
    homepage: Option<String>,
    license_expression: Option<String>,
    notice_sources: Vec<PathBuf>,
}

impl Provenance {
    fn to_json(&self) -> Value {
        json!({
            "manager": self.manager,
            "package": self.package,
            "version": self.version,
            "source": self.source,
            "homepage": self.homepage,
            "license_expression": self.license_expression,
        })
    }
}

fn nonempty_option(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn notice_files(directory: &Path) -> Result<Vec<PathBuf>> {
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let pattern = license_name_pattern()?;
    let mut found = Vec::new();
    notice_files_walk(directory, 0, &pattern, &mut found)?;
    Ok(found)
}

fn notice_files_walk(
    current: &Path,
    depth: usize,
    pattern: &Regex,
    found: &mut Vec<PathBuf>,
) -> Result<()> {
    let (directories, files) = sorted_directory_entries(current)?;
    for file in files {
        let name = file.file_name().and_then(OsStr::to_str).unwrap_or("");
        if pattern.is_match(name) && file.is_file() && !file.is_symlink() {
            found.push(file);
        }
    }
    // Match the original per-package tree walk: collect files at the root,
    // its direct subdirectories, and one further level before pruning deeper
    // descendants.
    if depth >= 2 {
        return Ok(());
    }
    for subdirectory in directories {
        notice_files_walk(&subdirectory, depth + 1, pattern, found)?;
    }
    Ok(())
}

fn query_dpkg(path: &Path) -> Option<Provenance> {
    if which("dpkg-query").is_none() || which("dpkg").is_none() {
        return None;
    }
    let path_string = path.to_string_lossy().into_owned();
    let owner = capture_stdout(
        "dpkg",
        &["-S".into(), path_string.clone().into()],
        &format!("querying the Debian package owning {}", path.display()),
    )
    .ok()?;
    let owner = owner.trim();
    let package = owner
        .split(':')
        .next()
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if package.is_empty() {
        return None;
    }
    let fields = capture_stdout(
        "dpkg-query",
        &[
            "-W".into(),
            "-f=${Package}|${Version}|${Source}|${Homepage}\\n".into(),
            package.clone().into(),
        ],
        &format!("querying Debian package metadata for {package}"),
    )
    .unwrap_or_else(|_| format!("{package}|||"));
    let mut parts = fields.trim().split('|');
    let name = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("").to_string();
    let source = parts.next().unwrap_or("").to_string();
    let homepage = parts.next().unwrap_or("").to_string();
    let package_name = if name.is_empty() { package } else { name };
    let notices =
        notice_files(&Path::new("/usr/share/doc").join(&package_name)).unwrap_or_default();
    Some(Provenance {
        manager: Some("dpkg".to_string()),
        package: nonempty_option(&package_name),
        version: nonempty_option(&version),
        source: nonempty_option(&source),
        homepage: nonempty_option(&homepage),
        license_expression: None,
        notice_sources: notices,
    })
}

fn query_rpm(path: &Path) -> Option<Provenance> {
    which("rpm")?;
    let path_string = path.to_string_lossy().into_owned();
    let output = capture_stdout(
        "rpm",
        &[
            "-qf".into(),
            "--qf".into(),
            "%{NAME}|%{VERSION}-%{RELEASE}|%{SOURCERPM}|%{LICENSE}|%{URL}\\n".into(),
            path_string.into(),
        ],
        &format!("querying the RPM package owning {}", path.display()),
    )
    .ok()?;
    let output = output.trim();
    if output.is_empty() || output.contains("not owned") {
        return None;
    }
    let mut parts = output.split('|');
    let name = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("").to_string();
    let source = parts.next().unwrap_or("").to_string();
    let license_expression = parts.next().unwrap_or("").to_string();
    let homepage = parts.next().unwrap_or("").to_string();
    let mut notices = Vec::new();
    if !name.is_empty() {
        for directory in [
            Path::new("/usr/share/licenses").join(&name),
            Path::new("/usr/share/doc").join(&name),
        ] {
            if let Ok(mut found) = notice_files(&directory) {
                notices.append(&mut found);
            }
        }
    }
    Some(Provenance {
        manager: Some("rpm".to_string()),
        package: nonempty_option(&name),
        version: nonempty_option(&version),
        source: nonempty_option(&source),
        homepage: nonempty_option(&homepage),
        license_expression: nonempty_option(&license_expression),
        notice_sources: notices,
    })
}

fn query_provenance(path: &Path) -> Provenance {
    if let Some(result) = query_dpkg(path) {
        return result;
    }
    if let Some(result) = query_rpm(path) {
        return result;
    }
    Provenance::default()
}

fn split_file_stem_suffix(source: &Path) -> (String, String) {
    let name = source
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(index) = name.rfind('.')
        && index > 0
    {
        return (name[..index].to_string(), name[index..].to_string());
    }
    (name, String::new())
}

fn copy_notices(rootfs: &Path, soname: &str, notices: &[PathBuf]) -> Result<Vec<Value>> {
    let mut installed = Vec::new();
    if notices.is_empty() {
        return Ok(installed);
    }
    let base = rootfs.join(LICENSE_DIR).join(soname);
    for source in notices {
        let file_name = source
            .file_name()
            .ok_or_else(|| anyhow!("license notice has no filename: {}", source.display()))?;
        let mut destination = base.join(file_name);
        let (stem, suffix) = split_file_stem_suffix(source);
        let mut counter = 1;
        while destination.exists() {
            destination = base.join(format!("{stem}-{counter}{suffix}"));
            counter += 1;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, &destination).with_context(|| {
            format!(
                "failed copying license notice {} to {}",
                source.display(),
                destination.display()
            )
        })?;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o644))?;
        let installed_relative = destination
            .strip_prefix(rootfs)
            .with_context(|| {
                format!(
                    "installed license {} is outside rootfs {}",
                    destination.display(),
                    rootfs.display()
                )
            })?
            .to_string_lossy()
            .replace('\\', "/");
        installed.push(json!({
            "source": source.to_string_lossy(),
            "installed": installed_relative,
        }));
    }
    Ok(installed)
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed opening {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut result = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut result, "{byte:02x}");
    }
    Ok(result)
}

// ── layout and RUNPATH patching ────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Layout {
    private_dir: PathBuf,
    runpath: Vec<String>,
}

fn layout_for(rootfs: &Path, path: &Path, native_dir: &Path) -> Layout {
    let _ = rootfs;
    if path.parent() == native_dir.parent() {
        let name = native_dir
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Layout {
            private_dir: native_dir.to_path_buf(),
            runpath: vec![format!("$ORIGIN/{name}")],
        };
    }
    if path
        .ancestors()
        .skip(1)
        .any(|ancestor| ancestor == native_dir)
    {
        return Layout {
            private_dir: native_dir.to_path_buf(),
            runpath: vec!["$ORIGIN".to_string()],
        };
    }
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let back = relative_path(native_dir, parent);
    let runpath = if back == "." {
        vec!["$ORIGIN".to_string()]
    } else {
        vec![format!("$ORIGIN/{back}")]
    };
    Layout {
        private_dir: native_dir.to_path_buf(),
        runpath,
    }
}

fn relative_path(target: &Path, base: &Path) -> String {
    let target_components: Vec<_> = target.components().collect();
    let base_components: Vec<_> = base.components().collect();
    let mut common = 0;
    while common < target_components.len()
        && common < base_components.len()
        && target_components[common] == base_components[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_components.len() {
        parts.push("..".to_string());
    }
    for component in &target_components[common..] {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn patch_runpath(path: &Path, info: &ElfInfo, entries: &[String]) -> Result<()> {
    if info.needed.is_empty() {
        return Ok(());
    }
    let mut merged: Vec<String> = Vec::new();
    for entry in entries.iter().chain(info.runpath.iter()) {
        if !entry.is_empty() && !merged.contains(entry) {
            merged.push(entry.clone());
        }
    }
    if merged == info.runpath {
        return Ok(());
    }
    if which("patchelf").is_none() {
        bail!(
            "patchelf is required to make package-private libraries relocatable; install it in the build environment (the container recipe does)"
        );
    }
    let output = Command::new("patchelf")
        .arg("--set-rpath")
        .arg(merged.join(":"))
        .arg(path)
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("failed launching patchelf for {}", path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        if detail.is_empty() {
            bail!("failed while setting RUNPATH on {}", path.display());
        }
        bail!(
            "failed while setting RUNPATH on {}: {detail}",
            path.display()
        );
    }
    Ok(())
}

// ── assembly options and validation ────────────────────────────────────────

#[derive(Debug)]
struct Options {
    machine: Option<String>,
    baseline: Version,
    glibcxx_baseline: Option<Version>,
    libbpf_link: String,
    search_dirs: Vec<PathBuf>,
    allow_incompatible_glibc: bool,
    allow_system_libraries: Vec<String>,
    static_libbpf_license_dir: Option<PathBuf>,
    static_libbpf_version: Option<String>,
    require_static_libbpf_licenses: bool,
    metadata_path: String,
}

fn parse_string_option(value: &Value, key: &str) -> Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        other => bail!("option {key} must be a string or null, got {other}"),
    }
}

fn parse_string_array_option(value: &Value, key: &str) -> Result<Vec<String>> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => values.push(text.clone()),
                    other => bail!("option {key} entries must be strings, got {other}"),
                }
            }
            Ok(values)
        }
        other => bail!("option {key} must be an array of strings, got {other}"),
    }
}

fn parse_path_array_option(value: &Value, key: &str) -> Result<Vec<PathBuf>> {
    Ok(parse_string_array_option(value, key)?
        .into_iter()
        .map(PathBuf::from)
        .collect())
}

fn parse_bool_option(value: &Value, key: &str) -> Result<bool> {
    match value {
        Value::Null => Ok(false),
        Value::Bool(flag) => Ok(*flag),
        other => bail!("option {key} must be a boolean, got {other}"),
    }
}

fn parse_options(options: &Value) -> Result<Options> {
    let object: &Map<String, Value> = match options {
        Value::Object(map) => map,
        Value::Null => return parse_options(&json!({})),
        other => bail!("options must be a JSON object, got {other}"),
    };
    let known = [
        "machine",
        "target_glibc",
        "target_glibcxx",
        "libbpf_link",
        "search_dirs",
        "allow_incompatible_glibc",
        "allow_system_libraries",
        "static_libbpf_license_dir",
        "static_libbpf_version",
        "require_static_libbpf_licenses",
        "metadata_path",
    ];
    for key in object.keys() {
        if !known.contains(&key.as_str()) {
            bail!("unknown option: {key}");
        }
    }

    let machine = parse_string_option(object.get("machine").unwrap_or(&Value::Null), "machine")?;
    let baseline = match object.get("target_glibc") {
        None | Some(Value::Null) => parse_glibc_version_str(DEFAULT_GLIBC_BASELINE)?,
        Some(Value::String(text)) => parse_glibc_version_str(text)?,
        Some(Value::Array(_)) => {
            version_from_array(object.get("target_glibc").expect("checked above"), false)?
        }
        Some(other) => bail!("not a major.minor version: {other}"),
    };
    let glibcxx_baseline = match object.get("target_glibcxx") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(parse_glibcxx_version_str(text)?),
        Some(Value::Array(_)) => Some(version_from_array(
            object.get("target_glibcxx").expect("checked above"),
            true,
        )?),
        Some(other) => bail!("not a GLIBCXX major.minor[.patch] version: {other}"),
    };
    let libbpf_link = match object.get("libbpf_link") {
        None => "static".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => bail!("unknown libbpf link mode: None"),
        Some(other) => bail!("option libbpf_link must be a string, got {other}"),
    };
    let search_dirs = match object.get("search_dirs") {
        None => Vec::new(),
        Some(value) => parse_path_array_option(value, "search_dirs")?,
    };
    let allow_incompatible_glibc = match object.get("allow_incompatible_glibc") {
        None => false,
        Some(value) => parse_bool_option(value, "allow_incompatible_glibc")?,
    };
    let allow_system_libraries = match object.get("allow_system_libraries") {
        None => Vec::new(),
        Some(value) => parse_string_array_option(value, "allow_system_libraries")?,
    };
    let static_libbpf_license_dir = match object.get("static_libbpf_license_dir") {
        None => None,
        Some(value) => parse_string_option(value, "static_libbpf_license_dir")?.map(PathBuf::from),
    };
    let static_libbpf_version = match object.get("static_libbpf_version") {
        None => None,
        Some(value) => parse_string_option(value, "static_libbpf_version")?,
    };
    let require_static_libbpf_licenses = match object.get("require_static_libbpf_licenses") {
        None => false,
        Some(value) => parse_bool_option(value, "require_static_libbpf_licenses")?,
    };
    let metadata_path = match object.get("metadata_path") {
        None | Some(Value::Null) => METADATA_PATH.to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => bail!("option metadata_path must be a string, got {other}"),
    };

    Ok(Options {
        machine,
        baseline,
        glibcxx_baseline,
        libbpf_link,
        search_dirs,
        allow_incompatible_glibc,
        allow_system_libraries,
        static_libbpf_license_dir,
        static_libbpf_version,
        require_static_libbpf_licenses,
        metadata_path,
    })
}

fn record_static_libbpf(
    rootfs: &Path,
    license_dir: Option<&Path>,
    version: Option<&str>,
    required: bool,
) -> Result<Value> {
    let mut notices: Vec<Value> = Vec::new();
    if let Some(directory) = license_dir {
        if !directory.is_dir() {
            bail!(
                "static libbpf license directory does not exist: {}",
                directory.display()
            );
        }
        let pattern = license_name_pattern()?;
        for source in sorted_regular_files(directory)? {
            let name = source.file_name().and_then(OsStr::to_str).unwrap_or("");
            if !pattern.is_match(name) {
                continue;
            }
            let copied = copy_notices(rootfs, "libbpf", &[source])?;
            notices.extend(copied);
        }
    }
    if required && notices.is_empty() {
        bail!(
            "static libbpf is linked but no license notices were supplied. Copy LICENSE/COPYING files from the verified libbpf archive or prefix into <prefix>/licenses and pass --libbpf-license-dir (the container entry does this automatically)."
        );
    }
    Ok(json!({
        "name": "libbpf",
        "linkage": "static",
        "version": version,
        "license_files": notices,
        "notices_present": !notices.is_empty(),
    }))
}

fn private_sonames(elfs: &[ElfInfo], private_dirs: &[PathBuf]) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for info in elfs {
        if !private_dirs.iter().any(|directory| {
            info.path
                .ancestors()
                .skip(1)
                .any(|ancestor| ancestor == directory)
        }) {
            continue;
        }
        if let Some(soname) = &info.soname {
            names.insert(soname.clone());
        } else if let Some(name) = info.path.file_name().and_then(OsStr::to_str)
            && is_library_soname_filename(name)
        {
            names.insert(name.to_string());
        }
    }
    names
        .into_iter()
        .filter(|name| !glibc_family(name))
        .collect()
}

fn is_library_soname_filename(name: &str) -> bool {
    if !name.starts_with("lib") {
        return false;
    }
    let Some(index) = name.find(".so") else {
        return false;
    };
    let prefix = &name[3..index];
    if prefix.is_empty() || prefix.contains('/') {
        return false;
    }
    let rest = &name[index + 3..];
    rest.is_empty() || rest.starts_with('.')
}

fn elf_summary(rootfs: &Path, elfs: &[ElfInfo], private_dirs: &[PathBuf]) -> Result<Vec<Value>> {
    let mut summary = Vec::with_capacity(elfs.len());
    for info in elfs {
        let relative = info
            .path
            .strip_prefix(rootfs)
            .unwrap_or(&info.path)
            .to_string_lossy()
            .replace('\\', "/");
        let is_private = private_dirs.iter().any(|directory| {
            info.path
                .ancestors()
                .skip(1)
                .any(|ancestor| ancestor == directory)
        });
        summary.push(json!({
            "path": relative,
            "machine": info.machine,
            "type": info.elf_type,
            "private": is_private,
            "needed": info.needed,
            "runpath": info.runpath,
            "max_glibc": format_version(info.max_glibc().as_deref()),
            "max_glibcxx": format_version(info.max_glibcxx().as_deref()),
            "relr": info.relr,
        }));
    }
    Ok(summary)
}

struct ValidationParameters<'a> {
    expected_machine: &'a str,
    baseline: &'a [u64],
    glibcxx_baseline: Option<&'a [u64]>,
    libbpf_link: &'a str,
    allow_system_libraries: &'a [String],
    native_dir: &'a Path,
    private_dirs: &'a [PathBuf],
}

#[derive(Debug, Default)]
struct ValidationReport {
    fatal: Vec<String>,
    incompatible: Vec<String>,
}

fn validate(
    rootfs: &Path,
    elfs: &[ElfInfo],
    parameters: &ValidationParameters<'_>,
) -> Result<ValidationReport> {
    let mut fatal = Vec::new();
    let mut incompatible = Vec::new();
    let sandbox = rootfs.join("usr/libexec/neu-box/neu-box-sandbox");
    let mut sandbox_seen = false;

    for info in elfs {
        let relative = info
            .path
            .strip_prefix(rootfs)
            .unwrap_or(&info.path)
            .to_string_lossy()
            .replace('\\', "/");
        if info.machine == "Linux BPF" {
            continue;
        }
        if info.machine != parameters.expected_machine {
            fatal.push(format!(
                "{relative}: machine {} does not match the package architecture {}",
                py_repr(&info.machine),
                py_repr(parameters.expected_machine)
            ));
            continue;
        }
        if !info.machine.starts_with("AArch64")
            && !info.machine.starts_with("Advanced Micro Devices")
        {
            continue;
        }
        if info.elf_class != "ELF64" || !info.data.contains("little endian") {
            fatal.push(format!(
                "{relative}: expected ELF64 little-endian, got {}/{}",
                info.elf_class, info.data
            ));
        }
        let baseline_version = parameters.baseline.to_vec();
        if let Some(maximum) = info.max_glibc()
            && maximum > baseline_version
        {
            let max_text = format_version(Some(&maximum)).unwrap_or_default();
            let baseline_text = format_version(Some(parameters.baseline)).unwrap_or_default();
            incompatible.push(format!(
                "{relative}: requires GLIBC_{max_text}, newer than the declared glibc {baseline_text} baseline"
            ));
        }
        if info.relr && baseline_version < vec![2, 36] {
            incompatible.push(format!(
                "{relative}: uses DT_RELR, which needs a glibc 2.36 loader"
            ));
        }
        if info.path == sandbox {
            sandbox_seen = true;
            let dynamic_libbpf = info.needed.iter().any(|name| name.starts_with("libbpf.so"));
            if parameters.libbpf_link == "static" && dynamic_libbpf {
                fatal.push(
                    "native sandbox still has a dynamic libbpf dependency; build it with --libbpf static / a libbpf.a"
                        .to_string(),
                );
            }
            if parameters.libbpf_link == "dynamic" && !dynamic_libbpf {
                fatal.push(
                    "native sandbox is statically linked against libbpf but the build requested --libbpf-link dynamic"
                        .to_string(),
                );
            }
        }
        validate_closure(rootfs, info, &relative, parameters, &mut fatal)?;
        validate_glibcxx(rootfs, info, &relative, parameters, &mut fatal);
    }

    if !sandbox_seen {
        fatal.push("native sandbox executable is missing from the payload".to_string());
    }

    for directory in parameters.private_dirs {
        if directory != parameters.native_dir && !directory.exists() {
            continue;
        }
        if !directory.exists() {
            continue;
        }
        for path in sorted_regular_files(directory)? {
            let relative = path
                .strip_prefix(rootfs)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            if glibc_family(name) {
                fatal.push(format!(
                    "system glibc/loader library is bundled privately: {relative}"
                ));
            }
            let metadata = fs::metadata(&path)?;
            let mode = metadata.permissions().mode() & 0o7777;
            if mode & 0o022 != 0 {
                fatal.push(format!(
                    "private library is group/world writable: {relative} ({mode:o})"
                ));
            }
        }
    }
    Ok(ValidationReport {
        fatal,
        incompatible,
    })
}

fn validate_closure(
    rootfs: &Path,
    info: &ElfInfo,
    relative: &str,
    parameters: &ValidationParameters<'_>,
    fatal: &mut Vec<String>,
) -> Result<()> {
    let layout = layout_for(rootfs, &info.path, parameters.native_dir);
    for entry in info.runpath.iter().chain(info.rpath.iter()) {
        if !entry.starts_with("$ORIGIN") {
            fatal.push(format!(
                "{relative}: RUNPATH entry {} is not $ORIGIN-relative",
                py_repr(entry)
            ));
        }
    }
    for soname in &info.needed {
        if glibc_family(soname) {
            continue;
        }
        if parameters.allow_system_libraries.contains(soname) {
            continue;
        }
        if parameters.libbpf_link == "dynamic" && soname.starts_with("libbpf.so") {
            continue;
        }
        let resolved = resolve_runpath(rootfs, info, soname);
        match resolved {
            None => {
                let expected = layout.private_dir.join(soname);
                if expected.is_file() {
                    let expected_relative = expected
                        .strip_prefix(rootfs)
                        .unwrap_or(&expected)
                        .to_string_lossy()
                        .replace('\\', "/");
                    fatal.push(format!(
                        "{relative}: {soname} is present in {expected_relative} but is not reachable through this ELF's $ORIGIN RUNPATH"
                    ));
                } else {
                    fatal.push(format!(
                        "{relative}: missing dependency closure for {}",
                        py_repr(soname)
                    ));
                }
            }
            Some(resolved) => {
                if !expected_machine_compatible(&resolved) {
                    fatal.push(format!(
                        "{relative}: dependency {} resolves outside the ELF architecture: {}",
                        py_repr(soname),
                        resolved.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_glibcxx(
    rootfs: &Path,
    info: &ElfInfo,
    relative: &str,
    parameters: &ValidationParameters<'_>,
    fatal: &mut Vec<String>,
) {
    let Some(maximum) = info.max_glibcxx() else {
        return;
    };
    let maximum_text = format_version(Some(&maximum)).unwrap_or_default();
    if parameters
        .allow_system_libraries
        .iter()
        .any(|name| name == "libstdc++.so.6")
    {
        if let Some(baseline) = parameters.glibcxx_baseline {
            let baseline_version = baseline.to_vec();
            if maximum > baseline_version {
                let baseline_text = format_version(Some(baseline)).unwrap_or_default();
                fatal.push(format!(
                    "{relative}: requires GLIBCXX_{maximum_text} from the system libstdc++, newer than {baseline_text}"
                ));
            }
        }
        return;
    }
    let layout = layout_for(rootfs, &info.path, parameters.native_dir);
    if layout.private_dir.join("libstdc++.so.6").is_file() {
        return;
    }
    fatal.push(format!(
        "{relative}: requires GLIBCXX_{maximum_text} but no private libstdc++.so.6 is shipped; the C++ runtime must travel with the package"
    ));
}

fn expected_machine_compatible(path: &Path) -> bool {
    match read_elf(path) {
        Ok(info) => matches!(
            info.machine.as_str(),
            "AArch64" | "Advanced Micro Devices X86-64" | "Linux BPF"
        ),
        Err(_) => false,
    }
}

fn resolve_runpath(rootfs: &Path, info: &ElfInfo, soname: &str) -> Option<PathBuf> {
    let rootfs_canonical = fs::canonicalize(rootfs).unwrap_or_else(|_| rootfs.to_path_buf());
    for entry in &info.runpath {
        let Some(rest) = entry.strip_prefix("$ORIGIN") else {
            continue;
        };
        let suffix = rest.trim_start_matches('/');
        let parent = info.path.parent().unwrap_or_else(|| Path::new(""));
        let directory = if suffix.is_empty() {
            parent.to_path_buf()
        } else {
            parent.join(suffix)
        };
        let candidate = directory.join(soname);
        if !candidate.is_file() {
            continue;
        }
        let resolved = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(_) => continue,
        };
        if resolved.strip_prefix(&rootfs_canonical).is_err() {
            continue;
        }
        return Some(resolved);
    }
    None
}

// ── public assembly API ────────────────────────────────────────────────────

/// Assemble a portable Rust runtime rootfs.
///
/// `options` accepts the original `assemble_portable_runtime` keyword keys:
/// `machine`, `target_glibc`, `target_glibcxx`, `libbpf_link`, `search_dirs`,
/// `allow_incompatible_glibc`, `allow_system_libraries`,
/// `static_libbpf_license_dir`, `static_libbpf_version`,
/// `require_static_libbpf_licenses`, and `metadata_path`.
///
/// The returned metadata has the same shape as the original Python assembler
/// and is also written to `portable-runtime.json` (or `metadata_path`).
pub fn assemble(rootfs: &Path, options: &Value) -> Result<Value> {
    let options = parse_options(options)?;
    if options.libbpf_link != "static" && options.libbpf_link != "dynamic" {
        bail!("unknown libbpf link mode: {}", options.libbpf_link);
    }
    let machine_name = options.machine.clone().unwrap_or_else(current_machine);
    let expected = expected_machine_from_name(&machine_name)?;
    let baseline = options.baseline.clone();
    let glibcxx_baseline = options.glibcxx_baseline.clone();
    let native_dir = rootfs.join(PRIVATE_LIBRARY_DIR);
    fs::create_dir_all(&native_dir).with_context(|| {
        format!(
            "failed creating private library directory {}",
            native_dir.display()
        )
    })?;
    fs::set_permissions(&native_dir, fs::Permissions::from_mode(0o755))?;
    fs::create_dir_all(rootfs.join(LICENSE_DIR))?;

    let mut directories = options.search_dirs.clone();
    directories.extend(library_dirs_from_environment());
    let cache = system_library_cache()?;
    let private_dirs = vec![native_dir.clone()];

    let mut copied: Vec<Value> = Vec::new();
    let mut seen_private: HashSet<(PathBuf, String)> = HashSet::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::from(walk_elfs(rootfs)?);
    let mut processed: HashSet<PathBuf> = HashSet::new();
    while let Some(path) = queue.pop_front() {
        if !processed.insert(path.clone()) {
            continue;
        }
        let info = read_elf(&path)?;
        let layout = layout_for(rootfs, &path, &native_dir);
        for soname in &info.needed {
            if glibc_family(soname) {
                continue;
            }
            if layout.private_dir.join(soname).is_file() {
                continue;
            }
            if options.allow_system_libraries.contains(soname) {
                continue;
            }
            if options.libbpf_link == "dynamic" && soname.starts_with("libbpf.so") {
                continue;
            }
            let key = (layout.private_dir.clone(), soname.clone());
            if !seen_private.insert(key) {
                continue;
            }
            let source = find_library(soname, &directories, &cache)?;
            let destination = layout.private_dir.join(soname);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&source, &destination).with_context(|| {
                format!(
                    "failed copying library {} to {}",
                    source.display(),
                    destination.display()
                )
            })?;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o644))?;
            let source_info = read_elf(&destination)?;
            if glibc_family(soname) || source_info.soname.as_deref().is_some_and(glibc_family) {
                let _ = fs::remove_file(&destination);
                bail!(
                    "refusing to bundle system glibc/loader library {} from {}",
                    py_repr(soname),
                    source.display()
                );
            }
            patch_runpath(&destination, &source_info, &["$ORIGIN".to_string()])?;
            let mut provenance = query_provenance(&source);
            let notices = copy_notices(rootfs, soname, &provenance.notice_sources)?;
            provenance.notice_sources.clear();
            let needed_by = path
                .strip_prefix(rootfs)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            copied.push(json!({
                "soname": soname,
                "source": source.to_string_lossy(),
                "sha256": sha256(&destination)?,
                "needed_by": [needed_by],
                "provenance": provenance.to_json(),
                "notice_files": notices,
                "max_glibc": format_version(source_info.max_glibc().as_deref()),
                "max_glibcxx": format_version(source_info.max_glibcxx().as_deref()),
            }));
            queue.push_back(destination);
        }
        patch_runpath(&path, &info, &layout.runpath)?;
    }

    let elfs: Vec<ElfInfo> = walk_elfs(rootfs)?
        .into_iter()
        .map(|path| read_elf(&path))
        .collect::<Result<Vec<_>>>()?;
    let parameters = ValidationParameters {
        expected_machine: &expected,
        baseline: &baseline,
        glibcxx_baseline: glibcxx_baseline.as_deref(),
        libbpf_link: &options.libbpf_link,
        allow_system_libraries: &options.allow_system_libraries,
        native_dir: &native_dir,
        private_dirs: &private_dirs,
    };
    let report = validate(rootfs, &elfs, &parameters)?;
    if !report.fatal.is_empty() {
        bail!(
            "package payload is not portable:\n  - {}",
            report.fatal.join("\n  - ")
        );
    }
    if !report.incompatible.is_empty() && !options.allow_incompatible_glibc {
        bail!(
            "package payload exceeds the declared glibc {} baseline:\n  - {}\nBuild in the glibc-baseline container, or pass --allow-incompatible-glibc for a development-only package that is marked as not portable.",
            format_version(Some(&baseline)).unwrap_or_default(),
            report.incompatible.join("\n  - ")
        );
    }

    let static_libbpf = if options.libbpf_link == "static" {
        Some(record_static_libbpf(
            rootfs,
            options.static_libbpf_license_dir.as_deref(),
            options.static_libbpf_version.as_deref(),
            options.require_static_libbpf_licenses,
        )?)
    } else {
        None
    };
    let private_sonames = private_sonames(&elfs, &private_dirs);
    let portability = report.incompatible.is_empty();
    let static_linkage = match static_libbpf {
        Some(value) => json!({ "libbpf": value }),
        None => json!({}),
    };
    let metadata = json!({
        "schema": 1,
        "portable": portability,
        "target": {
            "architecture": machine_name,
            "elf_machine": expected,
            "glibc": format_version(Some(&baseline)),
            "glibcxx": format_version(glibcxx_baseline.as_deref()),
            "libbpf": options.libbpf_link,
        },
        "private_library_dir": format!("/{PRIVATE_LIBRARY_DIR}"),
        "license_dir": format!("/{LICENSE_DIR}"),
        "private_sonames": private_sonames,
        "libraries": copied,
        "static_linkage": static_linkage,
        "elfs": elf_summary(rootfs, &elfs, &private_dirs)?,
        "incompatibilities": report.incompatible,
        "violations": report.fatal,
    });
    let target = rootfs.join(&options.metadata_path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(&target)
        .with_context(|| format!("failed writing metadata {}", target.display()))?;
    let serialized = serde_json::to_string_pretty(&metadata)?;
    file.write_all(serialized.as_bytes())?;
    file.write_all(b"\n")?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
    Ok(metadata)
}

/// Make a development override obvious in the artifact filename/version.
pub fn mark_unportable_release(release: &str) -> String {
    if release.ends_with(".unportable") {
        release.to_string()
    } else {
        format!("{release}.unportable")
    }
}

/// The portable-runtime subset recorded in a package manifest.
pub fn metadata_for_manifest(metadata: &Value) -> Value {
    json!({
        "portable": metadata["portable"],
        "architecture": metadata["target"]["architecture"],
        "glibc": metadata["target"]["glibc"],
        "glibcxx": metadata["target"]["glibcxx"],
        "libbpf": metadata["target"]["libbpf"],
        "private_library_dir": metadata["private_library_dir"],
        "private_sonames": metadata["private_sonames"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn elf(
        path: &Path,
        needed: &[&str],
        runpath: &[&str],
        glibc: &[&str],
        glibcxx: &[&str],
        soname: Option<&str>,
        machine: Option<&str>,
        relr: bool,
    ) -> ElfInfo {
        ElfInfo {
            path: path.to_path_buf(),
            elf_class: "ELF64".to_string(),
            data: "2's complement, little endian".to_string(),
            machine: machine
                .map(str::to_string)
                .unwrap_or_else(|| expected_machine(None).expect("supported host arch")),
            elf_type: "DYN (Position-Independent Executable file)".to_string(),
            soname: soname.map(str::to_string),
            needed: needed.iter().map(|value| value.to_string()).collect(),
            runpath: runpath.iter().map(|value| value.to_string()).collect(),
            rpath: Vec::new(),
            glibc_versions: glibc.iter().map(|value| value.to_string()).collect(),
            glibcxx_versions: glibcxx.iter().map(|value| value.to_string()).collect(),
            cxxabi_versions: BTreeSet::new(),
            relr,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_context(
        rootfs: &Path,
        elfs: &[ElfInfo],
        baseline: &[u64],
        glibcxx_baseline: Option<&[u64]>,
        libbpf_link: &str,
        allow_system_libraries: &[String],
        native_dir: &Path,
        private_dirs: &[PathBuf],
    ) -> ValidationReport {
        let expected = expected_machine(None).expect("supported host arch");
        validate(
            rootfs,
            elfs,
            &ValidationParameters {
                expected_machine: &expected,
                baseline,
                glibcxx_baseline,
                libbpf_link,
                allow_system_libraries,
                native_dir,
                private_dirs,
            },
        )
        .expect("validate")
    }

    #[test]
    fn reads_current_test_executable_elf_metadata() {
        let executable = std::env::current_exe().expect("current test executable");
        let info = read_elf(&executable).expect("parse test executable ELF");
        assert_eq!(info.elf_class, "ELF64");
        assert_eq!(
            info.machine,
            expected_machine(None).expect("supported host arch")
        );
        assert!(!info.needed.is_empty());
        assert!(info.max_glibc().is_some());
    }

    #[test]
    fn version_parsing_and_glibc_family() {
        assert_eq!(parse_glibc_version_str("2.31").unwrap(), vec![2, 31]);
        assert_eq!(parse_glibc_version_str(" 2.31 ").unwrap(), vec![2, 31]);
        assert!(parse_glibc_version_str("2").is_err());
        assert_eq!(parse_glibcxx_version_str("3.4.28").unwrap(), vec![3, 4, 28]);
        assert!(parse_glibcxx_version_str("3").is_err());
        assert_eq!(parse_symbol_version("GLIBC_2.2.5"), vec![2, 2, 5]);
        assert_eq!(parse_symbol_version("GLIBCXX_3.4.30"), vec![3, 4, 30]);
        assert!(glibc_family("libc.so.6"));
        assert!(glibc_family("ld-linux-aarch64.so.1"));
        assert!(glibc_family("libnss_files.so.2"));
        assert!(!glibc_family("libz.so.1"));
        assert_eq!(mark_unportable_release("42"), "42.unportable");
        assert_eq!(mark_unportable_release("42.unportable"), "42.unportable");
    }

    #[test]
    fn validation_rejects_symbol_version_above_baseline() {
        let rootfs = tempfile::tempdir().unwrap();
        let sandbox = rootfs.path().join("usr/libexec/neu-box/neu-box-sandbox");
        fs::create_dir_all(sandbox.parent().unwrap()).unwrap();
        fs::write(&sandbox, b"x").unwrap();
        let libpython = rootfs
            .path()
            .join("usr/libexec/neu-box/neuboxd/_internal/libpython3.11.so.1.0");
        fs::create_dir_all(libpython.parent().unwrap()).unwrap();
        fs::write(&libpython, b"x").unwrap();
        let private = rootfs.path().join(PRIVATE_LIBRARY_DIR);
        let report = validate_context(
            rootfs.path(),
            &[
                elf(
                    &sandbox,
                    &["libc.so.6"],
                    &["$ORIGIN/lib"],
                    &[],
                    &[],
                    None,
                    None,
                    false,
                ),
                elf(
                    &libpython,
                    &["libc.so.6"],
                    &["$ORIGIN", "$ORIGIN/.."],
                    &["GLIBC_2.17", "GLIBC_2.38"],
                    &[],
                    Some("libpython3.11.so.1.0"),
                    None,
                    false,
                ),
            ],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(report.fatal.is_empty(), "{:?}", report.fatal);
        assert!(
            report
                .incompatible
                .iter()
                .any(|problem| problem.contains("libpython3.11.so.1.0")
                    && problem.contains("GLIBC_2.38")),
            "{:?}",
            report.incompatible
        );
    }

    #[test]
    fn validation_rejects_dt_relr_below_glibc_236() {
        let rootfs = tempfile::tempdir().unwrap();
        let sandbox = rootfs.path().join("usr/libexec/neu-box/neu-box-sandbox");
        fs::create_dir_all(sandbox.parent().unwrap()).unwrap();
        fs::write(&sandbox, b"x").unwrap();
        let private = rootfs.path().join(PRIVATE_LIBRARY_DIR);
        let report = validate_context(
            rootfs.path(),
            &[elf(&sandbox, &[], &[], &[], &[], None, None, true)],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            report
                .incompatible
                .iter()
                .any(|problem| problem.contains("DT_RELR")),
            "{:?}",
            report.incompatible
        );
    }

    #[test]
    fn validation_checks_closure_runpaths_and_architecture() {
        let rootfs = tempfile::tempdir().unwrap();
        let private = rootfs.path().join(PRIVATE_LIBRARY_DIR);
        fs::create_dir_all(&private).unwrap();
        let sandbox = rootfs.path().join("usr/libexec/neu-box/neu-box-sandbox");
        fs::create_dir_all(sandbox.parent().unwrap()).unwrap();
        fs::write(&sandbox, b"x").unwrap();

        let missing = validate_context(
            rootfs.path(),
            &[elf(
                &sandbox,
                &["libelf.so.1"],
                &["$ORIGIN/lib"],
                &[],
                &[],
                None,
                None,
                false,
            )],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            missing
                .fatal
                .iter()
                .any(|problem| problem.contains("missing dependency closure for 'libelf.so.1'")),
            "{:?}",
            missing.fatal
        );

        fs::write(private.join("libelf.so.1"), b"x").unwrap();
        let unreachable = validate_context(
            rootfs.path(),
            &[elf(
                &sandbox,
                &["libelf.so.1"],
                &["$ORIGIN"],
                &[],
                &[],
                None,
                None,
                false,
            )],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            unreachable
                .fatal
                .iter()
                .any(|problem| problem.contains("not reachable")),
            "{:?}",
            unreachable.fatal
        );

        let absolute = validate_context(
            rootfs.path(),
            &[elf(
                &sandbox,
                &["libc.so.6"],
                &["/usr/lib"],
                &[],
                &[],
                None,
                None,
                false,
            )],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            absolute
                .fatal
                .iter()
                .any(|problem| problem.contains("not $ORIGIN-relative")),
            "{:?}",
            absolute.fatal
        );
    }

    #[test]
    fn validation_rejects_bundled_glibc_and_writable_private_libs() {
        let rootfs = tempfile::tempdir().unwrap();
        let private = rootfs.path().join(PRIVATE_LIBRARY_DIR);
        fs::create_dir_all(&private).unwrap();
        fs::write(private.join("libc.so.6"), b"x").unwrap();
        let writable = private.join("libelf.so.1");
        fs::write(&writable, b"x").unwrap();
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o666)).unwrap();
        let sandbox = rootfs.path().join("usr/libexec/neu-box/neu-box-sandbox");
        fs::create_dir_all(sandbox.parent().unwrap()).unwrap();
        fs::write(&sandbox, b"x").unwrap();
        let report = validate_context(
            rootfs.path(),
            &[elf(
                &sandbox,
                &[],
                &["$ORIGIN/lib"],
                &[],
                &[],
                None,
                None,
                false,
            )],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            report
                .fatal
                .iter()
                .any(|problem| problem.contains("glibc/loader")),
            "{:?}",
            report.fatal
        );
        assert!(
            report
                .fatal
                .iter()
                .any(|problem| problem.contains("group/world writable")),
            "{:?}",
            report.fatal
        );
    }

    #[test]
    fn validation_checks_libbpf_mismatch_and_cxx_runtime() {
        let rootfs = tempfile::tempdir().unwrap();
        let private = rootfs.path().join(PRIVATE_LIBRARY_DIR);
        let sandbox = rootfs.path().join("usr/libexec/neu-box/neu-box-sandbox");
        let dynamic = elf(
            &sandbox,
            &["libbpf.so.1"],
            &["$ORIGIN/lib"],
            &[],
            &[],
            None,
            None,
            false,
        );
        let static_report = validate_context(
            rootfs.path(),
            std::slice::from_ref(&dynamic),
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            static_report
                .fatal
                .iter()
                .any(|problem| problem.contains("dynamic libbpf")),
            "{:?}",
            static_report.fatal
        );
        let dynamic_report = validate_context(
            rootfs.path(),
            &[dynamic],
            &[2, 31],
            None,
            "dynamic",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            dynamic_report.fatal.is_empty(),
            "{:?}",
            dynamic_report.fatal
        );

        let cxx = elf(
            &sandbox,
            &["libc.so.6"],
            &["$ORIGIN/lib"],
            &[],
            &["GLIBCXX_3.4.29"],
            None,
            None,
            false,
        );
        let missing = validate_context(
            rootfs.path(),
            std::slice::from_ref(&cxx),
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            missing
                .fatal
                .iter()
                .any(|problem| problem.contains("private libstdc++.so.6")),
            "{:?}",
            missing.fatal
        );
        fs::create_dir_all(&private).unwrap();
        fs::write(private.join("libstdc++.so.6"), b"x").unwrap();
        let present = validate_context(
            rootfs.path(),
            std::slice::from_ref(&cxx),
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(present.fatal.is_empty(), "{:?}", present.fatal);

        let system = validate_context(
            rootfs.path(),
            &[cxx],
            &[2, 31],
            Some(&[3, 4, 28]),
            "static",
            &["libstdc++.so.6".to_string()],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            system
                .fatal
                .iter()
                .any(|problem| problem.contains("GLIBCXX_3.4.29")),
            "{:?}",
            system.fatal
        );
    }

    #[test]
    fn validation_rejects_machine_mismatch_and_missing_sandbox() {
        let rootfs = tempfile::tempdir().unwrap();
        let private = rootfs.path().join(PRIVATE_LIBRARY_DIR);
        let sandbox = rootfs.path().join("usr/libexec/neu-box/neu-box-sandbox");
        let other_machine = if expected_machine(None).unwrap() == "AArch64" {
            "Advanced Micro Devices X86-64"
        } else {
            "AArch64"
        };
        let wrong = elf(
            &sandbox,
            &[],
            &[],
            &[],
            &[],
            None,
            Some(other_machine),
            false,
        );
        let mismatch = validate_context(
            rootfs.path(),
            &[wrong],
            &[2, 31],
            None,
            "static",
            &[],
            &private,
            std::slice::from_ref(&private),
        );
        assert!(
            mismatch
                .fatal
                .iter()
                .any(|problem| problem.contains("does not match the package architecture")),
            "{:?}",
            mismatch.fatal
        );
        assert!(
            mismatch
                .fatal
                .iter()
                .any(|problem| problem.contains("native sandbox executable is missing")),
            "{:?}",
            mismatch.fatal
        );
    }
}
