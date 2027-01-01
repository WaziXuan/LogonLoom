//! Native Windows process resource limits: CPU priority, EcoQoS efficiency mode,
//! Disk I/O priority, CPU affinity, safe companion-process matching, non-killing
//! tracking Job Objects, and related-process detection helpers.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use windows::core::{w, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
    ERROR_MORE_DATA, ERROR_NOT_SUPPORTED, HANDLE,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT,
    JOB_OBJECT_LIMIT_AFFINITY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PRIORITY_CLASS,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, RelationProcessorCore, GROUP_AFFINITY,
    PROCESSOR_RELATIONSHIP,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetActiveProcessorGroupCount, GetCurrentProcess, GetPriorityClass,
    GetProcessAffinityMask, GetProcessId, GetProcessInformation, GetProcessTimes, OpenEventW,
    OpenProcess, ProcessPowerThrottling, QueryFullProcessImageNameW, SetEvent, SetPriorityClass,
    SetProcessAffinityMask, SetProcessInformation, ABOVE_NORMAL_PRIORITY_CLASS,
    BELOW_NORMAL_PRIORITY_CLASS, EVENT_MODIFY_STATE, HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, PROCESS_CREATION_FLAGS, PROCESS_NAME_WIN32,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
    REALTIME_PRIORITY_CLASS,
};

use crate::core::{self, procs, t};
use crate::orchestrate::{self, Group, ManagedConfig, ManagedItem};
use crate::tf;

// ---------------------------------------------------------------- data model

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LimitPreset {
    #[default]
    None,
    /// Equivalent to: Idle + efficiency_mode=true + VeryLow I/O + SingleCore
    BackgroundSaver,
    Custom,
}

impl LimitPreset {
    pub fn code(self) -> u8 {
        match self {
            LimitPreset::None => 0,
            LimitPreset::BackgroundSaver => 1,
            LimitPreset::Custom => 2,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            LimitPreset::None => t("不限制", "Default"),
            LimitPreset::BackgroundSaver => t("后台节能", "Background saver"),
            LimitPreset::Custom => t("自定义", "Custom"),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CpuPriority {
    #[default]
    Default,
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
}

impl CpuPriority {
    pub fn is_default(&self) -> bool {
        *self == CpuPriority::Default
    }
    pub fn code(self) -> u8 {
        match self {
            CpuPriority::Default => 0,
            CpuPriority::Idle => 1,
            CpuPriority::BelowNormal => 2,
            CpuPriority::Normal => 3,
            CpuPriority::AboveNormal => 4,
            CpuPriority::High => 5,
        }
    }
    pub fn to_win32_class(self) -> Option<PROCESS_CREATION_FLAGS> {
        match self {
            CpuPriority::Default => None,
            CpuPriority::Idle => Some(IDLE_PRIORITY_CLASS),
            CpuPriority::BelowNormal => Some(BELOW_NORMAL_PRIORITY_CLASS),
            CpuPriority::Normal => Some(NORMAL_PRIORITY_CLASS),
            CpuPriority::AboveNormal => Some(ABOVE_NORMAL_PRIORITY_CLASS),
            CpuPriority::High => Some(HIGH_PRIORITY_CLASS),
        }
    }
    pub fn from_win32_class(raw: u32) -> Option<CpuPriority> {
        match raw {
            x if x == IDLE_PRIORITY_CLASS.0 => Some(CpuPriority::Idle),
            x if x == BELOW_NORMAL_PRIORITY_CLASS.0 => Some(CpuPriority::BelowNormal),
            x if x == NORMAL_PRIORITY_CLASS.0 => Some(CpuPriority::Normal),
            x if x == ABOVE_NORMAL_PRIORITY_CLASS.0 => Some(CpuPriority::AboveNormal),
            x if x == HIGH_PRIORITY_CLASS.0 => Some(CpuPriority::High),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            CpuPriority::Default => t("系统默认", "System default"),
            CpuPriority::Idle => t("空闲", "Idle"),
            CpuPriority::BelowNormal => t("低于正常", "Below normal"),
            CpuPriority::Normal => t("正常", "Normal"),
            CpuPriority::AboveNormal => t("高于正常", "Above normal"),
            CpuPriority::High => t("高", "High"),
        }
    }
    pub fn is_above_normal(self) -> bool {
        matches!(self, CpuPriority::AboveNormal | CpuPriority::High)
    }
}

/// Human-readable name of a raw Win32 priority class for JSON / diagnostics.
pub fn win32_priority_name(raw: u32) -> &'static str {
    match raw {
        x if x == IDLE_PRIORITY_CLASS.0 => "Idle",
        x if x == BELOW_NORMAL_PRIORITY_CLASS.0 => "BelowNormal",
        x if x == NORMAL_PRIORITY_CLASS.0 => "Normal",
        x if x == ABOVE_NORMAL_PRIORITY_CLASS.0 => "AboveNormal",
        x if x == HIGH_PRIORITY_CLASS.0 => "High",
        x if x == REALTIME_PRIORITY_CLASS.0 => "Realtime",
        _ => "Unknown",
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum IoPriority {
    #[default]
    Default,
    Low,     // ProcessIoPriority = 1
    VeryLow, // ProcessIoPriority = 0
}

impl IoPriority {
    pub fn is_default(&self) -> bool {
        *self == IoPriority::Default
    }
    pub fn code(self) -> u8 {
        match self {
            IoPriority::Default => 0,
            IoPriority::Low => 1,
            IoPriority::VeryLow => 2,
        }
    }
    /// Win32 `ProcessIoPriority` integer to write. Never emits >= 3 (`High`).
    pub fn to_nt_value(self) -> Option<u32> {
        match self {
            IoPriority::Default => None,
            IoPriority::Low => Some(IO_PRIORITY_LOW),
            IoPriority::VeryLow => Some(IO_PRIORITY_VERY_LOW),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            IoPriority::Default => t("系统默认", "System default"),
            IoPriority::Low => t("低", "Low"),
            IoPriority::VeryLow => t("极低", "Very low"),
        }
    }
}

pub fn nt_io_priority_name(raw: u32) -> &'static str {
    match raw {
        0 => "VeryLow",
        1 => "Low",
        2 => "Normal",
        3 => "High",
        4 => "Critical",
        _ => "Unknown",
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(tag = "mode", content = "mask")]
pub enum CpuAffinity {
    #[default]
    All,
    /// Hybrid CPU: all lowest EfficiencyClass cores; homogeneous CPU: last max(1, cores/4) physical cores.
    EfficiencyCores,
    /// Hybrid CPU: highest single E-core; homogeneous CPU: highest single logical core of the tail group.
    SingleCore,
    /// Custom 64-bit Processor Group 0 mask, intersected with `system_mask` at runtime.
    Mask(u64),
}

impl CpuAffinity {
    pub fn is_all(&self) -> bool {
        *self == CpuAffinity::All
    }
    pub fn mode_code(&self) -> u8 {
        match self {
            CpuAffinity::All => 0,
            CpuAffinity::EfficiencyCores => 1,
            CpuAffinity::SingleCore => 2,
            CpuAffinity::Mask(_) => 3,
        }
    }
    pub fn raw_mask(&self) -> u64 {
        match self {
            CpuAffinity::Mask(m) => *m,
            _ => 0,
        }
    }
}

fn yes() -> bool {
    true
}
fn is_true(v: &bool) -> bool {
    *v
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct ResourceLimits {
    pub preset: LimitPreset,
    #[serde(skip_serializing_if = "CpuPriority::is_default")]
    pub priority: CpuPriority,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub efficiency_mode: bool,
    #[serde(skip_serializing_if = "IoPriority::is_default")]
    pub io_priority: IoPriority,
    #[serde(skip_serializing_if = "CpuAffinity::is_all")]
    pub affinity: CpuAffinity,
    /// Track multi-level child process tree (Job Object + PPID/CreateTime chain), default true.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub include_children: bool,
    /// Match companion processes under the same install directory subtree (guarded by `is_safe_install_dir`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_install_dir: bool,
    /// Explicit extra companion process names or full paths (e.g. `["OneDrive.Sync.Service.exe"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_processes: Vec<String>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        ResourceLimits {
            preset: LimitPreset::None,
            priority: CpuPriority::Default,
            efficiency_mode: false,
            io_priority: IoPriority::Default,
            affinity: CpuAffinity::All,
            include_children: true,
            include_install_dir: false,
            extra_processes: vec![],
        }
    }
}

impl ResourceLimits {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub fn resolve(&self, topo: &CpuTopology) -> Option<EffectivePolicy> {
        resolve_policy(self, topo)
    }
    pub fn is_effective_for(&self, topo: &CpuTopology) -> bool {
        resolve_policy(self, topo).is_some()
    }
    pub fn is_effective(&self) -> bool {
        self.is_effective_for(topology())
    }
    /// Validate user-edited fields before saving `managed.json`.
    pub fn validate(&self, item_name: &str) -> Vec<String> {
        let mut errs = vec![];
        if self.preset == LimitPreset::Custom && matches!(self.affinity, CpuAffinity::Mask(0)) {
            errs.push(tf!(
                "“{}”的自定义 CPU 核心掩码不能全空。",
                "“{}” has an empty custom CPU core mask.",
                item_name
            ));
        }
        for raw in &self.extra_processes {
            let s = raw.trim();
            if s.is_empty() || s.encode_utf16().count() > 400 || s.chars().any(|c| c.is_control()) {
                errs.push(tf!(
                    "“{}”包含无效的附加进程名称。",
                    "“{}” has an invalid extra process entry.",
                    item_name
                ));
                continue;
            }
            let is_path = s.contains(['\\', '/']);
            if is_path {
                let expanded = core::expand_env(s);
                if normalize_local_path_pure(&expanded, false).is_none() {
                    errs.push(tf!(
                        "“{}”包含无效的附加进程路径“{}”。",
                        "“{}” has an invalid extra process path “{}”.",
                        item_name,
                        s
                    ));
                    continue;
                }
            }
            if is_critical_process(s) {
                errs.push(tf!(
                    "“{}”不能将系统关键进程“{}”加入限制。",
                    "“{}” cannot add critical system process “{}” to limits.",
                    item_name,
                    s
                ));
                continue;
            }
            if !is_path && is_generic_host_name(s) {
                errs.push(tf!(
                    "“{}”不能仅按名称添加通用宿主进程“{}”，请指定完整路径或移除。",
                    "“{}” cannot add generic host “{}” by name alone; use a full path or remove it.",
                    item_name,
                    s
                ));
            }
        }
        errs
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectivePolicy {
    pub priority: CpuPriority,
    pub efficiency_mode: bool,
    pub io_priority: IoPriority,
    /// `None` means do not modify CPU affinity.
    pub affinity_mask: Option<u64>,
}

// ---------------------------------------------------------------- CPU topology & pure policy/affinity functions

/// Return a bitmask with only the highest set bit of `mask`, or `0` if `mask == 0`.
pub fn highest_bit(mask: u64) -> u64 {
    if mask == 0 {
        0
    } else {
        1u64 << (63 - mask.leading_zeros())
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreInfo {
    /// Processor Group 0 logical-CPU bitmask for this physical core.
    pub mask: u64,
    /// Windows `PROCESSOR_RELATIONSHIP.EfficiencyClass` (lower = E-core, higher = P-core).
    pub efficiency_class: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CpuTopology {
    pub system_mask: u64,
    pub logical_cpus: u32,
    pub processor_groups: u16,
    pub is_hybrid: bool,
    pub e_cores_mask: u64,
    pub single_core_mask: u64,
    /// Group 0 physical cores active within `system_mask`, sorted ascending by `(mask.trailing_zeros(), mask)`.
    pub cores: Vec<CoreInfo>,
}

impl CpuTopology {
    /// Pure deterministic topology builder (verified 1:1 against `proofs/limits.py`).
    pub fn from_cores(system_mask: u64, cores: &[CoreInfo], processor_groups: u16) -> Self {
        let processor_groups = processor_groups.max(1);
        if system_mask == 0 {
            return CpuTopology {
                system_mask: 0,
                logical_cpus: 0,
                processor_groups,
                is_hybrid: false,
                e_cores_mask: 0,
                single_core_mask: 0,
                cores: vec![],
            };
        }

        // Filter cores to those overlapping `system_mask` BEFORE determining min/max efficiency class.
        let mut active: Vec<CoreInfo> = cores
            .iter()
            .filter_map(|c| {
                let m = c.mask & system_mask;
                (m != 0).then_some(CoreInfo {
                    mask: m,
                    efficiency_class: c.efficiency_class,
                })
            })
            .collect();

        if active.is_empty() {
            // Degenerate fallback: synthesize 1 homogeneous core per set bit of `system_mask`.
            for bit in 0..64u32 {
                let m = 1u64 << bit;
                if (system_mask & m) != 0 {
                    active.push(CoreInfo { mask: m, efficiency_class: 0 });
                }
            }
        } else {
            active.sort_by_key(|c| (c.mask.trailing_zeros(), c.mask));
        }

        let min_eff = active.iter().map(|c| c.efficiency_class).min().unwrap();
        let max_eff = active.iter().map(|c| c.efficiency_class).max().unwrap();
        let is_hybrid = min_eff != max_eff;

        let e_cores_mask = if is_hybrid {
            active
                .iter()
                .filter(|c| c.efficiency_class == min_eff)
                .fold(0u64, |acc, c| acc | c.mask)
        } else {
            let take = (active.len() / 4).max(1);
            active.iter().rev().take(take).fold(0u64, |acc, c| acc | c.mask)
        };
        let single_core_mask = highest_bit(e_cores_mask);

        CpuTopology {
            system_mask,
            logical_cpus: system_mask.count_ones(),
            processor_groups,
            is_hybrid,
            e_cores_mask,
            single_core_mask,
            cores: active,
        }
    }

    /// Logical CPU index (0..63) of `single_core_mask`, if set.
    pub fn single_core_index(&self) -> Option<u32> {
        (self.single_core_mask != 0).then(|| self.single_core_mask.trailing_zeros())
    }

    /// On hybrid CPUs, returns `Some(true)` for E-cores and `Some(false)` for P-cores;
    /// returns `None` on homogeneous CPUs or out-of-range bits.
    pub fn logical_cpu_is_e_core(&self, bit: u8) -> Option<bool> {
        if !self.is_hybrid || bit >= 64 {
            return None;
        }
        let m = 1u64 << bit;
        ((self.system_mask & m) != 0).then_some((self.e_cores_mask & m) != 0)
    }

    /// Format a 64-bit affinity mask as compact logical CPU ranges (e.g. `CPU 15`, `CPU 8–15`, `CPU 0–3, 8–11`).
    pub fn format_mask_cpus(mask: u64) -> String {
        if mask == 0 {
            return String::new();
        }
        let mut ranges: Vec<String> = vec![];
        let mut b = 0u32;
        while b < 64 {
            if (mask & (1u64 << b)) == 0 {
                b += 1;
                continue;
            }
            let start = b;
            while b + 1 < 64 && (mask & (1u64 << (b + 1))) != 0 {
                b += 1;
            }
            if start == b {
                ranges.push(start.to_string());
            } else {
                ranges.push(format!("{start}–{b}"));
            }
            b += 1;
        }
        format!("CPU {}", ranges.join(", "))
    }
}

/// Cached static CPU topology of the current machine.
pub fn topology() -> &'static CpuTopology {
    static TOPO: OnceLock<CpuTopology> = OnceLock::new();
    TOPO.get_or_init(detect_topology)
}

fn detect_topology() -> CpuTopology {
    let processor_groups = unsafe { GetActiveProcessorGroupCount() }.max(1);

    // Enumerate Group 0 physical cores via GetLogicalProcessorInformationEx(RelationProcessorCore).
    let cores = query_group0_cores();

    let mut proc_mask: usize = 0;
    let mut sys_mask: usize = 0;
    let mut system_mask = unsafe {
        if GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask).is_ok() {
            sys_mask as u64
        } else {
            0
        }
    };
    // If GetProcessAffinityMask returned 0 (e.g. multi-group process), derive Group 0 mask from cores.
    if system_mask == 0 {
        system_mask = cores.iter().fold(0u64, |acc, c| acc | c.mask);
    }
    if system_mask == 0 {
        system_mask = 1;
    }

    CpuTopology::from_cores(system_mask, &cores, processor_groups)
}

/// Safely walk variable-length `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` records for `RelationProcessorCore`.
///
/// NOTE: Windows emits 48-byte records for `RelationProcessorCore` whereas
/// `size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()` is 80 bytes (due to the `Group` union arm).
/// Never dereference `&*(ptr as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX)`.
fn query_group0_cores() -> Vec<CoreInfo> {
    let mut len: u32 = 0;
    let first = unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len) };
    if first.is_ok() || len == 0 {
        return vec![];
    }
    if let Err(e) = first {
        if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            return vec![];
        }
    }

    let mut buf: Vec<u64> = vec![0; (len as usize).div_ceil(8)];
    for _ in 0..4 {
        let mut need = (buf.len() * 8) as u32;
        match unsafe {
            GetLogicalProcessorInformationEx(
                RelationProcessorCore,
                Some(buf.as_mut_ptr() as *mut _),
                &mut need,
            )
        } {
            Ok(()) => {
                let actual = (need as usize).min(buf.len() * 8);
                return parse_processor_core_records(unsafe {
                    std::slice::from_raw_parts(buf.as_ptr() as *const u8, actual)
                });
            }
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && need > 0 => {
                buf.resize((need as usize).div_ceil(8) + 8, 0);
            }
            Err(_) => return vec![],
        }
    }
    vec![]
}

fn parse_processor_core_records(bytes: &[u8]) -> Vec<CoreInfo> {
    let mut out = vec![];
    let len = bytes.len();
    let pr_size = std::mem::size_of::<PROCESSOR_RELATIONSHIP>();
    let ga_size = std::mem::size_of::<GROUP_AFFINITY>();
    let ga_off_in_pr = std::mem::offset_of!(PROCESSOR_RELATIONSHIP, GroupMask);
    let mut at = 0usize;

    while at + 8 <= len {
        let rel = i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let size = u32::from_ne_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if size < 8 || at.checked_add(size).is_none_or(|end| end > len) {
            break;
        }
        if rel == RelationProcessorCore.0 {
            let payload_at = at + 8;
            let payload_len = size - 8;
            if payload_len >= pr_size {
                // SAFETY: `payload_at + pr_size <= at + size <= len`; read_unaligned avoids alignment UB.
                let pr = unsafe {
                    std::ptr::read_unaligned(
                        bytes.as_ptr().add(payload_at) as *const PROCESSOR_RELATIONSHIP,
                    )
                };
                let group_count = pr.GroupCount as usize;
                let ga_base = payload_at + ga_off_in_pr;
                let mut g0_mask = 0u64;
                for i in 0..group_count {
                    let Some(off) = i.checked_mul(ga_size).and_then(|d| ga_base.checked_add(d)) else {
                        break;
                    };
                    if off + ga_size > at + size {
                        break;
                    }
                    // SAFETY: `off + ga_size <= at + size <= len`; read_unaligned avoids alignment UB.
                    let ga = unsafe {
                        std::ptr::read_unaligned(bytes.as_ptr().add(off) as *const GROUP_AFFINITY)
                    };
                    if ga.Group == 0 {
                        g0_mask |= ga.Mask as u64;
                    }
                }
                if g0_mask != 0 {
                    out.push(CoreInfo {
                        mask: g0_mask,
                        efficiency_class: pr.EfficiencyClass,
                    });
                }
            }
        }
        at += size;
    }
    out
}

/// Pure affinity resolver with defensive clamping against `system_mask` (verified 1:1 in `proofs/limits.py`).
pub fn resolve_affinity_masks(
    system_mask: u64,
    e_cores_mask: u64,
    single_core_mask: u64,
    affinity: &CpuAffinity,
) -> Option<u64> {
    if system_mask == 0 {
        return None;
    }
    let eff_e = {
        let m = e_cores_mask & system_mask;
        if m != 0 { m } else { system_mask }
    };
    let eff_s = {
        let m = single_core_mask & eff_e;
        if m != 0 { highest_bit(m) } else { highest_bit(eff_e) }
    };
    match *affinity {
        CpuAffinity::All => None,
        CpuAffinity::EfficiencyCores => Some(eff_e),
        CpuAffinity::SingleCore => Some(eff_s),
        CpuAffinity::Mask(m) => {
            let eff = m & system_mask;
            (eff != 0).then_some(eff)
        }
    }
}

pub fn resolve_affinity(affinity: &CpuAffinity, topo: &CpuTopology) -> Option<u64> {
    resolve_affinity_masks(topo.system_mask, topo.e_cores_mask, topo.single_core_mask, affinity)
}

/// Pure policy resolver (verified 1:1 in `proofs/limits.py`).
pub fn resolve_policy(limits: &ResourceLimits, topo: &CpuTopology) -> Option<EffectivePolicy> {
    match limits.preset {
        LimitPreset::None => None,
        LimitPreset::BackgroundSaver => Some(EffectivePolicy {
            priority: CpuPriority::Idle,
            efficiency_mode: true,
            io_priority: IoPriority::VeryLow,
            affinity_mask: resolve_affinity(&CpuAffinity::SingleCore, topo),
        }),
        LimitPreset::Custom => {
            let priority = limits.priority;
            let efficiency_mode = if priority.is_above_normal() {
                false
            } else {
                limits.efficiency_mode
            };
            let io_priority = limits.io_priority;
            let affinity_mask = resolve_affinity(&limits.affinity, topo);
            if priority == CpuPriority::Default
                && !efficiency_mode
                && io_priority == IoPriority::Default
                && affinity_mask.is_none()
            {
                None
            } else {
                Some(EffectivePolicy {
                    priority,
                    efficiency_mode,
                    io_priority,
                    affinity_mask,
                })
            }
        }
    }
}

// ---------------------------------------------------------------- safety guards, paths & tree expansion

/// System-critical processes that LogonLoom will NEVER modify under any circumstances.
pub const CRITICAL_PROCESSES: &[&str] = &[
    "explorer.exe",
    "svchost.exe",
    "csrss.exe",
    "lsass.exe",
    "dwm.exe",
    "winlogon.exe",
    "services.exe",
    "logonloom.exe",
];

/// Extract lower-case file basename from a full path or process name, handling `/` and `\`
/// (including trailing slashes like `C:\Windows\explorer.exe\`).
pub fn exe_basename_lower(name_or_path: &str) -> String {
    let trimmed = name_or_path
        .trim()
        .trim_matches('"')
        .trim()
        .trim_end_matches(['\\', '/'])
        .trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_lowercase()
}

/// Canonical lower-case `.exe` basename for security/blocklist checks so extensionless paths
/// like `C:\Windows\explorer` or `C:\Python312\python` cannot bypass `.exe` blocklists.
pub fn canonical_exe_basename(name_or_path: &str) -> String {
    let base = exe_basename_lower(name_or_path);
    if base.is_empty() || base.ends_with(".exe") {
        base
    } else {
        format!("{base}.exe")
    }
}

pub fn is_critical_process(name_or_path: &str) -> bool {
    let base = canonical_exe_basename(name_or_path);
    !base.is_empty() && CRITICAL_PROCESSES.contains(&base.as_str())
}

pub fn is_generic_host_name(name_or_path: &str) -> bool {
    let base = canonical_exe_basename(name_or_path);
    !base.is_empty() && procs::GENERIC_HOSTS.contains(&base.as_str())
}

/// Hard safety gate: never touch self PID, PID <= 4, or any critical system process.
pub fn is_protected_pid(pid: u32, self_pid: u32, name_or_path: &str) -> bool {
    pid <= 4 || pid == self_pid || is_critical_process(name_or_path)
}

/// Pure canonicalizer for local Windows drive paths (`<letter>:\...`).
/// Rejects UNC paths (`\\server\share`), extended UNC (`\\?\UNC\...`), relative paths,
/// drive-relative paths (`C:foo`), `.` / `..` segments, and invalid control/wildcard chars.
pub fn normalize_local_path_pure(raw: &str, trailing_slash: bool) -> Option<String> {
    let mut s = raw.trim().trim_matches('"').trim().replace('/', "\\");
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\??\")) {
        // Reject \\?\UNC\...
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"unc\") {
            return None;
        }
        s = rest.to_string();
    } else if s.starts_with(r"\\") {
        // Reject UNC and device namespace paths.
        return None;
    }

    let bytes = s.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }

    let mut out = String::with_capacity(s.len() + 1);
    out.push((bytes[0] as char).to_ascii_lowercase());
    out.push_str(":\\");

    let rest = &s[3..];
    let mut first = true;
    for seg in rest.split('\\') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." || seg.ends_with('.') || seg.ends_with(' ') {
            return None;
        }
        if seg.chars().any(|c| c.is_control() || matches!(c, '*' | '?' | '"' | '<' | '>' | '|' | ':')) {
            return None;
        }
        if !first {
            out.push('\\');
        }
        out.push_str(&seg.to_lowercase());
        first = false;
    }

    if trailing_slash && !out.ends_with('\\') {
        out.push('\\');
    }
    Some(out)
}

/// Resolve NTFS symlinks, directory junctions, and 8.3 short names by canonicalizing the deepest
/// existing ancestor via `std::fs::canonicalize` (`GetFinalPathNameByHandleW`) and re-appending
/// any non-existent tail segments. Fails closed (`None`) on unreadable junctions/reparse points or
/// symlink targets pointing to UNC/device namespaces.
fn resolve_canonical_local_path(raw: &str, trailing_slash: bool) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cur = Path::new(trimmed);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(cur) {
            Ok(mut canon) => {
                for seg in tail.into_iter().rev() {
                    canon.push(seg);
                }
                return normalize_local_path_pure(&canon.to_string_lossy(), trailing_slash);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    // Drive root itself does not exist (e.g. unmounted/offline drive): fall back to 8.3 expansion.
                    let long = procs::normalize(trimmed);
                    return normalize_local_path_pure(&long, trailing_slash);
                };
                tail.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    let long = procs::normalize(trimmed);
                    return normalize_local_path_pure(&long, trailing_slash);
                };
                if parent == cur {
                    let long = procs::normalize(trimmed);
                    return normalize_local_path_pure(&long, trailing_slash);
                }
                cur = parent;
            }
            Err(_) => {
                // PermissionDenied (e.g. built-in junctions like `C:\Documents and Settings` or
                // `%USERPROFILE%\Application Data`) or broken reparse point: fail CLOSED!
                return None;
            }
        }
    }
}

/// Prefix-safe directory subtree check: `c:\program files\microsoft onedrive\` matches
/// `c:\program files\microsoft onedrive\26.1\foo.exe`, NEVER `...\microsoft onedrive2\foo.exe`.
pub fn dir_contains_path(dir: &str, image_path: &str) -> bool {
    let Some(d) = normalize_local_path_pure(dir, true) else {
        return false;
    };
    let Some(p) = normalize_local_path_pure(image_path, false) else {
        return false;
    };
    p.len() > d.len() && p.starts_with(&d)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafeDirEnv {
    /// Normalized `%SystemRoot%\` (e.g. `c:\windows\`).
    pub system_root: String,
    /// Normalized shared root directories (each ending with `\`).
    pub shared_roots: Vec<String>,
}

impl SafeDirEnv {
    /// Deterministic test/explicit environment from raw directory strings.
    pub fn from_raw(system_root: &str, shared_roots: &[&str]) -> Self {
        let sys = normalize_local_path_pure(system_root, true).unwrap_or_else(|| r"c:\windows\".into());
        let mut roots = vec![];
        for r in shared_roots {
            if let Some(norm) = normalize_local_path_pure(r, true) {
                if !roots.contains(&norm) {
                    roots.push(norm);
                }
            }
        }
        SafeDirEnv {
            system_root: sys,
            shared_roots: roots,
        }
    }

    /// Read actual Windows environment directories (normalized through canonical symlink/8.3 resolution).
    pub fn from_system() -> Self {
        let push_env = |list: &mut Vec<String>, p: &str| {
            let expanded = core::expand_env(p);
            if expanded.contains('%') {
                return;
            }
            let long = procs::normalize(&expanded);
            for cand in [
                resolve_canonical_local_path(&expanded, true),
                normalize_local_path_pure(&long, true),
                normalize_local_path_pure(&expanded, true),
            ]
            .into_iter()
            .flatten()
            {
                if !list.contains(&cand) {
                    list.push(cand);
                }
            }
        };

        let mut sys_candidates = vec![];
        push_env(&mut sys_candidates, "%SystemRoot%");
        let system_root = sys_candidates
            .into_iter()
            .next()
            .unwrap_or_else(|| r"c:\windows\".into());

        let candidates = [
            "%ProgramFiles%",
            "%ProgramFiles(x86)%",
            "%ProgramData%",
            "%USERPROFILE%",
            "%LOCALAPPDATA%",
            "%APPDATA%",
            r"%USERPROFILE%\AppData",
            r"%LOCALAPPDATA%\Programs",
            r"%LOCALAPPDATA%\Microsoft\WindowsApps",
            r"%USERPROFILE%\Desktop",
            r"%USERPROFILE%\Downloads",
            "%PUBLIC%",
            r"%PUBLIC%\Desktop",
            r"%PUBLIC%\Downloads",
            "%TEMP%",
            "%TMP%",
        ];
        let mut shared_roots = vec![];
        for c in candidates {
            push_env(&mut shared_roots, c);
        }
        // Also protect the Users parent root (e.g. `c:\users\`) if derivable from %USERPROFILE%.
        let up_exp = core::expand_env("%USERPROFILE%");
        if !up_exp.contains('%') {
            if let Some(up) = resolve_canonical_local_path(&up_exp, true)
                .or_else(|| normalize_local_path_pure(&procs::normalize(&up_exp), true))
            {
                if let Some(parent) = Path::new(up.trim_end_matches('\\')).parent() {
                    if let Some(p_norm) = normalize_local_path_pure(&parent.to_string_lossy(), true) {
                        if p_norm.len() > 3 && !shared_roots.contains(&p_norm) {
                            shared_roots.push(p_norm);
                        }
                    }
                }
            }
        }
        SafeDirEnv {
            system_root,
            shared_roots,
        }
    }
}

pub fn system_safe_dir_env() -> &'static SafeDirEnv {
    static ENV: OnceLock<SafeDirEnv> = OnceLock::new();
    ENV.get_or_init(SafeDirEnv::from_system)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstallDirFacts {
    pub valid_local_path: bool,
    pub is_drive_root: bool,
    pub under_system_root: bool,
    pub is_shared_root: bool,
    pub is_generic_host: bool,
    pub is_critical_process: bool,
}

impl InstallDirFacts {
    pub fn from_bits(bits: u8) -> Self {
        InstallDirFacts {
            valid_local_path: (bits & (1 << 0)) != 0,
            is_drive_root: (bits & (1 << 1)) != 0,
            under_system_root: (bits & (1 << 2)) != 0,
            is_shared_root: (bits & (1 << 3)) != 0,
            is_generic_host: (bits & (1 << 4)) != 0,
            is_critical_process: (bits & (1 << 5)) != 0,
        }
    }
    pub fn to_bits(self) -> u8 {
        (self.valid_local_path as u8)
            | ((self.is_drive_root as u8) << 1)
            | ((self.under_system_root as u8) << 2)
            | ((self.is_shared_root as u8) << 3)
            | ((self.is_generic_host as u8) << 4)
            | ((self.is_critical_process as u8) << 5)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsafeInstallDirReason {
    InvalidPath,
    DriveRoot,
    UnderSystemRoot,
    SharedRoot,
    GenericHost,
    CriticalProcess,
}

impl UnsafeInstallDirReason {
    pub fn label(self) -> &'static str {
        match self {
            UnsafeInstallDirReason::InvalidPath => t("安装目录路径无效或不是本地目录", "Install folder is invalid or not a local folder"),
            UnsafeInstallDirReason::DriveRoot => t("不能对磁盘根目录启用同目录匹配", "Cannot match companion processes at a drive root"),
            UnsafeInstallDirReason::UnderSystemRoot => t("不能对 Windows 系统目录启用同目录匹配", "Cannot match companion processes under the Windows folder"),
            UnsafeInstallDirReason::SharedRoot => t("不能对公共共享根目录启用同目录匹配", "Cannot match companion processes in a shared root folder"),
            UnsafeInstallDirReason::GenericHost => t("主程序属于通用宿主（如 powershell/python/node），不能扩大到同目录", "Main program is a generic host; cannot expand to its folder"),
            UnsafeInstallDirReason::CriticalProcess => t("系统关键进程不能启用同目录匹配", "Critical system processes cannot use folder matching"),
        }
    }
}

/// Pure guard predicate (verified 1:1 against `proofs/limits.py`).
pub fn is_safe_install_dir_facts(f: InstallDirFacts) -> bool {
    f.valid_local_path
        && !f.is_drive_root
        && !f.under_system_root
        && !f.is_shared_root
        && !f.is_generic_host
        && !f.is_critical_process
}

pub fn classify_install_dir(dir: &str, exe_name: &str, env: &SafeDirEnv) -> InstallDirFacts {
    let norm = normalize_local_path_pure(dir, true);
    let is_generic_host = is_generic_host_name(exe_name);
    let is_critical_process = is_critical_process(exe_name);
    let Some(d) = norm else {
        return InstallDirFacts {
            valid_local_path: false,
            is_drive_root: false,
            under_system_root: false,
            is_shared_root: false,
            is_generic_host,
            is_critical_process,
        };
    };
    let is_drive_root = d.len() == 3;
    // Both `d` and `env.system_root` end with `\`, preventing `c:\windows2\` false positives.
    let under_system_root = d == env.system_root || d.starts_with(&env.system_root);
    let is_shared_root = env.shared_roots.iter().any(|r| r == &d);
    InstallDirFacts {
        valid_local_path: true,
        is_drive_root,
        under_system_root,
        is_shared_root,
        is_generic_host,
        is_critical_process,
    }
}

pub fn check_safe_install_dir_with_env(
    dir: &str,
    exe_name: &str,
    env: &SafeDirEnv,
) -> Result<String, UnsafeInstallDirReason> {
    let f = classify_install_dir(dir, exe_name, env);
    if !f.valid_local_path {
        return Err(UnsafeInstallDirReason::InvalidPath);
    }
    if f.is_critical_process {
        return Err(UnsafeInstallDirReason::CriticalProcess);
    }
    if f.is_generic_host {
        return Err(UnsafeInstallDirReason::GenericHost);
    }
    if f.is_drive_root {
        return Err(UnsafeInstallDirReason::DriveRoot);
    }
    if f.under_system_root {
        return Err(UnsafeInstallDirReason::UnderSystemRoot);
    }
    if f.is_shared_root {
        return Err(UnsafeInstallDirReason::SharedRoot);
    }
    debug_assert!(is_safe_install_dir_facts(f));
    Ok(normalize_local_path_pure(dir, true).unwrap())
}

pub fn is_safe_install_dir_with_env(dir: &str, exe_name: &str, env: &SafeDirEnv) -> bool {
    is_safe_install_dir_facts(classify_install_dir(dir, exe_name, env))
}

/// Live OS check: resolves `%VAR%`, 8.3 short paths (`GetLongPathNameW`), and NTFS junctions/symlinks
/// (`std::fs::canonicalize` on deepest existing ancestor) so neither `C:\PROGRA~1\` nor built-in/custom
/// junctions (`C:\Users\All Users`, `C:\Documents and Settings`, `%USERPROFILE%\Application Data`,
/// symlinks to `%SystemRoot%` or UNC) can bypass the guard, while Scoop `current\` junctions resolve cleanly.
pub fn check_safe_install_dir(dir: &str, exe_name: &str) -> Result<String, UnsafeInstallDirReason> {
    let env = system_safe_dir_env();
    let expanded = core::expand_env(dir.trim().trim_matches('"'));
    // Check raw expanded string first (catches `..`, trailing dots/spaces, and non-local paths before OS resolution).
    check_safe_install_dir_with_env(&expanded, exe_name, env)?;
    let long = procs::normalize(&expanded);
    check_safe_install_dir_with_env(&long, exe_name, env)?;
    let canon = resolve_canonical_local_path(&expanded, true)
        .ok_or(UnsafeInstallDirReason::InvalidPath)?;
    check_safe_install_dir_with_env(&canon, exe_name, env)
}

pub fn is_safe_install_dir(dir: &str, exe_name: &str) -> bool {
    check_safe_install_dir(dir, exe_name).is_ok()
}

/// Pure PID-reuse-safe direct child check (verified 1:1 in `proofs/limits.py`).
pub fn is_valid_child(
    parent_pid: u32,
    parent_create_time: i64,
    child_pid: u32,
    child_ppid: u32,
    child_create_time: i64,
) -> bool {
    parent_pid > 4
        && child_pid > 4
        && child_pid != parent_pid
        && child_ppid == parent_pid
        && child_create_time >= parent_create_time
}

/// Multi-level BFS descendant expansion from `root_pids` over a process snapshot.
/// Returns `(descendant_pid, depth)` where `depth >= 1`, immune to PID reuse and cycles.
pub fn expand_descendants_with_depth(root_pids: &[u32], list: &[procs::Proc]) -> Vec<(u32, usize)> {
    let mut by_pid: HashMap<u32, &procs::Proc> = HashMap::with_capacity(list.len());
    let mut by_ppid: HashMap<u32, Vec<&procs::Proc>> = HashMap::new();
    for p in list {
        by_pid.entry(p.pid).or_insert(p);
        by_ppid.entry(p.ppid).or_default().push(p);
    }

    let mut visited: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<(u32, i64, usize)> = VecDeque::new();
    for &rpid in root_pids {
        if rpid > 4 && visited.insert(rpid) {
            if let Some(rp) = by_pid.get(&rpid) {
                queue.push_back((rp.pid, rp.create_time, 0));
            }
        }
    }

    let mut out = vec![];
    while let Some((ppid, pct, depth)) = queue.pop_front() {
        let Some(children) = by_ppid.get(&ppid) else {
            continue;
        };
        for c in children {
            if is_valid_child(ppid, pct, c.pid, c.ppid, c.create_time) && visited.insert(c.pid) {
                out.push((c.pid, depth + 1));
                queue.push_back((c.pid, c.create_time, depth + 1));
            }
        }
    }
    out
}

pub fn expand_descendants(root_pids: &[u32], list: &[procs::Proc]) -> HashSet<u32> {
    expand_descendants_with_depth(root_pids, list)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

// ---------------------------------------------------------------- deterministic multi-item PID ownership

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatchReason {
    MainProcess,
    ChildTree,
    ExtraProcess,
    InstallDir,
}

impl MatchReason {
    pub fn rank(self) -> u8 {
        match self {
            MatchReason::MainProcess => 0,
            MatchReason::ChildTree => 1,
            MatchReason::ExtraProcess => 2,
            MatchReason::InstallDir => 3,
        }
    }
    pub fn from_rank(r: u8) -> Option<Self> {
        match r {
            0 => Some(MatchReason::MainProcess),
            1 => Some(MatchReason::ChildTree),
            2 => Some(MatchReason::ExtraProcess),
            3 => Some(MatchReason::InstallDir),
            _ => None,
        }
    }
}

pub fn group_rank(g: Group) -> u8 {
    match g {
        Group::High => 0,
        Group::Medium => 1,
        Group::Low => 2,
        Group::Delayed => 3,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnershipKey {
    pub reason: MatchReason,
    pub group: Group,
    pub order: i32,
    pub id: String,
}

impl OwnershipKey {
    pub fn rank_tuple(&self) -> (u8, u8, i32, &str) {
        (self.reason.rank(), group_rank(self.group), self.order, self.id.as_str())
    }
}

/// Strict total order on `(reason, group, order, id)` (verified 1:1 in `proofs/limits.py`).
/// `Ordering::Less` means `a` wins ownership over `b`.
pub fn compare_owners(a: &OwnershipKey, b: &OwnershipKey) -> Ordering {
    a.rank_tuple().cmp(&b.rank_tuple())
}

impl Ord for OwnershipKey {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_owners(self, other)
    }
}

impl PartialOrd for OwnershipKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Given competing `(pid, OwnershipKey)` candidates from multiple items, assign each PID
/// deterministically to its single highest-priority owner (`min` under `compare_owners`).
pub fn resolve_pid_owners(
    candidates: impl IntoIterator<Item = (u32, OwnershipKey)>,
) -> HashMap<u32, OwnershipKey> {
    let mut winners: HashMap<u32, OwnershipKey> = HashMap::new();
    for (pid, cand) in candidates {
        match winners.get_mut(&pid) {
            Some(cur) => {
                if compare_owners(&cand, cur) == Ordering::Less {
                    *cur = cand;
                }
            }
            None => {
                winners.insert(pid, cand);
            }
        }
    }
    winners
}

// ---------------------------------------------------------------- RAII handles & dynamic ntdll I/O priority

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(h: HANDLE) -> Option<Self> {
        (!h.is_invalid() && !h.0.is_null()).then_some(Self(h))
    }
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

const PROCESS_IO_PRIORITY_CLASS: u32 = 33; // ProcessIoPriority
const IO_PRIORITY_VERY_LOW: u32 = 0;
const IO_PRIORITY_LOW: u32 = 1;
const IO_PRIORITY_NORMAL: u32 = 2;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
const STATUS_PRIVILEGE_NOT_HELD: i32 = 0xC000_0061u32 as i32;

type NtQueryInformationProcessFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    *mut std::ffi::c_void,
    u32,
    *mut u32,
) -> i32;

type NtSetInformationProcessFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    *const std::ffi::c_void,
    u32,
) -> i32;

struct NtIoFns {
    query: Option<NtQueryInformationProcessFn>,
    set: Option<NtSetInformationProcessFn>,
}

fn nt_io_fns() -> &'static NtIoFns {
    static FNS: OnceLock<NtIoFns> = OnceLock::new();
    FNS.get_or_init(|| unsafe {
        let Ok(h) = LoadLibraryExW(w!("ntdll.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return NtIoFns { query: None, set: None };
        };
        let query = GetProcAddress(h, PCSTR(c"NtQueryInformationProcess".as_ptr() as *const u8))
            .map(|p| std::mem::transmute::<_, NtQueryInformationProcessFn>(p));
        let set = GetProcAddress(h, PCSTR(c"NtSetInformationProcess".as_ptr() as *const u8))
            .map(|p| std::mem::transmute::<_, NtSetInformationProcessFn>(p));
        NtIoFns { query, set }
    })
}

fn query_io_priority(h: HANDLE) -> Option<u32> {
    let query = nt_io_fns().query?;
    let mut val: u32 = 0;
    let mut ret_len: u32 = 0;
    let st = unsafe {
        query(
            h,
            PROCESS_IO_PRIORITY_CLASS,
            &mut val as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
            &mut ret_len,
        )
    };
    (st >= 0).then_some(val)
}

fn set_io_priority(h: HANDLE, level: u32) -> Result<(), ApplyOutcome> {
    // Hard invariant: never write High (3) or Critical (4) I/O priority.
    if level > IO_PRIORITY_NORMAL {
        return Err(ApplyOutcome::Failed("refused to write io_priority > Normal".into()));
    }
    let Some(set) = nt_io_fns().set else {
        return Ok(());
    };
    let val = level;
    let st = unsafe {
        set(
            h,
            PROCESS_IO_PRIORITY_CLASS,
            &val as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        )
    };
    if st >= 0 {
        Ok(())
    } else if st == STATUS_ACCESS_DENIED || st == STATUS_PRIVILEGE_NOT_HELD {
        Err(ApplyOutcome::AccessDenied)
    } else {
        Err(ApplyOutcome::Failed(format!("NtSetInformationProcess(IoPriority) NTSTATUS=0x{:08x}", st as u32)))
    }
}

fn query_image_path_handle(h: HANDLE) -> Option<String> {
    let mut cap = 4096usize;
    loop {
        let mut buf = vec![0u16; cap];
        let mut n = buf.len() as u32;
        match unsafe {
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n)
        } {
            Ok(()) => return Some(String::from_utf16_lossy(&buf[..n as usize])),
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && cap < 32_768 => {
                cap = (cap * 2).min(32_768);
            }
            Err(_) => return None,
        }
    }
}

fn query_create_time_handle(h: HANDLE) -> Option<i64> {
    use windows::Win32::Foundation::FILETIME;
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).ok()? };
    Some(((c.dwHighDateTime as i64) << 32) | (c.dwLowDateTime as i64))
}

// ---------------------------------------------------------------- 4-layer Win32 readback / apply / restore

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessLimitState {
    pub priority_class: u32,
    pub priority: Option<CpuPriority>,
    /// `Some(true)` = EcoQoS active, `Some(false)` = not active, `None` = unsupported by OS.
    pub eco_qos: Option<bool>,
    /// `0=VeryLow, 1=Low, 2=Normal, 3=High`, or `None` if unavailable.
    pub io_priority: Option<u32>,
    /// Process affinity mask in Group 0 (`None` if multi-group or unavailable).
    pub affinity_mask: Option<u64>,
    pub system_affinity_mask: u64,
    /// Full image path read via the same query handle (if available).
    pub image_path: Option<String>,
    /// Process creation time (FILETIME 100ns ticks) for PID-reuse verification across read/write opens.
    pub create_time: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    AlreadyCompliant,
    Restored,
    AccessDenied,
    Protected,
    Exited,
    Failed(String),
}

fn map_open_error(e: windows::core::Error) -> ApplyOutcome {
    if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
        ApplyOutcome::AccessDenied
    } else if e.code() == ERROR_INVALID_PARAMETER.to_hresult() {
        ApplyOutcome::Exited
    } else {
        ApplyOutcome::Failed(e.to_string())
    }
}

/// Map errors from Win32 `Set*` calls on an already-open `HANDLE`.
/// Unlike `OpenProcess`, `ERROR_INVALID_PARAMETER` here means a rejected argument (e.g. affinity mask),
/// never that the process exited.
fn map_set_error(op: &str, e: windows::core::Error) -> ApplyOutcome {
    if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
        ApplyOutcome::AccessDenied
    } else {
        ApplyOutcome::Failed(format!("{op}: {e}"))
    }
}

fn read_state_from_handle(h: HANDLE) -> Result<ProcessLimitState, ApplyOutcome> {
    let priority_class = unsafe { GetPriorityClass(h) };
    if priority_class == 0 {
        return Err(map_open_error(windows::core::Error::from_thread()));
    }
    let priority = CpuPriority::from_win32_class(priority_class);

    // ProcessPowerThrottling: MUST pre-set Version = 1 before GetProcessInformation.
    let mut pt = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: 0,
        StateMask: 0,
    };
    let eco_qos = unsafe {
        match GetProcessInformation(
            h,
            ProcessPowerThrottling,
            &mut pt as *mut _ as *mut _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        ) {
            Ok(()) => Some(
                (pt.ControlMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED) != 0
                    && (pt.StateMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED) != 0,
            ),
            Err(e)
                if e.code() == ERROR_INVALID_PARAMETER.to_hresult()
                    || e.code() == ERROR_NOT_SUPPORTED.to_hresult() =>
            {
                None
            }
            Err(_) => None,
        }
    };

    let io_priority = query_io_priority(h);

    let mut proc_mask: usize = 0;
    let mut sys_mask: usize = 0;
    let (affinity_mask, system_affinity_mask) = unsafe {
        match GetProcessAffinityMask(h, &mut proc_mask, &mut sys_mask) {
            // Per MSDN: proc_mask == 0 means the process spans multiple processor groups.
            Ok(()) => ((proc_mask != 0).then_some(proc_mask as u64), sys_mask as u64),
            Err(_) => (None, topology().system_mask),
        }
    };

    let image_path = query_image_path_handle(h);
    let create_time = query_create_time_handle(h);

    Ok(ProcessLimitState {
        priority_class,
        priority,
        eco_qos,
        io_priority,
        affinity_mask,
        system_affinity_mask,
        image_path,
        create_time,
    })
}

/// Read-only 4-layer state query using `PROCESS_QUERY_LIMITED_INFORMATION`, failing closed
/// (`ApplyOutcome::Exited`) if `expected_create_time` is provided and does not match the live process.
pub fn read_process_state_checked(
    pid: u32,
    expected_create_time: Option<i64>,
) -> Result<ProcessLimitState, ApplyOutcome> {
    if pid <= 4 {
        return Err(ApplyOutcome::Protected);
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map_err(map_open_error)?;
    let h = OwnedHandle::new(h).ok_or(ApplyOutcome::Exited)?;
    let st = read_state_from_handle(h.raw())?;
    if let Some(exp) = expected_create_time {
        if st.create_time != Some(exp) {
            return Err(ApplyOutcome::Exited);
        }
    }
    Ok(st)
}

/// Read-only 4-layer state query using `PROCESS_QUERY_LIMITED_INFORMATION`.
pub fn read_process_state(pid: u32) -> Result<ProcessLimitState, ApplyOutcome> {
    read_process_state_checked(pid, None)
}

/// Map a raw Win32 priority class to the compact code used by `is_compliant_raw` / `proofs/limits.py`:
/// `0=Unknown, 1=Idle, 2=BelowNormal, 3=Normal, 4=AboveNormal, 5=High, 6=Realtime`.
pub fn win32_priority_code(raw: u32) -> u8 {
    match raw {
        x if x == IDLE_PRIORITY_CLASS.0 => 1,
        x if x == BELOW_NORMAL_PRIORITY_CLASS.0 => 2,
        x if x == NORMAL_PRIORITY_CLASS.0 => 3,
        x if x == ABOVE_NORMAL_PRIORITY_CLASS.0 => 4,
        x if x == HIGH_PRIORITY_CLASS.0 => 5,
        x if x == REALTIME_PRIORITY_CLASS.0 => 6,
        _ => 0,
    }
}

/// Pure compliance check predicate (verified 1:1 against `proofs/limits.py` table `K`).
#[allow(clippy::too_many_arguments)]
pub fn is_compliant_raw(
    want_prio: u8,
    want_eco: bool,
    want_io: u8,
    want_has_aff: bool,
    want_aff: u64,
    actual_prio: u8,
    eco_sup: bool,
    actual_eco: bool,
    io_known: bool,
    actual_io: u8,
    aff_known: bool,
    actual_aff: u64,
    sys_aff: u64,
) -> bool {
    let prio_ok = want_prio == 0 || actual_prio == want_prio;
    let eco_ok = !eco_sup || actual_eco == want_eco;
    let io_ok = match want_io {
        0 => true,
        1 => !io_known || actual_io == IO_PRIORITY_LOW as u8,
        2 => !io_known || actual_io == IO_PRIORITY_VERY_LOW as u8,
        _ => false,
    };
    let aff_ok = if !want_has_aff || !aff_known {
        true
    } else {
        let eff_want = if sys_aff != 0 { want_aff & sys_aff } else { want_aff };
        eff_want == 0 || actual_aff == eff_want
    };
    prio_ok && eco_ok && io_ok && aff_ok
}

/// Whether the observed `state` already satisfies all non-default settings in `policy`.
pub fn is_compliant(state: &ProcessLimitState, policy: &EffectivePolicy) -> bool {
    is_compliant_raw(
        policy.priority.code(),
        policy.efficiency_mode,
        policy.io_priority.code(),
        policy.affinity_mask.is_some(),
        policy.affinity_mask.unwrap_or(0),
        win32_priority_code(state.priority_class),
        state.eco_qos.is_some(),
        state.eco_qos.unwrap_or(false),
        state.io_priority.is_some(),
        state.io_priority.unwrap_or(0).min(u8::MAX as u32) as u8,
        state.affinity_mask.is_some(),
        state.affinity_mask.unwrap_or(0),
        state.system_affinity_mask,
    )
}

/// Pure Job-Object & process transition plan used by the tray daemon on config reload
/// (verified 1:1 against `proofs/limits.py` table `J`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobTransitionPlan {
    /// Must clear Job Object limits (`LimitFlags = 0`) and remove Job handle BEFORE restoring PIDs.
    pub clear_job: bool,
    /// Must update Job Object priority/affinity limits BEFORE re-applying new policy to PIDs.
    pub update_job: bool,
    /// Restore previously limited PIDs to Windows defaults (only after `clear_job` when `has_job`).
    pub restore_pids: bool,
    /// Apply active effective policy to matched PIDs (only after `update_job` when `has_job`).
    pub apply_pids: bool,
}

pub fn plan_job_transition(
    has_job: bool,
    prev_effective: bool,
    new_active: bool,
    policy_changed: bool,
) -> JobTransitionPlan {
    JobTransitionPlan {
        clear_job: has_job && !new_active,
        update_job: has_job && new_active && policy_changed,
        restore_pids: prev_effective && !new_active,
        apply_pids: new_active,
    }
}

/// Pure scheduling decision for the tray background daemon loop
/// (verified 1:1 against `proofs/limits.py` table `W`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaemonStep {
    pub should_exit: bool,
    pub should_scan: bool,
    pub wait_infinite: bool,
    pub wait_ms: i64,
}

pub fn daemon_next_step(
    stopping: bool,
    any_effective: bool,
    pending_restores: bool,
    burst_ms: i64,
    steady_ms: i64,
) -> DaemonStep {
    if stopping {
        DaemonStep {
            should_exit: true,
            should_scan: false,
            wait_infinite: false,
            wait_ms: 0,
        }
    } else if !any_effective {
        DaemonStep {
            should_exit: false,
            should_scan: pending_restores,
            wait_infinite: true,
            wait_ms: 0,
        }
    } else {
        let wait_ms = if burst_ms > 0 && burst_ms < steady_ms {
            burst_ms
        } else {
            steady_ms
        };
        DaemonStep {
            should_exit: false,
            should_scan: true,
            wait_infinite: false,
            wait_ms,
        }
    }
}

fn set_eco_qos_handle(h: HANDLE, enable: bool) -> Result<(), ApplyOutcome> {
    // Enable EcoQoS: ControlMask = EXECUTION_SPEED, StateMask = EXECUTION_SPEED.
    // Disable / reset to OS default: ControlMask = 0, StateMask = 0 (avoids forcing HighQoS).
    let pt = if enable {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        }
    } else {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        }
    };
    match unsafe {
        SetProcessInformation(
            h,
            ProcessPowerThrottling,
            &pt as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    } {
        Ok(()) => Ok(()),
        // Graceful degradation on older Windows versions that do not support EcoQoS.
        Err(e)
            if e.code() == ERROR_INVALID_PARAMETER.to_hresult()
                || e.code() == ERROR_NOT_SUPPORTED.to_hresult() =>
        {
            Ok(())
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Err(ApplyOutcome::AccessDenied),
        Err(e) => Err(ApplyOutcome::Failed(format!("SetProcessInformation(EcoQoS): {e}"))),
    }
}

/// Apply `policy` to an open process handle that already has `PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION`
/// (e.g. a newly created suspended process before `ResumeThread`).
pub fn apply_to_handle(h: HANDLE, policy: &EffectivePolicy) -> ApplyOutcome {
    let pid = unsafe { GetProcessId(h) };
    let path = query_image_path_handle(h);
    if is_protected_pid(pid, std::process::id(), path.as_deref().unwrap_or("")) {
        return ApplyOutcome::Protected;
    }
    let state = match read_state_from_handle(h) {
        Ok(s) => s,
        Err(e) => return e,
    };
    apply_diff_with_handle(h, &state, policy)
}

fn apply_diff_with_handle(
    h: HANDLE,
    state: &ProcessLimitState,
    policy: &EffectivePolicy,
) -> ApplyOutcome {
    let need_prio = policy
        .priority
        .to_win32_class()
        .filter(|want| state.priority_class != want.0);
    let need_eco = match state.eco_qos {
        Some(cur) if cur != policy.efficiency_mode => Some(policy.efficiency_mode),
        _ => None,
    };
    let need_io = if nt_io_fns().set.is_some() {
        policy
            .io_priority
            .to_nt_value()
            .filter(|&want| state.io_priority != Some(want))
    } else {
        None
    };
    let need_aff = policy.affinity_mask.and_then(|want| {
        let cur = state.affinity_mask?;
        let eff_want = if state.system_affinity_mask != 0 {
            want & state.system_affinity_mask
        } else {
            want
        };
        (eff_want != 0 && cur != eff_want).then_some(eff_want)
    });

    if need_prio.is_none() && need_eco.is_none() && need_io.is_none() && need_aff.is_none() {
        return ApplyOutcome::AlreadyCompliant;
    }

    let mut errors: Vec<String> = vec![];
    let mut denied = false;

    let mut record = |res: Result<(), ApplyOutcome>| match res {
        Ok(()) => {}
        Err(ApplyOutcome::AccessDenied) => denied = true,
        Err(ApplyOutcome::Failed(msg)) => errors.push(msg),
        Err(ApplyOutcome::Exited) => errors.push("process exited during update".into()),
        Err(ApplyOutcome::Protected) => errors.push("protected process".into()),
        Err(ApplyOutcome::Applied | ApplyOutcome::AlreadyCompliant | ApplyOutcome::Restored) => {}
    };

    // If turning EcoQoS OFF (e.g. raising priority to AboveNormal/High), clear EcoQoS BEFORE SetPriorityClass.
    if need_eco == Some(false) {
        record(set_eco_qos_handle(h, false));
    }
    if let Some(prio) = need_prio {
        record(
            unsafe { SetPriorityClass(h, prio) }
                .map_err(|e| map_set_error("SetPriorityClass", e)),
        );
    }
    // If turning EcoQoS ON, enable AFTER priority is lowered so Windows doesn't reject it.
    if need_eco == Some(true) {
        record(set_eco_qos_handle(h, true));
    }
    if let Some(io) = need_io {
        record(set_io_priority(h, io));
    }
    if let Some(aff) = need_aff {
        record(
            unsafe { SetProcessAffinityMask(h, aff as usize) }
                .map_err(|e| map_set_error("SetProcessAffinityMask", e)),
        );
    }

    if denied {
        ApplyOutcome::AccessDenied
    } else if !errors.is_empty() {
        ApplyOutcome::Failed(errors.join("; "))
    } else {
        ApplyOutcome::Applied
    }
}

/// Which process-level resource layers transitioned from constrained in `prev` to unconstrained
/// (`Default` / `All`) in `next`, requiring explicit reset on retained owned processes
/// (verified 1:1 against `proofs/limits.py` table `R`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct LayerRelaxation {
    pub reset_priority: bool,
    pub reset_io: bool,
    pub reset_affinity: bool,
}

impl LayerRelaxation {
    pub fn any(self) -> bool {
        self.reset_priority || self.reset_io || self.reset_affinity
    }
}

pub fn plan_layer_relaxations_raw(
    has_prev: bool,
    prev_prio_constrained: bool,
    prev_io_constrained: bool,
    prev_aff_constrained: bool,
    next_prio_constrained: bool,
    next_io_constrained: bool,
    next_aff_constrained: bool,
) -> LayerRelaxation {
    LayerRelaxation {
        reset_priority: has_prev && prev_prio_constrained && !next_prio_constrained,
        reset_io: has_prev && prev_io_constrained && !next_io_constrained,
        reset_affinity: has_prev && prev_aff_constrained && !next_aff_constrained,
    }
}

pub fn plan_layer_relaxations(
    prev: Option<&EffectivePolicy>,
    next: &EffectivePolicy,
) -> LayerRelaxation {
    match prev {
        None => LayerRelaxation::default(),
        Some(p) => plan_layer_relaxations_raw(
            true,
            p.priority != CpuPriority::Default,
            p.io_priority != IoPriority::Default,
            p.affinity_mask.is_some(),
            next.priority != CpuPriority::Default,
            next.io_priority != IoPriority::Default,
            next.affinity_mask.is_some(),
        ),
    }
}

/// Ownership-safe restore predicate (verified 1:1 against `proofs/limits.py` table `U`):
/// restore a PID previously matched by an item iff it is NOT currently owned by any active limited item.
pub fn should_restore_pid(in_prev_scope: bool, in_active_owned: bool) -> bool {
    in_prev_scope && !in_active_owned
}

/// Explicitly reset relaxed layers (`Normal` priority, `Normal` I/O, full `system_affinity_mask`)
/// on a running process after its policy narrowed/relaxed individual fields to `Default`/`All`.
pub fn apply_layer_relaxations_to_pid(
    pid: u32,
    proc_name: &str,
    expected_create_time: Option<i64>,
    relax: LayerRelaxation,
) -> ApplyOutcome {
    if !relax.any() {
        return ApplyOutcome::AlreadyCompliant;
    }
    if is_protected_pid(pid, std::process::id(), proc_name) {
        return ApplyOutcome::Protected;
    }
    let state = match read_process_state_checked(pid, expected_create_time) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Some(path) = &state.image_path {
        if is_critical_process(path) {
            return ApplyOutcome::Protected;
        }
    }

    let need_prio = relax.reset_priority && state.priority_class != NORMAL_PRIORITY_CLASS.0;
    let need_io = relax.reset_io
        && nt_io_fns().set.is_some()
        && state.io_priority.is_some_and(|v| v != IO_PRIORITY_NORMAL);
    let need_aff = relax.reset_affinity
        && state
            .affinity_mask
            .is_some_and(|cur| state.system_affinity_mask != 0 && cur != state.system_affinity_mask);

    if !need_prio && !need_io && !need_aff {
        return ApplyOutcome::AlreadyCompliant;
    }

    let h = match unsafe {
        OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    } {
        Ok(h) => match OwnedHandle::new(h) {
            Some(oh) => oh,
            None => return ApplyOutcome::Exited,
        },
        Err(e) => return map_open_error(e),
    };
    // Fail-closed PID-reuse check across snapshot and both OpenProcess handles.
    let ct2 = query_create_time_handle(h.raw());
    if expected_create_time.is_some() && ct2 != expected_create_time {
        return ApplyOutcome::Exited;
    }
    if state.create_time.is_none() || ct2.is_none() || state.create_time != ct2 {
        return ApplyOutcome::Exited;
    }
    if let Some(path) = query_image_path_handle(h.raw()) {
        if is_critical_process(&path) {
            return ApplyOutcome::Protected;
        }
    }
    let fresh = match read_state_from_handle(h.raw()) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let need_prio = relax.reset_priority && fresh.priority_class != NORMAL_PRIORITY_CLASS.0;
    let need_io = relax.reset_io
        && nt_io_fns().set.is_some()
        && fresh.io_priority.is_some_and(|v| v != IO_PRIORITY_NORMAL);
    let need_aff = relax.reset_affinity
        && fresh
            .affinity_mask
            .is_some_and(|cur| fresh.system_affinity_mask != 0 && cur != fresh.system_affinity_mask);
    if !need_prio && !need_io && !need_aff {
        return ApplyOutcome::AlreadyCompliant;
    }

    let mut errors = vec![];
    let mut denied = false;
    let mut record = |res: Result<(), ApplyOutcome>| match res {
        Ok(()) => {}
        Err(ApplyOutcome::AccessDenied) => denied = true,
        Err(ApplyOutcome::Failed(msg)) => errors.push(msg),
        Err(ApplyOutcome::Exited) => errors.push("process exited during layer relaxation".into()),
        Err(ApplyOutcome::Protected) => errors.push("protected process".into()),
        Err(ApplyOutcome::Applied | ApplyOutcome::AlreadyCompliant | ApplyOutcome::Restored) => {}
    };

    if need_prio {
        record(
            unsafe { SetPriorityClass(h.raw(), NORMAL_PRIORITY_CLASS) }
                .map_err(|e| map_set_error("SetPriorityClass", e)),
        );
    }
    if need_io {
        record(set_io_priority(h.raw(), IO_PRIORITY_NORMAL));
    }
    if need_aff {
        record(
            unsafe { SetProcessAffinityMask(h.raw(), fresh.system_affinity_mask as usize) }
                .map_err(|e| map_set_error("SetProcessAffinityMask", e)),
        );
    }

    if denied {
        ApplyOutcome::AccessDenied
    } else if !errors.is_empty() {
        ApplyOutcome::Failed(errors.join("; "))
    } else {
        ApplyOutcome::Restored
    }
}

/// Idempotently apply `policy` to `pid`, verifying `expected_create_time` (fail-closed) against PID reuse.
/// Never touches self PID, PID <= 4, or critical system processes; never elevates or prompts UAC.
pub fn apply_to_pid_checked(
    pid: u32,
    proc_name: &str,
    expected_create_time: Option<i64>,
    policy: &EffectivePolicy,
) -> ApplyOutcome {
    if is_protected_pid(pid, std::process::id(), proc_name) {
        return ApplyOutcome::Protected;
    }
    let state = match read_process_state_checked(pid, expected_create_time) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Some(path) = &state.image_path {
        if is_critical_process(path) {
            return ApplyOutcome::Protected;
        }
    }
    if is_compliant(&state, policy) {
        return ApplyOutcome::AlreadyCompliant;
    }
    let h = match unsafe {
        OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    } {
        Ok(h) => match OwnedHandle::new(h) {
            Some(oh) => oh,
            None => return ApplyOutcome::Exited,
        },
        Err(e) => return map_open_error(e),
    };
    // Fail-closed guard against PID reuse between snapshot, read probe, and SET_INFORMATION open.
    let ct2 = query_create_time_handle(h.raw());
    if expected_create_time.is_some() && ct2 != expected_create_time {
        return ApplyOutcome::Exited;
    }
    if state.create_time.is_none() || ct2.is_none() || state.create_time != ct2 {
        return ApplyOutcome::Exited;
    }
    if let Some(path) = query_image_path_handle(h.raw()) {
        if is_critical_process(&path) {
            return ApplyOutcome::Protected;
        }
    }
    let fresh = match read_state_from_handle(h.raw()) {
        Ok(s) => s,
        Err(e) => return e,
    };
    apply_diff_with_handle(h.raw(), &fresh, policy)
}

pub fn apply_to_pid(pid: u32, proc_name: &str, policy: &EffectivePolicy) -> ApplyOutcome {
    apply_to_pid_checked(pid, proc_name, None, policy)
}

/// Restore a process to Windows defaults (`Normal` priority, EcoQoS off/default, `Normal` I/O, full `system_mask`),
/// verifying `expected_create_time` (fail-closed) against PID reuse.
///
/// NOTE: If the process was launched inside a tracking Job Object with priority/affinity limits,
/// callers MUST clear/update the Job Object limits via `JobRegistry::clear_and_remove` / `update_limits`
/// BEFORE calling `restore_pid_checked`, otherwise Windows silently clamps priority & affinity to the Job!
pub fn restore_pid_checked(
    pid: u32,
    proc_name: &str,
    expected_create_time: Option<i64>,
) -> ApplyOutcome {
    if is_protected_pid(pid, std::process::id(), proc_name) {
        return ApplyOutcome::Protected;
    }
    let state = match read_process_state_checked(pid, expected_create_time) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Some(path) = &state.image_path {
        if is_critical_process(path) {
            return ApplyOutcome::Protected;
        }
    }

    let need_eco = state.eco_qos == Some(true);
    let need_prio = state.priority_class != NORMAL_PRIORITY_CLASS.0;
    let need_io = state.io_priority.is_some_and(|v| v != IO_PRIORITY_NORMAL);
    let need_aff = state
        .affinity_mask
        .is_some_and(|cur| state.system_affinity_mask != 0 && cur != state.system_affinity_mask);

    if !need_eco && !need_prio && !need_io && !need_aff {
        return ApplyOutcome::AlreadyCompliant;
    }

    let h = match unsafe {
        OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
    } {
        Ok(h) => match OwnedHandle::new(h) {
            Some(oh) => oh,
            None => return ApplyOutcome::Exited,
        },
        Err(e) => return map_open_error(e),
    };
    // Fail-closed guard against PID reuse between snapshot, read probe, and SET_INFORMATION open.
    let ct2 = query_create_time_handle(h.raw());
    if expected_create_time.is_some() && ct2 != expected_create_time {
        return ApplyOutcome::Exited;
    }
    if state.create_time.is_none() || ct2.is_none() || state.create_time != ct2 {
        return ApplyOutcome::Exited;
    }
    if let Some(path) = query_image_path_handle(h.raw()) {
        if is_critical_process(&path) {
            return ApplyOutcome::Protected;
        }
    }
    let fresh = match read_state_from_handle(h.raw()) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let need_eco = fresh.eco_qos == Some(true);
    let need_prio = fresh.priority_class != NORMAL_PRIORITY_CLASS.0;
    let need_io = nt_io_fns().set.is_some() && fresh.io_priority.is_some_and(|v| v != IO_PRIORITY_NORMAL);
    let need_aff = fresh
        .affinity_mask
        .is_some_and(|cur| fresh.system_affinity_mask != 0 && cur != fresh.system_affinity_mask);
    if !need_eco && !need_prio && !need_io && !need_aff {
        return ApplyOutcome::AlreadyCompliant;
    }

    let mut errors = vec![];
    let mut denied = false;
    let mut record = |res: Result<(), ApplyOutcome>| match res {
        Ok(()) => {}
        Err(ApplyOutcome::AccessDenied) => denied = true,
        Err(ApplyOutcome::Failed(msg)) => errors.push(msg),
        Err(ApplyOutcome::Exited) => errors.push("process exited during restore".into()),
        Err(ApplyOutcome::Protected) => errors.push("protected process".into()),
        Err(ApplyOutcome::Applied | ApplyOutcome::AlreadyCompliant | ApplyOutcome::Restored) => {}
    };

    if need_eco {
        record(set_eco_qos_handle(h.raw(), false));
    }
    if need_prio {
        record(
            unsafe { SetPriorityClass(h.raw(), NORMAL_PRIORITY_CLASS) }
                .map_err(|e| map_set_error("SetPriorityClass", e)),
        );
    }
    if need_io {
        record(set_io_priority(h.raw(), IO_PRIORITY_NORMAL));
    }
    if need_aff {
        record(
            unsafe { SetProcessAffinityMask(h.raw(), fresh.system_affinity_mask as usize) }
                .map_err(|e| map_set_error("SetProcessAffinityMask", e)),
        );
    }

    if denied {
        ApplyOutcome::AccessDenied
    } else if !errors.is_empty() {
        ApplyOutcome::Failed(errors.join("; "))
    } else {
        ApplyOutcome::Restored
    }
}

pub fn restore_pid(pid: u32, proc_name: &str) -> ApplyOutcome {
    restore_pid_checked(pid, proc_name, None)
}

// ---------------------------------------------------------------- non-killing Job Object & JobRegistry

/// RAII wrapper around an anonymous Win32 Job Object that NEVER sets `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub struct JobHandle(HANDLE);

// SAFETY: Win32 Job Object handles are process-wide kernel objects safe to send/share across threads.
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl JobHandle {
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Create an anonymous non-killing Job Object and apply priority/affinity inheritance limits from `policy`.
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` is NEVER set, so exiting/restarting LogonLoom never kills managed apps.
pub fn create_tracking_job(policy: &EffectivePolicy) -> Result<JobHandle, String> {
    let h = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(|e| format!("CreateJobObjectW: {e}"))?;
    if h.is_invalid() || h.0.is_null() {
        return Err("CreateJobObjectW returned invalid handle".into());
    }
    let job = JobHandle(h);
    configure_job_limits(&job, Some(policy))?;
    Ok(job)
}

/// Update or clear (`policy == None`) priority/affinity limits on a tracking Job Object.
/// Must be called BEFORE restoring or relaxing limits on processes assigned to this Job.
pub fn configure_job_limits(job: &JobHandle, policy: Option<&EffectivePolicy>) -> Result<(), String> {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut flags = JOB_OBJECT_LIMIT(0);

    if let Some(p) = policy {
        if let Some(prio) = p.priority.to_win32_class() {
            flags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
            info.BasicLimitInformation.PriorityClass = prio.0;
        }
        if let Some(aff) = p.affinity_mask {
            let sys = topology().system_mask;
            let eff = if sys != 0 { aff & sys } else { aff };
            if eff != 0 {
                flags |= JOB_OBJECT_LIMIT_AFFINITY;
                info.BasicLimitInformation.Affinity = eff as usize;
            }
        }
    }

    // Hard safety invariant: NEVER set KILL_ON_JOB_CLOSE.
    flags = JOB_OBJECT_LIMIT(flags.0 & !JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0);
    info.BasicLimitInformation.LimitFlags = flags;

    let set_once = |i: &JOBOBJECT_EXTENDED_LIMIT_INFORMATION| unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            i as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if let Err(e) = set_once(&info) {
        // On multi-group (>64 CPU) machines, fall back cleanly to priority-only if cross-group affinity is rejected.
        if topology().processor_groups > 1 && (flags.0 & JOB_OBJECT_LIMIT_AFFINITY.0) != 0 {
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT(flags.0 & !JOB_OBJECT_LIMIT_AFFINITY.0);
            info.BasicLimitInformation.Affinity = 0;
            return set_once(&info).map_err(|e2| format!("SetInformationJobObject: {e2}"));
        }
        return Err(format!("SetInformationJobObject: {e}"));
    }
    Ok(())
}

pub fn assign_handle_to_job(job: &JobHandle, process_handle: HANDLE) -> Result<(), String> {
    unsafe { AssignProcessToJobObject(job.raw(), process_handle) }
        .map_err(|e| format!("AssignProcessToJobObject: {e}"))
}

/// Query all active process IDs currently assigned to `job` via `JobObjectBasicProcessIdList`.
pub fn query_job_pids(job: &JobHandle) -> Result<Vec<u32>, String> {
    let header_bytes = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
    let mut cap_pids: usize = 64;

    for _ in 0..8 {
        let total_bytes = header_bytes + cap_pids * std::mem::size_of::<usize>();
        let mut buf: Vec<usize> = vec![0; total_bytes.div_ceil(std::mem::size_of::<usize>())];
        let buf_bytes = buf.len() * std::mem::size_of::<usize>();

        match unsafe {
            QueryInformationJobObject(
                Some(job.raw()),
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr() as *mut _,
                buf_bytes as u32,
                None,
            )
        } {
            Ok(()) => {
                let hdr = unsafe { &*(buf.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST) };
                let assigned = hdr.NumberOfAssignedProcesses as usize;
                let in_list = hdr.NumberOfProcessIdsInList as usize;
                let max_fit = (buf_bytes.saturating_sub(header_bytes)) / std::mem::size_of::<usize>();
                if in_list < assigned {
                    cap_pids = assigned.max(cap_pids * 2).saturating_add(16);
                    continue;
                }
                let count = in_list.min(max_fit);
                let list_ptr = unsafe { (buf.as_ptr() as *const u8).add(header_bytes) as *const usize };
                let slice = unsafe { std::slice::from_raw_parts(list_ptr, count) };
                return Ok(slice.iter().map(|&p| p as u32).filter(|&p| p > 4).collect());
            }
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                let hdr = unsafe { &*(buf.as_ptr() as *const JOBOBJECT_BASIC_PROCESS_ID_LIST) };
                let assigned = hdr.NumberOfAssignedProcesses as usize;
                cap_pids = assigned.max(cap_pids * 2).saturating_add(16);
            }
            Err(e) => return Err(format!("QueryInformationJobObject(BasicProcessIdList): {e}")),
        }
    }
    Err("JobObjectBasicProcessIdList kept growing".into())
}

/// In-memory registry of active non-killing Job Objects owned by the tray / runner, keyed by `item.id`.
#[derive(Default)]
pub struct JobRegistry {
    jobs: Mutex<HashMap<String, Vec<JobHandle>>>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, item_id: &str, job: JobHandle) {
        let mut map = self.jobs.lock().unwrap();
        let entry = map.entry(item_id.to_string()).or_default();
        // Prune dead jobs for this item while registering a new launch.
        entry.retain(|j| query_job_pids(j).map(|p| !p.is_empty()).unwrap_or(false));
        entry.push(job);
    }

    /// Union of active PIDs across all tracking Jobs for `item_id`, pruning empty jobs automatically.
    pub fn pids_for(&self, item_id: &str) -> Vec<u32> {
        let mut map = self.jobs.lock().unwrap();
        let Some(list) = map.get_mut(item_id) else {
            return vec![];
        };
        let mut seen = HashSet::new();
        let mut out = vec![];
        list.retain(|j| match query_job_pids(j) {
            Ok(pids) if !pids.is_empty() => {
                for pid in pids {
                    if seen.insert(pid) {
                        out.push(pid);
                    }
                }
                true
            }
            _ => false,
        });
        if list.is_empty() {
            map.remove(item_id);
        }
        out
    }

    /// Update or clear (`None`) limits on every Job tracking `item_id`.
    /// Must be called before relaxing/restoring process priority or affinity!
    pub fn update_limits(&self, item_id: &str, policy: Option<&EffectivePolicy>) {
        let map = self.jobs.lock().unwrap();
        if let Some(list) = map.get(item_id) {
            for j in list {
                let _ = configure_job_limits(j, policy);
            }
        }
    }

    /// Clear all Job limits (so processes can be restored to defaults) and drop the tracking handles.
    pub fn clear_and_remove(&self, item_id: &str) -> Vec<u32> {
        let mut map = self.jobs.lock().unwrap();
        let Some(list) = map.remove(item_id) else {
            return vec![];
        };
        let mut seen = HashSet::new();
        let mut pids = vec![];
        for j in &list {
            if let Ok(p) = query_job_pids(j) {
                for pid in p {
                    if seen.insert(pid) {
                        pids.push(pid);
                    }
                }
            }
            let _ = configure_job_limits(j, None);
        }
        pids
    }

    pub fn has_job(&self, item_id: &str) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .get(item_id)
            .is_some_and(|v| !v.is_empty())
    }

    pub fn item_ids(&self) -> Vec<String> {
        self.jobs.lock().unwrap().keys().cloned().collect()
    }

    /// Clear Job limits on ALL tracked jobs and drop handles (used on clean tray exit so a
    /// restarted tray can still restore or relax limits on still-running apps).
    pub fn clear_all_limits(&self) {
        let mut map = self.jobs.lock().unwrap();
        for (_, list) in map.drain() {
            for j in &list {
                let _ = configure_job_limits(j, None);
            }
        }
    }

    pub fn prune_empty(&self) {
        let mut map = self.jobs.lock().unwrap();
        map.retain(|_, list| {
            list.retain(|j| query_job_pids(j).map(|p| !p.is_empty()).unwrap_or(false));
            !list.is_empty()
        });
    }
}

/// Process-wide JobRegistry owned by long-lived hosts (the tray process or selftest).
pub fn global_jobs() -> &'static JobRegistry {
    static REG: OnceLock<JobRegistry> = OnceLock::new();
    REG.get_or_init(JobRegistry::new)
}

static JOB_OWNER_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Mark whether this process owns a long-lived `global_jobs()` registry (true in tray / selftest,
/// false in short-lived CLI `--launch-managed` so exiting CLI never strands an un-clearable Job).
pub fn set_job_owner_active(active: bool) {
    JOB_OWNER_ACTIVE.store(active, AtomicOrdering::SeqCst);
}

pub fn is_job_owner_active() -> bool {
    JOB_OWNER_ACTIVE.load(AtomicOrdering::SeqCst)
}

// ---------------------------------------------------------------- root-scoped Win32 wake events

fn is_default_production_root() -> bool {
    if core::test_dir().is_some() || cfg!(test) {
        return false;
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return false;
    };
    let default_root = std::path::PathBuf::from(local).join("LogonLoom");
    let cur = procs::normalize(&core::paths::root().to_string_lossy());
    let def = procs::normalize(&default_root.to_string_lossy());
    !cur.is_empty() && cur == def
}

/// Build a per-session, root-isolated Win32 event name so `LOGONLOOM_TEST`, `--selftest`
/// (`paths::set_root(tmp)`), and unit tests never wake or interfere with the live production tray.
pub fn scoped_event_name(kind: &str) -> String {
    if is_default_production_root() {
        format!("Local\\LogonLoom.{kind}")
    } else {
        let root = procs::normalize(&core::paths::root().to_string_lossy());
        let h = root
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
        format!("Local\\LogonLoom.{kind}.Test.{h:016x}")
    }
}

/// RAII wrapper around a Win32 Event HANDLE.
pub struct SyncEvent(HANDLE);

// SAFETY: Win32 Event kernel handles are safe to send/share across threads.
unsafe impl Send for SyncEvent {}
unsafe impl Sync for SyncEvent {}

impl SyncEvent {
    pub fn create_named(kind: &str, manual_reset: bool) -> Result<Self, String> {
        let name = core::wide(&scoped_event_name(kind));
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR(name.as_ptr())) }
            .map_err(|e| format!("CreateEventW({kind}): {e}"))?;
        if h.is_invalid() || h.0.is_null() {
            return Err(format!("CreateEventW({kind}) returned invalid handle"));
        }
        Ok(SyncEvent(h))
    }

    pub fn create_unnamed(manual_reset: bool) -> Result<Self, String> {
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW: {e}"))?;
        if h.is_invalid() || h.0.is_null() {
            return Err("CreateEventW returned invalid handle".into());
        }
        Ok(SyncEvent(h))
    }

    pub fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for SyncEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn signal_named_event(kind: &str) {
    let name = core::wide(&scoped_event_name(kind));
    if let Ok(h) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) } {
        if let Some(oh) = OwnedHandle::new(h) {
            unsafe {
                let _ = SetEvent(oh.raw());
            }
        }
    }
}

/// Wake the resident tray (for the same root/test dir) after config changes or `--apply-limits`.
pub fn notify_tray_limits_changed() {
    signal_named_event("LimitsWake");
}

/// Wake the resident tray (for the same root/test dir) to schedule `+5s / +15s / +45s` burst rescans.
pub fn notify_tray_launch_burst() {
    signal_named_event("LimitsBurst");
}

// ---------------------------------------------------------------- inspection, batch apply & JSON reports

#[derive(Serialize, Clone, Debug)]
pub struct TopologyJson {
    pub is_hybrid: bool,
    pub logical_cpus: u32,
    pub system_mask: String,
    pub e_cores_mask: String,
    pub single_core_mask: String,
}

impl TopologyJson {
    pub fn from_topology(t: &CpuTopology) -> Self {
        TopologyJson {
            is_hybrid: t.is_hybrid,
            logical_cpus: t.logical_cpus,
            system_mask: format!("0x{:x}", t.system_mask),
            e_cores_mask: format!("0x{:x}", t.e_cores_mask),
            single_core_mask: format!("0x{:x}", t.single_core_mask),
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct EffectivePolicyJson {
    pub priority: CpuPriority,
    pub efficiency_mode: bool,
    pub io_priority: IoPriority,
    pub affinity_mask: Option<String>,
}

impl EffectivePolicyJson {
    pub fn from_policy(p: &EffectivePolicy) -> Self {
        EffectivePolicyJson {
            priority: p.priority,
            efficiency_mode: p.efficiency_mode,
            io_priority: p.io_priority,
            affinity_mask: p.affinity_mask.map(|m| format!("0x{:x}", m)),
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct MatchedProcessCheckJson {
    pub pid: u32,
    pub name: String,
    pub path: Option<String>,
    pub match_reason: MatchReason,
    pub actual_priority: Option<String>,
    pub actual_eco_qos: Option<bool>,
    pub actual_io_priority: Option<String>,
    pub actual_affinity_mask: Option<String>,
    pub compliant: bool,
    pub access_denied: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct ItemLimitsCheckJson {
    pub preset: LimitPreset,
    pub effective: Option<EffectivePolicyJson>,
    pub matched_processes: Vec<MatchedProcessCheckJson>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProcessApplyReport {
    pub pid: u32,
    pub name: String,
    pub path: Option<String>,
    pub match_reason: MatchReason,
    pub outcome: ApplyOutcome,
}

#[derive(Serialize, Clone, Debug)]
pub struct ItemApplyReport {
    pub id: String,
    pub name: String,
    pub preset: LimitPreset,
    pub effective: Option<EffectivePolicyJson>,
    pub applied: usize,
    pub already_compliant: usize,
    pub access_denied: usize,
    pub failed: usize,
    pub processes: Vec<ProcessApplyReport>,
}

/// Concise summary string for CLI plain-text `--check` output.
pub fn format_summary_line(limits: &ResourceLimits, topo: &CpuTopology) -> String {
    let Some(ep) = resolve_policy(limits, topo) else {
        return format!("{:?} (inactive)", limits.preset);
    };
    let mut parts: Vec<String> = vec![];
    if ep.priority != CpuPriority::Default {
        parts.push(format!("{:?}", ep.priority));
    }
    if ep.efficiency_mode {
        parts.push("EcoQoS".into());
    }
    if ep.io_priority != IoPriority::Default {
        parts.push(format!("{:?} IO", ep.io_priority));
    }
    if let Some(m) = ep.affinity_mask {
        parts.push(format!("0x{:x}", m));
    }
    format!("{:?} ({})", limits.preset, parts.join(", "))
}

/// Compute deterministic cross-item PID ownership across ALL enabled, non-pending, effective items.
pub fn compute_active_owners(
    cfg: &ManagedConfig,
    jobs: Option<&JobRegistry>,
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> HashMap<u32, OwnershipKey> {
    let topo = topology();
    let mut candidates: Vec<(u32, OwnershipKey)> = vec![];
    for it in &cfg.items {
        if !it.enabled || it.pending {
            continue;
        }
        if resolve_policy(&it.limits, topo).is_none() {
            continue;
        }
        let job_pids = jobs.map(|j| j.pids_for(&it.id)).unwrap_or_default();
        let matched = collect_item_matches(it, &it.limits, &job_pids, list, cache);
        for (pid, reason) in matched {
            candidates.push((
                pid,
                OwnershipKey {
                    reason,
                    group: it.group,
                    order: it.order,
                    id: it.id.clone(),
                },
            ));
        }
    }
    resolve_pid_owners(candidates)
}

/// Convenience set of all PIDs currently owned by any active limited item in `cfg`.
pub fn compute_active_owned_pids(
    cfg: &ManagedConfig,
    jobs: Option<&JobRegistry>,
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> HashSet<u32> {
    compute_active_owners(cfg, jobs, list, cache).into_keys().collect()
}

/// Strictly read-only inspection of all configured items' limits against live running processes.
pub fn inspect_config_limits(
    cfg: &ManagedConfig,
    jobs: Option<&JobRegistry>,
) -> Result<HashMap<String, ItemLimitsCheckJson>, String> {
    let topo = topology();
    let list = procs::in_session_checked()?;
    let mut cache = PathCache::new();
    let by_pid: HashMap<u32, &procs::Proc> = list.iter().map(|p| (p.pid, p)).collect();

    let owners = compute_active_owners(cfg, jobs, &list, &mut cache);
    let mut owned_by_item: HashMap<String, Vec<(u32, MatchReason)>> = HashMap::new();
    for (pid, key) in owners {
        owned_by_item.entry(key.id).or_default().push((pid, key.reason));
    }

    let mut out: HashMap<String, ItemLimitsCheckJson> = HashMap::new();
    for it in &cfg.items {
        if it.limits.preset == LimitPreset::None {
            continue;
        }
        let ep = resolve_policy(&it.limits, topo);
        let mut matched_processes = vec![];
        if let (Some(policy), Some(mut pids)) = (ep, owned_by_item.remove(&it.id)) {
            pids.sort_by_key(|&(pid, reason)| (reason.rank(), pid));
            for (pid, reason) in pids {
                let proc_info = by_pid.get(&pid).copied();
                let name = proc_info.map(|p| p.name.clone()).unwrap_or_default();
                let expected_ct = proc_info.map(|p| p.create_time);
                let cached_path = proc_info.and_then(|p| cache.resolve(p).map(str::to_string));
                match read_process_state_checked(pid, expected_ct) {
                    Ok(st) => {
                        let path = st.image_path.clone().or(cached_path);
                        let compliant = is_compliant(&st, &policy);
                        matched_processes.push(MatchedProcessCheckJson {
                            pid,
                            name,
                            path,
                            match_reason: reason,
                            actual_priority: Some(win32_priority_name(st.priority_class).into()),
                            actual_eco_qos: st.eco_qos,
                            actual_io_priority: st.io_priority.map(|v| nt_io_priority_name(v).into()),
                            actual_affinity_mask: st.affinity_mask.map(|m| format!("0x{:x}", m)),
                            compliant,
                            access_denied: false,
                        });
                    }
                    Err(ApplyOutcome::AccessDenied) => {
                        matched_processes.push(MatchedProcessCheckJson {
                            pid,
                            name,
                            path: cached_path,
                            match_reason: reason,
                            actual_priority: None,
                            actual_eco_qos: None,
                            actual_io_priority: None,
                            actual_affinity_mask: None,
                            compliant: false,
                            access_denied: true,
                        });
                    }
                    Err(ApplyOutcome::Exited | ApplyOutcome::Protected | ApplyOutcome::Failed(_))
                    | Err(
                        ApplyOutcome::Applied | ApplyOutcome::AlreadyCompliant | ApplyOutcome::Restored,
                    ) => {}
                }
            }
        }
        out.insert(
            it.id.clone(),
            ItemLimitsCheckJson {
                preset: it.limits.preset,
                effective: ep.as_ref().map(EffectivePolicyJson::from_policy),
                matched_processes,
            },
        );
    }
    Ok(out)
}

/// Apply configured limits to running processes using a caller-supplied process snapshot & `PathCache`.
/// Resolves multi-item PID ownership across ALL enabled items first so filtering via `only_ids`
/// never steals a PID owned by a higher-priority item.
pub fn apply_config_limits_with_procs(
    cfg: &ManagedConfig,
    only_ids: Option<&HashSet<String>>,
    jobs: Option<&JobRegistry>,
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> Vec<ItemApplyReport> {
    let topo = topology();
    let by_pid: HashMap<u32, &procs::Proc> = list.iter().map(|p| (p.pid, p)).collect();
    let mut policies: HashMap<String, EffectivePolicy> = HashMap::new();
    for it in &cfg.items {
        if it.enabled && !it.pending {
            if let Some(ep) = resolve_policy(&it.limits, topo) {
                policies.insert(it.id.clone(), ep);
            }
        }
    }

    let owners = compute_active_owners(cfg, jobs, list, cache);
    let mut owned_by_item: HashMap<String, Vec<(u32, MatchReason)>> = HashMap::new();
    for (pid, key) in owners {
        owned_by_item.entry(key.id).or_default().push((pid, key.reason));
    }

    let mut reports = vec![];
    for it in &cfg.items {
        if let Some(filter) = only_ids {
            if !filter.contains(&it.id) {
                continue;
            }
        }
        if !it.enabled || it.pending {
            continue;
        }
        let Some(&policy) = policies.get(&it.id) else {
            continue;
        };
        let mut rep = ItemApplyReport {
            id: it.id.clone(),
            name: it.name.clone(),
            preset: it.limits.preset,
            effective: Some(EffectivePolicyJson::from_policy(&policy)),
            applied: 0,
            already_compliant: 0,
            access_denied: 0,
            failed: 0,
            processes: vec![],
        };
        if let Some(mut pids) = owned_by_item.remove(&it.id) {
            pids.sort_by_key(|&(pid, reason)| (reason.rank(), pid));
            for (pid, reason) in pids {
                let proc_info = by_pid.get(&pid).copied();
                let name = proc_info.map(|p| p.name.clone()).unwrap_or_default();
                let expected_ct = proc_info.map(|p| p.create_time);
                let path = proc_info.and_then(|p| cache.resolve(p).map(str::to_string));
                let outcome = apply_to_pid_checked(pid, &name, expected_ct, &policy);
                match &outcome {
                    ApplyOutcome::Applied => rep.applied += 1,
                    ApplyOutcome::AlreadyCompliant => rep.already_compliant += 1,
                    ApplyOutcome::AccessDenied => rep.access_denied += 1,
                    ApplyOutcome::Failed(_) => rep.failed += 1,
                    ApplyOutcome::Exited | ApplyOutcome::Protected | ApplyOutcome::Restored => {}
                }
                if !matches!(outcome, ApplyOutcome::Exited | ApplyOutcome::Protected) {
                    rep.processes.push(ProcessApplyReport {
                        pid,
                        name,
                        path,
                        match_reason: reason,
                        outcome,
                    });
                }
            }
        }
        reports.push(rep);
    }
    reports
}

/// Snapshot current session processes, prune `cache`, and apply configured limits.
pub fn apply_config_limits(
    cfg: &ManagedConfig,
    only_ids: Option<&HashSet<String>>,
    jobs: Option<&JobRegistry>,
    cache: &mut PathCache,
) -> Result<Vec<ItemApplyReport>, String> {
    let list = procs::in_session_checked()?;
    cache.prune(&list);
    Ok(apply_config_limits_with_procs(cfg, only_ids, jobs, &list, cache))
}

/// Apply configured resource limits for one just-launched / already-running item in a single pass,
/// respecting cross-item PID ownership in `managed.json` (while still covering script PIDs with no
/// static match rule, or standalone selftest items absent from `managed.json`).
pub fn apply_for_launched_item(item: &ManagedItem, pid: Option<u32>, jobs: Option<&JobRegistry>) {
    let topo = topology();
    let Some(policy) = item.limits.resolve(topo) else {
        return;
    };
    let launch_pid = pid.filter(|&p| p > 4);
    let Ok(cfg) = ManagedConfig::try_load() else {
        if let Some(p) = launch_pid {
            let outcome = apply_to_pid(p, "", &policy);
            if matches!(outcome, ApplyOutcome::AccessDenied) {
                core::log(format!("limits: access denied on {} (pid {})", item.name, p));
            }
        }
        return;
    };
    if !cfg.items.iter().any(|x| x.id == item.id && x.enabled && !x.pending) {
        if let Some(p) = launch_pid {
            let outcome = apply_to_pid(p, "", &policy);
            if matches!(outcome, ApplyOutcome::AccessDenied) {
                core::log(format!("limits: access denied on {} (pid {})", item.name, p));
            }
        }
        return;
    }

    let Ok(list) = procs::in_session_checked() else {
        return;
    };
    let mut cache = PathCache::new();
    let by_pid: HashMap<u32, &procs::Proc> = list.iter().map(|p| (p.pid, p)).collect();
    let mut candidates: Vec<(u32, OwnershipKey)> = vec![];
    for it in &cfg.items {
        if !it.enabled || it.pending {
            continue;
        }
        if resolve_policy(&it.limits, topo).is_none() {
            continue;
        }
        let job_pids = jobs.map(|j| j.pids_for(&it.id)).unwrap_or_default();
        let matched = collect_item_matches(it, &it.limits, &job_pids, &list, &mut cache);
        for (mpid, reason) in matched {
            candidates.push((
                mpid,
                OwnershipKey {
                    reason,
                    group: it.group,
                    order: it.order,
                    id: it.id.clone(),
                },
            ));
        }
    }
    // Include the known launched PID for `item` (e.g. a `.cmd`/`.ps1` script with no `running_match`),
    // letting `resolve_pid_owners` arbitrate deterministically if a higher-priority item also claims it.
    if let Some(p) = launch_pid {
        candidates.push((
            p,
            OwnershipKey {
                reason: MatchReason::MainProcess,
                group: item.group,
                order: item.order,
                id: item.id.clone(),
            },
        ));
    }

    let owners = resolve_pid_owners(candidates);
    for (mpid, key) in owners {
        if key.id != item.id {
            continue;
        }
        let proc_info = by_pid.get(&mpid).copied();
        let name = proc_info.map(|p| p.name.as_str()).unwrap_or("");
        let expected_ct = proc_info.map(|p| p.create_time);
        let outcome = apply_to_pid_checked(mpid, name, expected_ct, &policy);
        if matches!(outcome, ApplyOutcome::AccessDenied) {
            core::log(format!("limits: access denied on {} (pid {})", item.name, mpid));
        }
    }
}

/// Restore processes previously matched by `prev_item` back to Windows defaults, skipping any PID
/// currently owned by an active limited item (`active_owned_pids`) via `should_restore_pid`.
/// Callers that already cleared a Job via `JobRegistry::clear_and_remove` pass those `extra_job_pids`.
pub fn restore_item_processes(
    prev_item: &ManagedItem,
    extra_job_pids: &[u32],
    active_owned_pids: &HashSet<u32>,
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> Vec<ProcessApplyReport> {
    let by_pid: HashMap<u32, &procs::Proc> = list.iter().map(|p| (p.pid, p)).collect();
    let matched = collect_item_matches(prev_item, &prev_item.limits, extra_job_pids, list, cache);
    let mut pids: Vec<(u32, MatchReason)> = matched.into_iter().collect();
    pids.sort_by_key(|&(pid, r)| (r.rank(), pid));
    let mut out = vec![];
    for (pid, reason) in pids {
        if !should_restore_pid(true, active_owned_pids.contains(&pid)) {
            continue;
        }
        let proc_info = by_pid.get(&pid).copied();
        let name = proc_info.map(|p| p.name.clone()).unwrap_or_default();
        let expected_ct = proc_info.map(|p| p.create_time);
        let path = proc_info.and_then(|p| cache.resolve(p).map(str::to_string));
        let outcome = restore_pid_checked(pid, &name, expected_ct);
        if !matches!(outcome, ApplyOutcome::Exited | ApplyOutcome::Protected) {
            out.push(ProcessApplyReport {
                pid,
                name,
                path,
                match_reason: reason,
                outcome,
            });
        }
    }
    out
}

/// Handle an active-to-active transition `(prev_item, prev_policy) -> (item, new_policy)`:
/// 1. Restores any dropped PIDs from `prev_item`'s scope (including `extra_cleared_job_pids` when
///    `include_children` flipped off) that are NOT currently owned by any active limited item.
/// 2. Resets any individual resource layers that relaxed from constrained to `Default`/`All` on
///    PIDs currently owned by `item`.
/// Returns `(relaxed_layer_reports, dropped_scope_restore_reports)`.
#[allow(clippy::too_many_arguments)]
pub fn apply_item_transition_delta(
    prev_item: Option<&ManagedItem>,
    prev_policy: Option<&EffectivePolicy>,
    extra_cleared_job_pids: &[u32],
    item: &ManagedItem,
    new_policy: &EffectivePolicy,
    active_owners: &HashMap<u32, OwnershipKey>,
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> (Vec<ProcessApplyReport>, Vec<ProcessApplyReport>) {
    let by_pid: HashMap<u32, &procs::Proc> = list.iter().map(|p| (p.pid, p)).collect();
    let active_owned_pids: HashSet<u32> = active_owners.keys().copied().collect();

    // 1. Scope narrowing / dropped companions & children restore.
    let dropped_reports = if let Some(prev) = prev_item {
        restore_item_processes(prev, extra_cleared_job_pids, &active_owned_pids, list, cache)
    } else if !extra_cleared_job_pids.is_empty() {
        let mut out = vec![];
        for &pid in extra_cleared_job_pids {
            if !should_restore_pid(true, active_owned_pids.contains(&pid)) {
                continue;
            }
            let proc_info = by_pid.get(&pid).copied();
            let name = proc_info.map(|p| p.name.clone()).unwrap_or_default();
            let expected_ct = proc_info.map(|p| p.create_time);
            let path = proc_info.and_then(|p| cache.resolve(p).map(str::to_string));
            let outcome = restore_pid_checked(pid, &name, expected_ct);
            if !matches!(outcome, ApplyOutcome::Exited | ApplyOutcome::Protected) {
                out.push(ProcessApplyReport {
                    pid,
                    name,
                    path,
                    match_reason: MatchReason::ChildTree,
                    outcome,
                });
            }
        }
        out
    } else {
        vec![]
    };

    // 2. Layer relaxation reset on retained owned PIDs of `item`.
    let relax = plan_layer_relaxations(prev_policy, new_policy);
    let mut relaxed_reports = vec![];
    if relax.any() {
        let mut owned: Vec<(u32, MatchReason)> = active_owners
            .iter()
            .filter(|(_, k)| k.id == item.id)
            .map(|(&pid, k)| (pid, k.reason))
            .collect();
        owned.sort_by_key(|&(pid, r)| (r.rank(), pid));
        for (pid, reason) in owned {
            let proc_info = by_pid.get(&pid).copied();
            let name = proc_info.map(|p| p.name.clone()).unwrap_or_default();
            let expected_ct = proc_info.map(|p| p.create_time);
            let path = proc_info.and_then(|p| cache.resolve(p).map(str::to_string));
            let outcome = apply_layer_relaxations_to_pid(pid, &name, expected_ct, relax);
            if !matches!(outcome, ApplyOutcome::Exited | ApplyOutcome::Protected) {
                relaxed_reports.push(ProcessApplyReport {
                    pid,
                    name,
                    path,
                    match_reason: reason,
                    outcome,
                });
            }
        }
    }

    (relaxed_reports, dropped_reports)
}

// ---------------------------------------------------------------- path cache, companion matching & related detection

/// Memoizes `image_path(pid)` keyed by `(pid, create_time)` for zero-syscall steady-state tray sweeps.
#[derive(Default)]
pub struct PathCache {
    entries: HashMap<(u32, i64), Option<String>>,
}

impl PathCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve<'a>(&'a mut self, p: &procs::Proc) -> Option<&'a str> {
        if let Some(path) = &p.path {
            return self
                .entries
                .entry((p.pid, p.create_time))
                .or_insert_with(|| Some(path.clone()))
                .as_deref();
        }
        self.entries
            .entry((p.pid, p.create_time))
            .or_insert_with(|| procs::image_path(p.pid))
            .as_deref()
    }

    pub fn prune(&mut self, live: &[procs::Proc]) {
        let alive: HashSet<(u32, i64)> = live.iter().map(|p| (p.pid, p.create_time)).collect();
        self.entries.retain(|k, _| alive.contains(k));
    }
}

/// Derive the anchor install directory and anchor exe name for `item`.
pub fn anchor_install_dir(item: &ManagedItem) -> Option<(String, String)> {
    let candidate = {
        let rm = item.running_match.trim().trim_matches('"');
        if !rm.is_empty() && rm.contains(['\\', '/']) {
            Some(core::expand_env(rm))
        } else {
            orchestrate::resolve_exe(&item.target)
        }
    }?;
    let p = Path::new(&candidate);
    let parent = p.parent()?.to_string_lossy().into_owned();
    let exe = p.file_name()?.to_string_lossy().into_owned();
    if parent.is_empty() || exe.is_empty() {
        return None;
    }
    Some((parent, exe))
}

/// Check whether a process matches one `extra_processes` entry (bare filename or full path).
pub fn matches_extra_process(spec: &str, proc_name: &str, proc_path: Option<&str>) -> bool {
    if is_critical_process(proc_name) || proc_path.is_some_and(is_critical_process) {
        return false;
    }
    let s = core::expand_env(spec.trim().trim_matches('"'));
    if s.is_empty() {
        return false;
    }
    if s.contains(['\\', '/']) {
        let long = procs::normalize(&s);
        let Some(want) = normalize_local_path_pure(&long, false)
            .or_else(|| normalize_local_path_pure(&s, false))
        else {
            return false;
        };
        let Some(actual) = proc_path.and_then(|p| {
            normalize_local_path_pure(p, false)
                .or_else(|| normalize_local_path_pure(&procs::normalize(p), false))
        }) else {
            return false;
        };
        want == actual
    } else {
        let mut want = exe_basename_lower(&s);
        if want.is_empty() {
            return false;
        }
        if !want.ends_with(".exe") {
            want.push_str(".exe");
        }
        if is_generic_host_name(&want) || is_critical_process(&want) {
            return false;
        }
        exe_basename_lower(proc_name) == want
    }
}

/// Find all live main PIDs in `list` matching `item`'s target / `running_match`.
pub fn find_main_pids(
    item: &ManagedItem,
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> Vec<u32> {
    let raw = if !item.running_match.trim().is_empty() {
        core::expand_env(item.running_match.trim().trim_matches('"'))
    } else {
        let Some(exe) = orchestrate::resolve_exe(&item.target) else {
            return vec![];
        };
        if is_generic_host_name(&exe) {
            return vec![];
        }
        exe
    };
    if raw.is_empty() {
        return vec![];
    }
    let is_path = raw.contains(['\\', '/']);
    let want_path = if is_path {
        let long = procs::normalize(&raw);
        normalize_local_path_pure(&long, false).or_else(|| normalize_local_path_pure(&raw, false))
    } else {
        None
    };
    let mut want_name = exe_basename_lower(want_path.as_deref().unwrap_or(&raw));
    if want_name.is_empty() {
        return vec![];
    }
    if !want_name.ends_with(".exe") {
        want_name.push_str(".exe");
    }
    if !is_path && (is_generic_host_name(&want_name) || is_critical_process(&want_name)) {
        return vec![];
    }

    let self_pid = std::process::id();
    let mut out = vec![];
    for p in list {
        if is_protected_pid(p.pid, self_pid, &p.name) {
            continue;
        }
        if exe_basename_lower(&p.name) != want_name {
            continue;
        }
        if !is_path {
            out.push(p.pid);
            continue;
        }
        if let Some(wp) = &want_path {
            if let Some(actual) = cache.resolve(p) {
                let norm = normalize_local_path_pure(actual, false)
                    .or_else(|| normalize_local_path_pure(&procs::normalize(actual), false));
                if norm.as_deref() == Some(wp.as_str()) {
                    out.push(p.pid);
                }
            }
        }
    }
    out
}

/// Collect all `(pid, MatchReason)` matches for one item against a live session snapshot.
pub fn collect_item_matches(
    item: &ManagedItem,
    limits: &ResourceLimits,
    job_pids: &[u32],
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> HashMap<u32, MatchReason> {
    let self_pid = std::process::id();
    let mut matches: HashMap<u32, MatchReason> = HashMap::new();
    let mut insert = |pid: u32, reason: MatchReason| {
        matches
            .entry(pid)
            .and_modify(|cur| {
                if reason.rank() < cur.rank() {
                    *cur = reason;
                }
            })
            .or_insert(reason);
    };

    let main_pids = find_main_pids(item, list, cache);
    for &pid in &main_pids {
        insert(pid, MatchReason::MainProcess);
    }

    if limits.include_children {
        let mut seeds = main_pids.clone();
        for &jp in job_pids {
            if jp > 4 && jp != self_pid {
                if let Some(p) = list.iter().find(|p| p.pid == jp) {
                    if !is_protected_pid(p.pid, self_pid, &p.name) {
                        insert(jp, MatchReason::ChildTree);
                        seeds.push(jp);
                    }
                }
            }
        }
        for (dpid, _) in expand_descendants_with_depth(&seeds, list) {
            if let Some(p) = list.iter().find(|p| p.pid == dpid) {
                if !is_protected_pid(p.pid, self_pid, &p.name) {
                    insert(dpid, MatchReason::ChildTree);
                }
            }
        }
    }

    if !limits.extra_processes.is_empty() {
        for p in list {
            if is_protected_pid(p.pid, self_pid, &p.name) {
                continue;
            }
            let path = cache.resolve(p).map(str::to_string);
            if limits
                .extra_processes
                .iter()
                .any(|spec| matches_extra_process(spec, &p.name, path.as_deref()))
            {
                insert(p.pid, MatchReason::ExtraProcess);
            }
        }
    }

    if limits.include_install_dir {
        if let Some((dir, exe)) = anchor_install_dir(item) {
            if let Ok(safe_dir) = check_safe_install_dir(&dir, &exe) {
                for p in list {
                    if is_protected_pid(p.pid, self_pid, &p.name) || is_generic_host_name(&p.name) {
                        continue;
                    }
                    if let Some(path) = cache.resolve(p) {
                        if !is_critical_process(path)
                            && !is_generic_host_name(path)
                            && dir_contains_path(&safe_dir, path)
                        {
                            insert(p.pid, MatchReason::InstallDir);
                        }
                    }
                }
            }
        }
    }

    matches
}

// ---------------------------------------------------------------- related-process detection (static + 15s observation diff)

/// Snapshot of session processes keyed by `(pid, create_time)` for before/after observation diffing.
#[derive(Clone, Debug, Default)]
pub struct ProcessSnapshot {
    pub seen: HashSet<(u32, i64)>,
}

impl ProcessSnapshot {
    pub fn from_procs(list: &[procs::Proc]) -> Self {
        ProcessSnapshot {
            seen: list.iter().map(|p| (p.pid, p.create_time)).collect(),
        }
    }
    pub fn capture() -> Result<Self, String> {
        Ok(Self::from_procs(&procs::in_session_checked()?))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DetectedProcess {
    pub pid: u32,
    pub create_time: i64,
    pub name: String,
    pub path: Option<String>,
    /// Relative path under the install dir (when applicable), e.g. `26.218.1108.0006\OneDrive.Sync.Service.exe`.
    pub rel_path: Option<String>,
    /// Tree depth (`0` = main process, `1` = child, `2` = grandchild, ...).
    pub depth: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RelatedScanResult {
    pub main_and_children: Vec<DetectedProcess>,
    pub install_dir: Option<String>,
    pub install_dir_unsafe: Option<UnsafeInstallDirReason>,
    pub install_dir_companions: Vec<DetectedProcess>,
    pub newly_appeared_other: Vec<DetectedProcess>,
}

/// Static scan of main process + multi-level child tree + safe install-dir companions.
pub fn detect_related_static(
    item: &ManagedItem,
    job_pids: &[u32],
    list: &[procs::Proc],
    cache: &mut PathCache,
) -> RelatedScanResult {
    detect_related_inner(item, job_pids, None, list, cache, system_safe_dir_env(), true)
}

/// Observation snapshot diff (e.g. 15s window): combines static groups plus newly appeared cross-dir processes.
pub fn diff_observation_snapshot(
    item: &ManagedItem,
    job_pids: &[u32],
    before: &ProcessSnapshot,
    after: &[procs::Proc],
    cache: &mut PathCache,
) -> RelatedScanResult {
    detect_related_inner(item, job_pids, Some(before), after, cache, system_safe_dir_env(), true)
}

pub fn detect_related_with_env(
    item: &ManagedItem,
    job_pids: &[u32],
    before: Option<&ProcessSnapshot>,
    list: &[procs::Proc],
    cache: &mut PathCache,
    env: &SafeDirEnv,
) -> RelatedScanResult {
    detect_related_inner(item, job_pids, before, list, cache, env, false)
}

fn detect_related_inner(
    item: &ManagedItem,
    job_pids: &[u32],
    before: Option<&ProcessSnapshot>,
    list: &[procs::Proc],
    cache: &mut PathCache,
    env: &SafeDirEnv,
    live_long_paths: bool,
) -> RelatedScanResult {
    let self_pid = std::process::id();
    let mut res = RelatedScanResult::default();
    let mut covered: HashSet<u32> = HashSet::new();

    // 1. Main processes + multi-level child tree (preserve true PPID depth before adding orphan Job PIDs).
    let main_pids = find_main_pids(item, list, cache);
    let mut main_seeds = Vec::new();
    for &mpid in &main_pids {
        if let Some(p) = list.iter().find(|p| p.pid == mpid) {
            if covered.insert(mpid) {
                main_seeds.push(mpid);
                res.main_and_children.push(DetectedProcess {
                    pid: p.pid,
                    create_time: p.create_time,
                    name: p.name.clone(),
                    path: cache.resolve(p).map(str::to_string),
                    rel_path: None,
                    depth: 0,
                });
            }
        }
    }
    for (dpid, depth) in expand_descendants_with_depth(&main_seeds, list) {
        if covered.insert(dpid) {
            if let Some(p) = list.iter().find(|p| p.pid == dpid) {
                if !is_protected_pid(p.pid, self_pid, &p.name) {
                    res.main_and_children.push(DetectedProcess {
                        pid: p.pid,
                        create_time: p.create_time,
                        name: p.name.clone(),
                        path: cache.resolve(p).map(str::to_string),
                        rel_path: None,
                        depth,
                    });
                }
            }
        }
    }
    // Add any remaining Job-tracked processes not reachable via live PPID chain (e.g. orphaned grandchildren),
    // then expand their descendants at depth + 1.
    let mut orphan_seeds = Vec::new();
    for &jp in job_pids {
        if jp > 4 && jp != self_pid && covered.insert(jp) {
            if let Some(p) = list.iter().find(|p| p.pid == jp) {
                if !is_protected_pid(p.pid, self_pid, &p.name) {
                    orphan_seeds.push(jp);
                    res.main_and_children.push(DetectedProcess {
                        pid: p.pid,
                        create_time: p.create_time,
                        name: p.name.clone(),
                        path: cache.resolve(p).map(str::to_string),
                        rel_path: None,
                        depth: 1,
                    });
                }
            }
        }
    }
    if !orphan_seeds.is_empty() {
        for (dpid, depth) in expand_descendants_with_depth(&orphan_seeds, list) {
            if covered.insert(dpid) {
                if let Some(p) = list.iter().find(|p| p.pid == dpid) {
                    if !is_protected_pid(p.pid, self_pid, &p.name) {
                        res.main_and_children.push(DetectedProcess {
                            pid: p.pid,
                            create_time: p.create_time,
                            name: p.name.clone(),
                            path: cache.resolve(p).map(str::to_string),
                            rel_path: None,
                            depth: depth + 1,
                        });
                    }
                }
            }
        }
    }

    // 2. Safe install directory companions.
    if let Some((dir, exe)) = anchor_install_dir(item) {
        res.install_dir = Some(dir.clone());
        let dir_check = if live_long_paths {
            check_safe_install_dir(&dir, &exe)
        } else {
            check_safe_install_dir_with_env(&dir, &exe, env)
        };
        match dir_check {
            Ok(safe_dir) => {
                for p in list {
                    if covered.contains(&p.pid)
                        || is_protected_pid(p.pid, self_pid, &p.name)
                        || is_generic_host_name(&p.name)
                    {
                        continue;
                    }
                    let Some(path) = cache.resolve(p).map(str::to_string) else {
                        continue;
                    };
                    if is_critical_process(&path) || is_generic_host_name(&path) {
                        continue;
                    }
                    if dir_contains_path(&safe_dir, &path) {
                        covered.insert(p.pid);
                        let rel = normalize_local_path_pure(&path, false)
                            .and_then(|np| np.strip_prefix(&safe_dir).map(str::to_string));
                        res.install_dir_companions.push(DetectedProcess {
                            pid: p.pid,
                            create_time: p.create_time,
                            name: p.name.clone(),
                            path: Some(path),
                            rel_path: rel,
                            depth: 0,
                        });
                    }
                }
            }
            Err(reason) => {
                res.install_dir_unsafe = Some(reason);
            }
        }
    }

    // 3. Newly appeared cross-directory processes during observation window (never auto-checked).
    if let Some(before) = before {
        for p in list {
            if covered.contains(&p.pid)
                || before.seen.contains(&(p.pid, p.create_time))
                || is_protected_pid(p.pid, self_pid, &p.name)
                || is_generic_host_name(&p.name)
            {
                continue;
            }
            let path = cache.resolve(p).map(str::to_string);
            if path.as_deref().is_some_and(|s| is_critical_process(s) || is_generic_host_name(s)) {
                continue;
            }
            res.newly_appeared_other.push(DetectedProcess {
                pid: p.pid,
                create_time: p.create_time,
                name: p.name.clone(),
                path,
                rel_path: None,
                depth: 0,
            });
        }
    }

    res
}

// ---------------------------------------------------------------- pure UI state helpers (Z3-proved in proofs/limits.py)

/// Toggle one logical-CPU bit inside `system_mask`, NEVER allowing the resulting mask to become `0`
/// (clicking the last remaining active core is a no-op; verified 1:1 in `proofs/limits.py` table `B`).
pub fn toggle_core_mask_bit(current_mask: u64, bit: u8, system_mask: u64) -> u64 {
    if system_mask == 0 {
        return 0;
    }
    let base = current_mask & system_mask;
    if bit >= 64 {
        return if base != 0 { base } else { system_mask };
    }
    let bit_mask = 1u64 << bit;
    if (bit_mask & system_mask) == 0 {
        return if base != 0 { base } else { system_mask };
    }
    let toggled = base ^ bit_mask;
    if toggled != 0 {
        toggled
    } else if base != 0 {
        base
    } else {
        bit_mask
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveLimitAction {
    None,
    Apply,
    Restore,
}

impl SaveLimitAction {
    pub fn code(self) -> u8 {
        match self {
            SaveLimitAction::None => 0,
            SaveLimitAction::Apply => 1,
            SaveLimitAction::Restore => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveToastKind {
    WillApplyOnLaunch,
    AppliedRunning,
    AccessDenied,
    RestoredRunning,
}

impl SaveToastKind {
    pub fn code(self) -> u8 {
        match self {
            SaveToastKind::WillApplyOnLaunch => 0,
            SaveToastKind::AppliedRunning => 1,
            SaveToastKind::AccessDenied => 2,
            SaveToastKind::RestoredRunning => 3,
        }
    }
}

/// Decide runtime limit action after saving `managed.json` (verified 1:1 in `proofs/limits.py` table `V`).
pub fn plan_save_action(prev_effective: bool, next_effective: bool) -> SaveLimitAction {
    match (prev_effective, next_effective) {
        (_, true) => SaveLimitAction::Apply,
        (true, false) => SaveLimitAction::Restore,
        (false, false) => SaveLimitAction::None,
    }
}

/// Classify the post-save Toast message from runtime apply/restore counts (verified 1:1 in `proofs/limits.py` table `V`).
/// `access_denied > 0` strictly dominates `applied`/`restored` so administrator-process failures are never hidden.
pub fn classify_save_toast(
    action: SaveLimitAction,
    applied: usize,
    access_denied: usize,
    restored: usize,
) -> SaveToastKind {
    match action {
        SaveLimitAction::None => SaveToastKind::WillApplyOnLaunch,
        SaveLimitAction::Apply => {
            if access_denied > 0 {
                SaveToastKind::AccessDenied
            } else if applied > 0 {
                SaveToastKind::AppliedRunning
            } else {
                SaveToastKind::WillApplyOnLaunch
            }
        }
        SaveLimitAction::Restore => {
            if access_denied > 0 {
                SaveToastKind::AccessDenied
            } else if restored > 0 {
                SaveToastKind::RestoredRunning
            } else {
                SaveToastKind::WillApplyOnLaunch
            }
        }
    }
}

/// Pure boolean gate for applying detected processes from the "Detect related processes…" dialog
/// (verified 1:1 in `proofs/limits.py` table `E`). Generic hosts and critical processes are ALWAYS rejected.
pub fn sanitize_detected_extra_facts(
    non_empty: bool,
    _is_path: bool,
    is_generic_host: bool,
    is_critical: bool,
) -> bool {
    non_empty && !is_generic_host && !is_critical
}

/// Sanitize a candidate process name or path selected in the "Detect related processes…" dialog.
/// Ensures applying detected processes NEVER adds empty/control/invalid strings, generic hosts,
/// or critical system processes.
pub fn sanitize_detected_extra(
    name_or_path: &str,
    is_path: bool,
    is_generic_host: bool,
    is_critical: bool,
) -> bool {
    let trimmed = name_or_path.trim().trim_matches('"').trim();
    let basic_ok = !trimmed.is_empty()
        && trimmed.encode_utf16().count() <= 400
        && !trimmed.chars().any(|c| c.is_control());
    if !basic_ok {
        return sanitize_detected_extra_facts(false, is_path, is_generic_host, is_critical);
    }
    let (valid_input, check_name) = if is_path {
        let ok = trimmed.contains(['\\', '/']) && normalize_local_path_pure(trimmed, false).is_some();
        (ok, trimmed.to_string())
    } else {
        let has_sep = trimmed.contains(['\\', '/']);
        let base = exe_basename_lower(trimmed);
        let ok = !has_sep && !base.is_empty();
        let norm = if base.ends_with(".exe") {
            base
        } else {
            format!("{base}.exe")
        };
        (ok, norm)
    };
    let generic = is_generic_host || is_generic_host_name(&check_name);
    let critical = is_critical || is_critical_process(&check_name);
    sanitize_detected_extra_facts(valid_input, is_path, generic, critical)
}

// ---------------------------------------------------------------- --selftest limits truth-table exporter (for proofs/limits.py)

/// `logonloom --selftest limits`: prints deterministic truth tables for all pure functions
/// verified by `proofs/limits.py`:
/// - `T <sys_mask> <cores_csv|none> <is_hybrid:0|1> <e_cores_mask> <single_core_mask>`
/// - `A <sys_mask> <e_cores_mask> <single_core_mask> <mode:0..3> <in_mask> <has_out:0|1> <out_mask>`
/// - `P <sys_mask> <e_cores_mask> <single_core_mask> <preset:0..2> <prio:0..5> <eco:0|1> <io:0..2> <aff_mode:0..3> <aff_in_mask> <eff:0|1> <out_prio> <out_eco> <out_io> <out_has_aff> <out_aff_mask>`
/// - `D <flags_bits> <safe:0|1>`
/// - `C <parent_pid> <parent_ct> <child_pid> <child_ppid> <child_ct> <valid:0|1>`
/// - `O <r1> <g1> <o1> <id1> <r2> <g2> <o2> <id2> <cmp:-1|0|1>`
pub fn print_selftest_table() {
    // 1. T: CpuTopology::from_cores
    let hybrid_cores = [
        CoreInfo { mask: 0x0003, efficiency_class: 1 },
        CoreInfo { mask: 0x000c, efficiency_class: 1 },
        CoreInfo { mask: 0x0030, efficiency_class: 1 },
        CoreInfo { mask: 0x00c0, efficiency_class: 1 },
        CoreInfo { mask: 0x0300, efficiency_class: 0 },
        CoreInfo { mask: 0x0c00, efficiency_class: 0 },
        CoreInfo { mask: 0x3000, efficiency_class: 0 },
        CoreInfo { mask: 0xc000, efficiency_class: 0 },
    ];
    let hybrid_unsorted = [
        CoreInfo { mask: 0xc000, efficiency_class: 0 },
        CoreInfo { mask: 0x0003, efficiency_class: 1 },
        CoreInfo { mask: 0x0300, efficiency_class: 0 },
        CoreInfo { mask: 0x00c0, efficiency_class: 1 },
        CoreInfo { mask: 0x3000, efficiency_class: 0 },
        CoreInfo { mask: 0x000c, efficiency_class: 1 },
        CoreInfo { mask: 0x0c00, efficiency_class: 0 },
        CoreInfo { mask: 0x0030, efficiency_class: 1 },
    ];
    let homogeneous_cores = [
        CoreInfo { mask: 0x0003, efficiency_class: 0 },
        CoreInfo { mask: 0x000c, efficiency_class: 0 },
        CoreInfo { mask: 0x0030, efficiency_class: 0 },
        CoreInfo { mask: 0x00c0, efficiency_class: 0 },
        CoreInfo { mask: 0x0300, efficiency_class: 0 },
        CoreInfo { mask: 0x0c00, efficiency_class: 0 },
        CoreInfo { mask: 0x3000, efficiency_class: 0 },
        CoreInfo { mask: 0xc000, efficiency_class: 0 },
    ];
    let three_tier = [
        CoreInfo { mask: 0x0003, efficiency_class: 2 },
        CoreInfo { mask: 0x000c, efficiency_class: 1 },
        CoreInfo { mask: 0x0010, efficiency_class: 0 },
        CoreInfo { mask: 0x0020, efficiency_class: 0 },
    ];
    let homo_1 = [CoreInfo { mask: 0x1, efficiency_class: 0 }];
    let homo_3 = [
        CoreInfo { mask: 0x1, efficiency_class: 0 },
        CoreInfo { mask: 0x2, efficiency_class: 0 },
        CoreInfo { mask: 0x4, efficiency_class: 0 },
    ];
    let homo_4 = [
        CoreInfo { mask: 0x1, efficiency_class: 0 },
        CoreInfo { mask: 0x2, efficiency_class: 0 },
        CoreInfo { mask: 0x4, efficiency_class: 0 },
        CoreInfo { mask: 0x8, efficiency_class: 0 },
    ];
    let homo_5 = [
        CoreInfo { mask: 0x1, efficiency_class: 0 },
        CoreInfo { mask: 0x2, efficiency_class: 0 },
        CoreInfo { mask: 0x4, efficiency_class: 0 },
        CoreInfo { mask: 0x8, efficiency_class: 0 },
        CoreInfo { mask: 0x10, efficiency_class: 0 },
    ];
    let msb_cores = [
        CoreInfo { mask: 0x0000_0000_0000_0001, efficiency_class: 1 },
        CoreInfo { mask: 0x8000_0000_0000_0000, efficiency_class: 0 },
    ];
    let disjoint_cores = [CoreInfo { mask: 0xff00, efficiency_class: 0 }];
    let empty_cores: [CoreInfo; 0] = [];

    let topo_cases: &[(u64, &[CoreInfo])] = &[
        (0xffff, &hybrid_cores),
        (0xffff, &hybrid_unsorted),
        (0x00ff, &hybrid_cores), // E-cores masked out by system_mask
        (0xff00, &hybrid_cores), // P-cores masked out by system_mask
        (0x0303, &hybrid_cores), // partial subset across P and E
        (0xffff, &homogeneous_cores),
        (0x00ff, &homogeneous_cores),
        (0x003f, &three_tier),
        (0x000f, &three_tier), // LP-E masked out -> E becomes min_eff
        (0x0001, &homo_1),
        (0x0007, &homo_3),
        (0x000f, &homo_4),
        (0x001f, &homo_5),
        (0x8000_0000_0000_0001, &msb_cores),
        (0xffff_ffff_ffff_ffff, &msb_cores),
        (0x00ff, &disjoint_cores),
        (0xffff, &empty_cores),
        (0x0001, &empty_cores),
        (0x000f, &empty_cores),
        (0x8000_0000_0000_0000, &empty_cores),
        (0xffff_ffff_ffff_ffff, &empty_cores),
        (0x00a5_005a, &empty_cores),
        (0x0, &hybrid_cores),
        (0x0, &empty_cores),
    ];
    for &(sys_mask, cores) in topo_cases {
        let topo = CpuTopology::from_cores(sys_mask, cores, 1);
        let csv = if cores.is_empty() {
            "none".to_string()
        } else {
            cores
                .iter()
                .map(|c| format!("0x{:x}:{}", c.mask, c.efficiency_class))
                .collect::<Vec<_>>()
                .join(",")
        };
        println!(
            "T 0x{:x} {} {} 0x{:x} 0x{:x}",
            sys_mask,
            csv,
            topo.is_hybrid as u8,
            topo.e_cores_mask,
            topo.single_core_mask
        );
    }

    // 2. A: resolve_affinity_masks
    let aff_topos: &[(u64, u64, u64)] = &[
        (0xffff, 0xff00, 0x8000),                                         // hybrid 8C/16T
        (0xffff, 0xf000, 0x8000),                                         // homogeneous 8C/16T
        (0xffff_ffff_ffff_ffff, 0xffff_0000_0000_0000, 0x8000_0000_0000_0000), // 64-bit
        (0x1, 0x1, 0x1),                                                  // single core
        (0x00ff, 0xff00, 0x8000),                                         // dirty disjoint e_cores
        (0x00ff, 0x00c0, 0x0003),                                         // dirty disjoint single
        (0x00ff, 0x00f0, 0x0030),                                         // multi-bit single_core_mask
        (0x0, 0x0, 0x0),                                                  // degenerate 0
    ];
    let in_masks: &[u64] = &[
        0x0,
        0x1,
        0x0003,
        0x00ff,
        0xff00,
        0x1_0000,
        0x8000_0000_0000_0000,
        0xffff_ffff_ffff_ffff,
    ];
    for &(sys, e, s) in aff_topos {
        for mode in 0..=3u8 {
            let masks: &[u64] = if mode == 3 { in_masks } else { &[0x0] };
            for &im in masks {
                let aff = match mode {
                    0 => CpuAffinity::All,
                    1 => CpuAffinity::EfficiencyCores,
                    2 => CpuAffinity::SingleCore,
                    _ => CpuAffinity::Mask(im),
                };
                let out = resolve_affinity_masks(sys, e, s, &aff);
                println!(
                    "A 0x{:x} 0x{:x} 0x{:x} {} 0x{:x} {} 0x{:x}",
                    sys,
                    e,
                    s,
                    mode,
                    im,
                    out.is_some() as u8,
                    out.unwrap_or(0)
                );
            }
        }
    }

    // 3. P: resolve_policy (exhaustive over preset * priority * eco * io * aff_mode across representative topologies)
    let presets = [LimitPreset::None, LimitPreset::BackgroundSaver, LimitPreset::Custom];
    let prios = [
        CpuPriority::Default,
        CpuPriority::Idle,
        CpuPriority::BelowNormal,
        CpuPriority::Normal,
        CpuPriority::AboveNormal,
        CpuPriority::High,
    ];
    let ios = [IoPriority::Default, IoPriority::Low, IoPriority::VeryLow];
    let policy_envs: &[(u64, u64, u64, u64)] = &[
        (0xffff, 0xff00, 0x8000, 0x0003),                                      // valid custom mask
        (0xffff, 0xf000, 0x8000, 0x0),                                         // Mask(0) no-op case
        (0x00ff, 0x00c0, 0x0080, 0xff00),                                      // disjoint custom mask
        (0xffff_ffff_ffff_ffff, 0xffff_0000_0000_0000, 0x8000_0000_0000_0000, 0x8000_0000_0000_0001),
    ];
    for &(sys, e, s, custom_m) in policy_envs {
        let topo = CpuTopology {
            system_mask: sys,
            logical_cpus: sys.count_ones(),
            processor_groups: 1,
            is_hybrid: true,
            e_cores_mask: e,
            single_core_mask: s,
            cores: vec![],
        };
        for preset in presets {
            for prio in prios {
                for eco in [false, true] {
                    for io in ios {
                        for aff_mode in 0..=3u8 {
                            let aff = match aff_mode {
                                0 => CpuAffinity::All,
                                1 => CpuAffinity::EfficiencyCores,
                                2 => CpuAffinity::SingleCore,
                                _ => CpuAffinity::Mask(custom_m),
                            };
                            let lim = ResourceLimits {
                                preset,
                                priority: prio,
                                efficiency_mode: eco,
                                io_priority: io,
                                affinity: aff.clone(),
                                ..Default::default()
                            };
                            match resolve_policy(&lim, &topo) {
                                None => println!(
                                    "P 0x{:x} 0x{:x} 0x{:x} {} {} {} {} {} 0x{:x} 0 0 0 0 0 0x0",
                                    sys,
                                    e,
                                    s,
                                    preset.code(),
                                    prio.code(),
                                    eco as u8,
                                    io.code(),
                                    aff_mode,
                                    aff.raw_mask()
                                ),
                                Some(ep) => println!(
                                    "P 0x{:x} 0x{:x} 0x{:x} {} {} {} {} {} 0x{:x} 1 {} {} {} {} 0x{:x}",
                                    sys,
                                    e,
                                    s,
                                    preset.code(),
                                    prio.code(),
                                    eco as u8,
                                    io.code(),
                                    aff_mode,
                                    aff.raw_mask(),
                                    ep.priority.code(),
                                    ep.efficiency_mode as u8,
                                    ep.io_priority.code(),
                                    ep.affinity_mask.is_some() as u8,
                                    ep.affinity_mask.unwrap_or(0)
                                ),
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. D: is_safe_install_dir_facts (exhaustive 0..64)
    for bits in 0..64u8 {
        let safe = is_safe_install_dir_facts(InstallDirFacts::from_bits(bits));
        println!("D {} {}", bits, safe as u8);
    }

    // 5. C: is_valid_child
    let pids = [0u32, 4, 5, 100, 200];
    let ppids = [0u32, 4, 100, 200];
    let cts = [(1000i64, 999i64), (1000, 1000), (1000, 1001), (0, -1), (0, 0)];
    for &pp in &pids {
        for &cp in &pids {
            for &cpp in &ppids {
                for &(pct, cct) in &cts {
                    let ok = is_valid_child(pp, pct, cp, cpp, cct);
                    println!("C {} {} {} {} {} {}", pp, pct, cp, cpp, cct, ok as u8);
                }
            }
        }
    }

    // 6. O: compare_owners
    let reasons = [
        MatchReason::MainProcess,
        MatchReason::ChildTree,
        MatchReason::ExtraProcess,
        MatchReason::InstallDir,
    ];
    let groups = [Group::High, Group::Medium, Group::Delayed];
    let orders = [-1i32, 0, 1];
    let ids = [0u32, 1];
    let mut keys = Vec::new();
    for &r in &reasons {
        for &g in &groups {
            for &o in &orders {
                for &id in &ids {
                    keys.push((
                        r.rank(),
                        group_rank(g),
                        o,
                        id,
                        OwnershipKey {
                            reason: r,
                            group: g,
                            order: o,
                            id: format!("{id:04}"),
                        },
                    ));
                }
            }
        }
    }
    // Pairwise sample covering every tie-breaking dimension + equality + antisymmetry.
    for (i, (r1, g1, o1, id1, k1)) in keys.iter().enumerate() {
        for (j, (r2, g2, o2, id2, k2)) in keys.iter().enumerate() {
            // Keep table compact (~800 rows) while hitting every combination of differing coordinates.
            if i == j || (r1 == r2 && g1 == g2) || (g1 == g2 && o1 == o2 && id1 == id2) || (i % 7 == 0 && j % 5 == 0) {
                let c = match compare_owners(k1, k2) {
                    Ordering::Less => -1,
                    Ordering::Equal => 0,
                    Ordering::Greater => 1,
                };
                println!("O {} {} {} {} {} {} {} {} {}", r1, g1, o1, id1, r2, g2, o2, id2, c);
            }
        }
    }

    // 7. K: is_compliant_raw (4-layer compliance predicate)
    let k_prios: &[(u8, u8)] = &[(0, 3), (0, 6), (1, 1), (1, 3), (1, 6), (2, 2), (5, 5), (5, 0)];
    let k_ecos: &[(bool, bool, bool)] = &[
        (false, false, false),
        (false, true, false),
        (false, true, true),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ];
    let k_ios: &[(u8, bool, u8)] = &[
        (0, true, 2),
        (0, false, 0),
        (1, false, 2),
        (1, true, 1),
        (1, true, 2),
        (2, false, 2),
        (2, true, 0),
        (2, true, 1),
        (2, true, 2),
        (2, true, 3),
    ];
    let k_affs: &[(bool, u64, bool, u64, u64)] = &[
        (false, 0x0, true, 0xffff, 0xffff),
        (true, 0x8000, false, 0x0, 0xffff),    // multi-group (aff_known=false)
        (true, 0x8000, true, 0x8000, 0xffff),  // exact match
        (true, 0x8000, true, 0xffff, 0xffff),  // mismatch
        (true, 0x1_8000, true, 0x8000, 0xffff), // want_aff masked by sys_aff
        (true, 0x1_0000, true, 0xffff, 0xffff), // eff_want == 0
        (true, 0x8000, true, 0x8000, 0x0),     // sys_aff == 0 fallback
    ];
    for &(wp, ap) in k_prios {
        for &(we, es, ae) in k_ecos {
            for &(wi, ik, ai) in k_ios {
                for &(wha, wa, ak, aa, sa) in k_affs {
                    // Sample full cross of single-layer variations + matching baseline (~600 compact rows).
                    let match_all = wp == 1 && we && wi == 2 && wha;
                    let single_axis = (ap == 1 && es && ae && ik && ai == 0 && ak && aa == 0x8000)
                        || (wp == 0 && !we && wi == 0)
                        || (wp == 5 && !we && wi == 0)
                        || (match_all && sa == 0xffff);
                    if single_axis {
                        let ok = is_compliant_raw(wp, we, wi, wha, wa, ap, es, ae, ik, ai, ak, aa, sa);
                        println!(
                            "K {} {} {} {} 0x{:x} {} {} {} {} {} {} 0x{:x} 0x{:x} {}",
                            wp,
                            we as u8,
                            wi,
                            wha as u8,
                            wa,
                            ap,
                            es as u8,
                            ae as u8,
                            ik as u8,
                            ai,
                            ak as u8,
                            aa,
                            sa,
                            ok as u8
                        );
                    }
                }
            }
        }
    }

    // 8. J: plan_job_transition (exhaustive 16 rows)
    for bits in 0..16u8 {
        let has_job = (bits & 1) != 0;
        let prev_eff = (bits & 2) != 0;
        let new_act = (bits & 4) != 0;
        let pol_chg = (bits & 8) != 0;
        let plan = plan_job_transition(has_job, prev_eff, new_act, pol_chg);
        println!(
            "J {} {} {} {} {} {} {} {}",
            has_job as u8,
            prev_eff as u8,
            new_act as u8,
            pol_chg as u8,
            plan.clear_job as u8,
            plan.update_job as u8,
            plan.restore_pids as u8,
            plan.apply_pids as u8
        );
    }

    // 9. W: daemon_next_step (exhaustive over boolean flags x boundary burst/steady timings)
    let burst_vals = [-1i64, 0, 1, 5_000, 15_000, 29_999, 30_000, 45_000];
    let steady_vals = [1_000i64, 30_000];
    for stopping in [false, true] {
        for any_eff in [false, true] {
            for pending_rest in [false, true] {
                for &bms in &burst_vals {
                    for &sms in &steady_vals {
                        let st = daemon_next_step(stopping, any_eff, pending_rest, bms, sms);
                        println!(
                            "W {} {} {} {} {} {} {} {} {}",
                            stopping as u8,
                            any_eff as u8,
                            pending_rest as u8,
                            bms,
                            sms,
                            st.should_exit as u8,
                            st.should_scan as u8,
                            st.wait_infinite as u8,
                            st.wait_ms
                        );
                    }
                }
            }
        }
    }

    // 10. B: toggle_core_mask_bit (UI core-grid invariant)
    let b_sys: &[u64] = &[
        0x0,
        0x1,
        0x00ff,
        0xffff,
        0x8000_0000_0000_0001,
        0xffff_ffff_ffff_ffff,
    ];
    let b_cur: &[u64] = &[
        0x0,
        0x1,
        0x8000,
        0x8001,
        0xffff,
        0x1_0000,
        0x8000_0000_0000_0000,
        0xffff_ffff_ffff_ffff,
    ];
    let b_bits: &[u8] = &[0, 1, 7, 15, 16, 63, 64];
    for &sys in b_sys {
        for &cur in b_cur {
            for &bit in b_bits {
                let out = toggle_core_mask_bit(cur, bit, sys);
                println!("B 0x{:x} {} 0x{:x} 0x{:x}", cur, bit, sys, out);
            }
        }
    }

    // 11. V: plan_save_action + classify_save_toast (UI post-save toast classification)
    let counts: &[usize] = &[0, 1, 3];
    for prev_eff in [false, true] {
        for next_eff in [false, true] {
            let act = plan_save_action(prev_eff, next_eff);
            for &applied in counts {
                for &denied in counts {
                    for &restored in counts {
                        let toast = classify_save_toast(act, applied, denied, restored);
                        println!(
                            "V {} {} {} {} {} {} {}",
                            prev_eff as u8,
                            next_eff as u8,
                            applied,
                            denied,
                            restored,
                            act.code(),
                            toast.code()
                        );
                    }
                }
            }
        }
    }

    // 12. E: sanitize_detected_extra_facts (UI detected-process filter, exhaustive 16 rows)
    for bits in 0..16u8 {
        let non_empty = (bits & 1) != 0;
        let is_path = (bits & 2) != 0;
        let is_generic = (bits & 4) != 0;
        let is_critical = (bits & 8) != 0;
        let allow = sanitize_detected_extra_facts(non_empty, is_path, is_generic, is_critical);
        println!(
            "E {} {} {} {} {}",
            non_empty as u8,
            is_path as u8,
            is_generic as u8,
            is_critical as u8,
            allow as u8
        );
    }

    // 13. R: plan_layer_relaxations_raw (layer relaxation planning, exhaustive 128 rows)
    for bits in 0..128u8 {
        let has_prev = (bits & 1) != 0;
        let pp = (bits & 2) != 0;
        let pi = (bits & 4) != 0;
        let pa = (bits & 8) != 0;
        let np = (bits & 16) != 0;
        let ni = (bits & 32) != 0;
        let na = (bits & 64) != 0;
        let r = plan_layer_relaxations_raw(has_prev, pp, pi, pa, np, ni, na);
        println!(
            "R {} {} {} {} {} {} {} {} {} {}",
            has_prev as u8,
            pp as u8,
            pi as u8,
            pa as u8,
            np as u8,
            ni as u8,
            na as u8,
            r.reset_priority as u8,
            r.reset_io as u8,
            r.reset_affinity as u8
        );
    }

    // 14. U: should_restore_pid (ownership-safe PID restore filter, exhaustive 4 rows)
    for bits in 0..4u8 {
        let in_prev = (bits & 1) != 0;
        let in_active = (bits & 2) != 0;
        let do_restore = should_restore_pid(in_prev, in_active);
        println!("U {} {} {}", in_prev as u8, in_active as u8, do_restore as u8);
    }
}

// ---------------------------------------------------------------- unit tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrate::{Target, TargetKind};

    fn test_env() -> SafeDirEnv {
        SafeDirEnv::from_raw(
            r"C:\Windows",
            &[
                r"C:\Program Files",
                r"C:\Program Files (x86)",
                r"C:\ProgramData",
                r"C:\Users",
                r"C:\Users\alice",
                r"C:\Users\alice\AppData",
                r"C:\Users\alice\AppData\Local",
                r"C:\Users\alice\AppData\Roaming",
                r"C:\Users\alice\AppData\Local\Programs",
                r"C:\Users\alice\AppData\Local\Microsoft\WindowsApps",
                r"C:\Users\alice\Desktop",
                r"C:\Users\alice\Downloads",
                r"C:\Users\alice\AppData\Local\Temp",
            ],
        )
    }

    fn hybrid_16t_topo() -> CpuTopology {
        // Hybrid 8C/16T: 4x P-core (eff=1, CPUs 0..7) + 4x E-core (eff=0, CPUs 8..15)
        let cores = [
            CoreInfo { mask: 0x0003, efficiency_class: 1 },
            CoreInfo { mask: 0x000c, efficiency_class: 1 },
            CoreInfo { mask: 0x0030, efficiency_class: 1 },
            CoreInfo { mask: 0x00c0, efficiency_class: 1 },
            CoreInfo { mask: 0x0300, efficiency_class: 0 },
            CoreInfo { mask: 0x0c00, efficiency_class: 0 },
            CoreInfo { mask: 0x3000, efficiency_class: 0 },
            CoreInfo { mask: 0xc000, efficiency_class: 0 },
        ];
        CpuTopology::from_cores(0xffff, &cores, 1)
    }

    fn homogeneous_16t_topo() -> CpuTopology {
        // Homogeneous 8C/16T (all eff=0)
        let cores = [
            CoreInfo { mask: 0x0003, efficiency_class: 0 },
            CoreInfo { mask: 0x000c, efficiency_class: 0 },
            CoreInfo { mask: 0x0030, efficiency_class: 0 },
            CoreInfo { mask: 0x00c0, efficiency_class: 0 },
            CoreInfo { mask: 0x0300, efficiency_class: 0 },
            CoreInfo { mask: 0x0c00, efficiency_class: 0 },
            CoreInfo { mask: 0x3000, efficiency_class: 0 },
            CoreInfo { mask: 0xc000, efficiency_class: 0 },
        ];
        CpuTopology::from_cores(0xffff, &cores, 1)
    }

    #[test]
    fn json_roundtrip_and_v061_compat() {
        // 1. Default ResourceLimits deserializes from empty JSON with include_children = true.
        let empty: ResourceLimits = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, ResourceLimits::default());
        assert!(empty.include_children);
        assert!(empty.is_default());

        // 2. Simulates ManagedItem with #[serde(default, skip_serializing_if = "ResourceLimits::is_default")]
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct V07ItemStub {
            id: String,
            name: String,
            #[serde(default, skip_serializing_if = "ResourceLimits::is_default")]
            limits: ResourceLimits,
        }
        let v061_json = r#"{"id":"48fddfbfd405","name":"OneDrive"}"#;
        let parsed: V07ItemStub = serde_json::from_str(v061_json).unwrap();
        assert!(parsed.limits.is_default());
        let reser = serde_json::to_string(&parsed).unwrap();
        assert_eq!(reser, v061_json, "default limits must not appear in serialized JSON");

        // 3. Full custom roundtrip including CpuAffinity::Mask(u64) & extra_processes.
        let full = ResourceLimits {
            preset: LimitPreset::Custom,
            priority: CpuPriority::BelowNormal,
            efficiency_mode: true,
            io_priority: IoPriority::Low,
            affinity: CpuAffinity::Mask(0x8000),
            include_children: false,
            include_install_dir: true,
            extra_processes: vec!["OneDrive.Sync.Service.exe".into(), "FileCoAuth.exe".into()],
        };
        let s = serde_json::to_string(&full).unwrap();
        assert!(s.contains(r#""mode":"Mask""#));
        assert!(s.contains(r#""mask":32768"#));
        let back: ResourceLimits = serde_json::from_str(&s).unwrap();
        assert_eq!(back, full);
    }

    #[test]
    fn topology_hybrid_and_homogeneous() {
        let hyb = hybrid_16t_topo();
        assert!(hyb.is_hybrid);
        assert_eq!(hyb.logical_cpus, 16);
        assert_eq!(hyb.e_cores_mask, 0xff00);
        assert_eq!(hyb.single_core_mask, 0x8000);
        assert_eq!(resolve_affinity(&CpuAffinity::All, &hyb), None);
        assert_eq!(resolve_affinity(&CpuAffinity::EfficiencyCores, &hyb), Some(0xff00));
        assert_eq!(resolve_affinity(&CpuAffinity::SingleCore, &hyb), Some(0x8000));
        assert_eq!(resolve_affinity(&CpuAffinity::Mask(0x1_0003), &hyb), Some(0x0003));
        assert_eq!(resolve_affinity(&CpuAffinity::Mask(0x0), &hyb), None);
        assert_eq!(resolve_affinity(&CpuAffinity::Mask(0xffff_0000), &hyb), None);

        let homo = homogeneous_16t_topo();
        assert!(!homo.is_hybrid);
        assert_eq!(homo.logical_cpus, 16);
        assert_eq!(homo.e_cores_mask, 0xf000);
        assert_eq!(homo.single_core_mask, 0x8000);
        assert_eq!(resolve_affinity(&CpuAffinity::EfficiencyCores, &homo), Some(0xf000));
        assert_eq!(resolve_affinity(&CpuAffinity::SingleCore, &homo), Some(0x8000));

        // Live host topology sanity check.
        let live = topology();
        assert!(live.system_mask != 0);
        assert!(live.e_cores_mask != 0);
        assert_eq!(live.e_cores_mask & !live.system_mask, 0);
        assert_eq!(live.single_core_mask.count_ones(), 1);
        assert_eq!(live.single_core_mask & !live.e_cores_mask, 0);
    }

    #[test]
    fn resolve_policy_rules() {
        let hyb = hybrid_16t_topo();

        // None preset ignores all custom fields.
        let none = ResourceLimits {
            preset: LimitPreset::None,
            priority: CpuPriority::Idle,
            efficiency_mode: true,
            io_priority: IoPriority::VeryLow,
            affinity: CpuAffinity::SingleCore,
            ..Default::default()
        };
        assert_eq!(resolve_policy(&none, &hyb), None);

        // BackgroundSaver forces (Idle, true, VeryLow, SingleCore) regardless of stale custom fields.
        let bg = ResourceLimits {
            preset: LimitPreset::BackgroundSaver,
            priority: CpuPriority::High,
            efficiency_mode: false,
            io_priority: IoPriority::Default,
            affinity: CpuAffinity::Mask(0x0001),
            ..Default::default()
        };
        assert_eq!(
            resolve_policy(&bg, &hyb),
            Some(EffectivePolicy {
                priority: CpuPriority::Idle,
                efficiency_mode: true,
                io_priority: IoPriority::VeryLow,
                affinity_mask: Some(0x8000),
            })
        );

        // Custom: AboveNormal / High force efficiency_mode = false.
        for hi in [CpuPriority::AboveNormal, CpuPriority::High] {
            let lim = ResourceLimits {
                preset: LimitPreset::Custom,
                priority: hi,
                efficiency_mode: true,
                io_priority: IoPriority::Default,
                affinity: CpuAffinity::All,
                ..Default::default()
            };
            let ep = resolve_policy(&lim, &hyb).unwrap();
            assert_eq!(ep.priority, hi);
            assert!(!ep.efficiency_mode);
        }

        // Custom with all defaults (or Mask(0)) yields None.
        let noop = ResourceLimits {
            preset: LimitPreset::Custom,
            affinity: CpuAffinity::Mask(0),
            ..Default::default()
        };
        assert_eq!(resolve_policy(&noop, &hyb), None);
    }

    #[test]
    fn safe_install_dir_boundary_matrix() {
        let env = test_env();

        // Safe app install folders.
        assert!(is_safe_install_dir_with_env(r"C:\Program Files\Microsoft OneDrive", "OneDrive.exe", &env));
        assert!(is_safe_install_dir_with_env(r"C:\Program Files\Microsoft OneDrive\", "OneDrive.exe", &env));
        assert!(is_safe_install_dir_with_env(r"c:/program files/microsoft onedrive/", "ONEDRIVE.EXE", &env));
        assert!(is_safe_install_dir_with_env(r"\\?\C:\Program Files\Microsoft OneDrive", "OneDrive.exe", &env));
        assert!(is_safe_install_dir_with_env(r"C:\Users\alice\AppData\Local\Programs\MyApp", "MyApp.exe", &env));
        assert!(is_safe_install_dir_with_env(r"C:\Windows2\CustomApp", "CustomApp.exe", &env)); // not %SystemRoot%!

        // Drive roots.
        assert!(!is_safe_install_dir_with_env(r"C:\", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"D:/", "app.exe", &env));

        // %SystemRoot% and subtrees.
        assert!(!is_safe_install_dir_with_env(r"C:\Windows", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Windows\", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"c:\windows\system32", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\WINDOWS\SysWOW64\Sub", "app.exe", &env));

        // Shared roots themselves (exact match).
        for root in [
            r"C:\Program Files",
            r"C:\Program Files\",
            r"C:\Program Files (x86)",
            r"C:\ProgramData",
            r"C:\Users",
            r"C:\Users\alice",
            r"C:\Users\alice\AppData\Local",
            r"C:\Users\alice\AppData\Roaming",
            r"C:\Users\alice\AppData\Local\Programs",
            r"C:\Users\alice\AppData\Local\Microsoft\WindowsApps",
            r"C:\Users\alice\Desktop",
            r"C:\Users\alice\Downloads",
            r"C:\Users\alice\AppData\Local\Temp",
        ] {
            assert!(!is_safe_install_dir_with_env(root, "app.exe", &env), "shared root must be blocked: {root}");
        }

        // UNC, relative, traversal, and generic/critical host guards.
        assert!(!is_safe_install_dir_with_env(r"\\server\share\app", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"\\?\UNC\server\share\app", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\App\..\..", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"relative\app", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\Microsoft OneDrive", "powershell.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\Microsoft OneDrive", "PYTHON.EXE", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\Microsoft OneDrive", "explorer.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\Microsoft OneDrive", r"C:\X\LogonLoom.EXE", &env));

        // Prefix-attack resistance in dir_contains_path.
        assert!(dir_contains_path(
            r"C:\Program Files\Microsoft OneDrive",
            r"C:\Program Files\Microsoft OneDrive\26.218.1108.0006\OneDrive.Sync.Service.exe"
        ));
        assert!(!dir_contains_path(
            r"C:\Program Files\Microsoft OneDrive",
            r"C:\Program Files\Microsoft OneDrive2\evil.exe"
        ));
        assert!(!dir_contains_path(
            r"C:\Program Files\Microsoft OneDrive",
            r"C:\Program Files\Microsoft OneDrive.exe"
        ));
    }

    #[test]
    fn ppid_create_time_bfs_orphan_reuse_and_cycle() {
        let mk = |pid: u32, ppid: u32, ct: i64, name: &str| procs::Proc {
            pid,
            ppid,
            create_time: ct,
            name: name.into(),
            path: None,
        };
        let list = vec![
            mk(100, 50, 1000, "root.exe"),
            mk(200, 100, 1010, "child.exe"),
            mk(300, 200, 1020, "grandchild.exe"),
            mk(400, 300, 1030, "greatgrandchild.exe"),
            // PID reuse: ppid == 100, but created BEFORE root (100)!
            mk(500, 100, 999, "reused-old.exe"),
            // Orphan whose mid parent (600) exited, plus a child (701) under the orphan:
            mk(700, 600, 1050, "orphan-grandchild.exe"),
            mk(701, 700, 1060, "orphan-leaf.exe"),
            // Synthetic cycle (A <-> B with equal create_time) and self-loop:
            mk(800, 801, 1100, "cyc-a.exe"),
            mk(801, 800, 1100, "cyc-b.exe"),
            mk(802, 802, 1100, "self-loop.exe"),
        ];

        // Pure PPID BFS from root 100: finds 200, 300, 400; rejects 500 (PID reuse); misses orphan 700.
        let desc = expand_descendants(&[100], &list);
        assert_eq!(desc, HashSet::from([200, 300, 400]));

        // Combining Job Object PIDs (e.g. Job still holds orphan 700) recovers 701 too!
        let desc_with_job = expand_descendants(&[100, 700], &list);
        assert_eq!(desc_with_job, HashSet::from([200, 300, 400, 701]));

        // Cycles terminate cleanly without infinite loops.
        assert_eq!(expand_descendants(&[800], &list), HashSet::from([801]));
        assert_eq!(expand_descendants(&[802], &list), HashSet::new());
    }

    #[test]
    fn ownership_priority_and_tie_breaking() {
        let mk = |reason, group, order, id: &str| OwnershipKey {
            reason,
            group,
            order,
            id: id.into(),
        };
        // MatchReason beats Group/order/id.
        let winners = resolve_pid_owners([
            (42, mk(MatchReason::InstallDir, Group::High, 0, "aaa")),
            (42, mk(MatchReason::ExtraProcess, Group::Delayed, 99, "zzz")),
            (42, mk(MatchReason::ChildTree, Group::Delayed, 50, "mmm")),
            (42, mk(MatchReason::MainProcess, Group::Delayed, 99, "zzz")),
        ]);
        assert_eq!(winners[&42].reason, MatchReason::MainProcess);

        // Same MatchReason: tie-break by (group, order, id) regardless of insertion order.
        let a = mk(MatchReason::InstallDir, Group::High, 2, "b");
        let b = mk(MatchReason::InstallDir, Group::Medium, 0, "a");
        let c = mk(MatchReason::InstallDir, Group::High, 1, "z");
        let d = mk(MatchReason::InstallDir, Group::High, 1, "a");
        let w1 = resolve_pid_owners([(7, a.clone()), (7, b.clone()), (7, c.clone()), (7, d.clone())]);
        let w2 = resolve_pid_owners([(7, d.clone()), (7, c), (7, b), (7, a)]);
        assert_eq!(w1[&7], d);
        assert_eq!(w2[&7], d);
    }

    #[test]
    fn related_detection_static_and_snapshot_diff() {
        let env = test_env();
        let mut item = ManagedItem::new(
            "OneDrive",
            Target {
                kind: TargetKind::Exe,
                path: r"C:\Program Files\Microsoft OneDrive\OneDrive.exe".into(),
                args: String::new(),
                work_dir: String::new(),
                ps_bypass: false,
                use_pwsh: false,
            },
        );
        item.running_match = r"C:\Program Files\Microsoft OneDrive\OneDrive.exe".into();

        let mk = |pid: u32, ppid: u32, ct: i64, name: &str, path: &str| procs::Proc {
            pid,
            ppid,
            create_time: ct,
            name: name.into(),
            path: Some(path.into()),
        };
        let t0 = vec![
            mk(100, 50, 1000, "OneDrive.exe", r"C:\Program Files\Microsoft OneDrive\OneDrive.exe"),
            mk(101, 50, 900, "notepad.exe", r"C:\Tools\notepad.exe"),
        ];
        let snap = ProcessSnapshot::from_procs(&t0);

        let t1 = vec![
            mk(100, 50, 1000, "OneDrive.exe", r"C:\Program Files\Microsoft OneDrive\OneDrive.exe"),
            mk(101, 50, 900, "notepad.exe", r"C:\Tools\notepad.exe"),
            mk(200, 100, 1010, "OneDriveHelper.exe", r"C:\Program Files\Microsoft OneDrive\OneDriveHelper.exe"),
            mk(300, 50, 1020, "OneDrive.Sync.Service.exe", r"C:\Program Files\Microsoft OneDrive\26.218.1108.0006\OneDrive.Sync.Service.exe"),
            mk(301, 50, 1025, "FileCoAuth.exe", r"C:\Program Files\Microsoft OneDrive\26.218.1108.0006\FileCoAuth.exe"),
            // Prefix attack directory must NOT be classified as install-dir companion:
            mk(400, 50, 1030, "other.exe", r"C:\Program Files\Microsoft OneDrive2\other.exe"),
            // Generic host newly appeared must NOT be included:
            mk(401, 50, 1035, "powershell.exe", r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
        ];
        let mut cache = PathCache::new();
        let res = detect_related_with_env(&item, &[], Some(&snap), &t1, &mut cache, &env);
        assert_eq!(res.main_and_children.iter().map(|p| (p.pid, p.depth)).collect::<Vec<_>>(), vec![(100, 0), (200, 1)]);
        assert_eq!(res.install_dir_companions.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![300, 301]);
        assert_eq!(res.install_dir_companions[0].rel_path.as_deref(), Some(r"26.218.1108.0006\onedrive.sync.service.exe"));
        assert_eq!(res.newly_appeared_other.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![400]);
    }

    #[test]
    fn live_4layer_apply_job_clear_and_restore() {
        // Spawn a harmless sleeping child (`cmd /c ping ...` would be generic host; use `timeout` or `whoami`?
        // Better: spawn `powershell`? No, generic host doesn't block apply_to_pid (only critical processes do!),
        // or copy our test exe? Wait: even simpler, spawn `ping.exe -n 20 127.0.0.1` via std::process::Command
        // with CREATE_NO_WINDOW — ping.exe is NOT in CRITICAL_PROCESSES and exits cleanly when killed!)
        use std::os::windows::process::CommandExt;
        use std::os::windows::io::AsRawHandle;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut child = std::process::Command::new(core::system_dir().join("ping.exe"))
            .args(["-n", "30", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn ping.exe");
        let pid = child.id();

        let policy = resolve_policy(
            &ResourceLimits { preset: LimitPreset::BackgroundSaver, ..Default::default() },
            topology(),
        )
        .unwrap();

        // 1. Create non-killing Job Object, verify KILL_ON_JOB_CLOSE is NOT set, assign child, verify JobRegistry::pids_for sees it.
        let reg = JobRegistry::new();
        let job = create_tracking_job(&policy).expect("create job");
        let mut jinfo = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        unsafe {
            QueryInformationJobObject(
                Some(job.raw()),
                JobObjectExtendedLimitInformation,
                &mut jinfo as *mut _ as *mut _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                None,
            )
            .expect("query job extended limits");
        }
        assert_eq!(
            jinfo.BasicLimitInformation.LimitFlags.0 & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0,
            0,
            "tracking job must NEVER set JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE"
        );
        assign_handle_to_job(&job, HANDLE(child.as_raw_handle() as _)).expect("assign to job");
        reg.register("test-item", job);
        assert!(reg.pids_for("test-item").contains(&pid));

        // 2. Apply all 4 layers (including EcoQoS & VeryLow I/O) and verify idempotency.
        let r1 = apply_to_pid(pid, "ping.exe", &policy);
        assert!(matches!(r1, ApplyOutcome::Applied | ApplyOutcome::AlreadyCompliant), "r1={r1:?}");
        let st = read_process_state(pid).expect("read state after apply");
        assert_eq!(st.priority, Some(CpuPriority::Idle));
        assert_eq!(st.eco_qos, Some(true));
        assert_eq!(st.io_priority, Some(0));
        assert_eq!(st.affinity_mask, policy.affinity_mask);
        assert!(is_compliant(&st, &policy));

        // Second apply must be idempotent (AlreadyCompliant).
        assert_eq!(apply_to_pid(pid, "ping.exe", &policy), ApplyOutcome::AlreadyCompliant);

        // 3. Clear Job Object limits & drop Job handle: child MUST remain alive (non-killing!),
        //    and restore_pid MUST succeed in restoring full priority & affinity!
        let removed_pids = reg.clear_and_remove("test-item");
        assert!(removed_pids.contains(&pid));
        assert!(child.try_wait().unwrap().is_none(), "dropping JobHandle must NOT kill assigned child");
        assert_eq!(restore_pid(pid, "ping.exe"), ApplyOutcome::Restored);
        let st2 = read_process_state(pid).expect("read state after restore");
        assert_eq!(st2.priority, Some(CpuPriority::Normal));
        assert_eq!(st2.eco_qos, Some(false));
        assert_eq!(st2.io_priority, Some(2));
        assert_eq!(st2.affinity_mask, Some(st2.system_affinity_mask));

        // Second restore must be idempotent.
        assert_eq!(restore_pid(pid, "ping.exe"), ApplyOutcome::AlreadyCompliant);

        // Verify self PID & critical process protection (including empty name + handle check).
        assert_eq!(apply_to_pid(std::process::id(), "test.exe", &policy), ApplyOutcome::Protected);
        assert_eq!(apply_to_pid(4, "System", &policy), ApplyOutcome::Protected);
        assert_eq!(apply_to_pid(pid, "EXPLORER.EXE", &policy), ApplyOutcome::Protected);
        assert_eq!(apply_to_pid(pid, r"C:\Windows\System32\svchost.exe", &policy), ApplyOutcome::Protected);

        // Clean up child process.
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn validate_and_extra_process_matching() {
        let bad_mask = ResourceLimits {
            preset: LimitPreset::Custom,
            affinity: CpuAffinity::Mask(0),
            ..Default::default()
        };
        assert!(!bad_mask.validate("Demo").is_empty());

        let bad_extra = ResourceLimits {
            preset: LimitPreset::BackgroundSaver,
            extra_processes: vec!["explorer.exe".into(), "python.exe".into()],
            ..Default::default()
        };
        assert_eq!(bad_extra.validate("Demo").len(), 2);

        let ok_extra = ResourceLimits {
            preset: LimitPreset::BackgroundSaver,
            extra_processes: vec![
                "OneDrive.Sync.Service.exe".into(),
                r"C:\MyApp\python.exe".into(),
            ],
            ..Default::default()
        };
        assert!(ok_extra.validate("Demo").is_empty());

        assert!(matches_extra_process("OneDrive.Sync.Service.exe", "onedrive.sync.service.exe", None));
        assert!(matches_extra_process("OneDrive.Sync.Service", "OneDrive.Sync.Service.exe", None));
        assert!(!matches_extra_process("python.exe", "python.exe", None));
        assert!(!matches_extra_process("explorer.exe", "explorer.exe", None));
        assert!(!matches_extra_process(r"C:\Windows\explorer.exe", "explorer.exe", Some(r"C:\Windows\explorer.exe")));
        assert!(matches_extra_process(
            r"C:\MyApp\python.exe",
            "python.exe",
            Some(r"c:/myapp/python.exe")
        ));

        // Auditor #2: trailing-slash basename bypass and bare names without `.exe` in validate().
        assert_eq!(exe_basename_lower(r"C:\Windows\explorer.exe\"), "explorer.exe");
        assert_eq!(exe_basename_lower(r"C:/Windows/explorer.exe///"), "explorer.exe");
        assert!(is_critical_process(r"C:\Windows\explorer.exe\"));
        assert!(is_critical_process(r"C:\Apps\LogonLoom.exe/"));
        let bare_bad = ResourceLimits {
            preset: LimitPreset::BackgroundSaver,
            extra_processes: vec![
                "explorer".into(),
                "logonloom".into(),
                "python".into(),
                "powershell".into(),
                r"C:\Windows\explorer.exe\".into(),
            ],
            ..Default::default()
        };
        assert_eq!(bare_bad.validate("Demo").len(), 5);
    }

    #[test]
    fn audit_regression_trailing_dot_space_job_depth_and_set_errors() {
        // Auditor #1: map_set_error must NOT map ERROR_INVALID_PARAMETER to Exited.
        let inv = windows::core::Error::from(ERROR_INVALID_PARAMETER.to_hresult());
        assert!(matches!(map_set_error("SetProcessAffinityMask", inv), ApplyOutcome::Failed(msg) if msg.contains("SetProcessAffinityMask")));
        let den = windows::core::Error::from(ERROR_ACCESS_DENIED.to_hresult());
        assert_eq!(map_set_error("SetPriorityClass", den), ApplyOutcome::AccessDenied);

        // Auditor #3: trailing dot / trailing space segments are rejected (Win32 strips them).
        let env = test_env();
        assert_eq!(normalize_local_path_pure(r"C:\Windows.", true), None);
        assert_eq!(normalize_local_path_pure(r"C:\Windows \System32", true), None);
        assert_eq!(normalize_local_path_pure(r"C:\Program Files \", true), None);
        assert_eq!(normalize_local_path_pure(r"C:\Windows.\System32", true), None);
        assert!(!is_safe_install_dir_with_env(r"C:\Windows.", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Windows ", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files ", "app.exe", &env));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files \", "app.exe", &env));

        // Auditor #4: job_pids must NOT flatten PPID grandchild depth or orphan-child depth.
        let mut item = ManagedItem::new(
            "OneDrive",
            Target {
                kind: TargetKind::Exe,
                path: r"C:\Program Files\Microsoft OneDrive\OneDrive.exe".into(),
                args: String::new(),
                work_dir: String::new(),
                ps_bypass: false,
                use_pwsh: false,
            },
        );
        item.running_match = r"C:\Program Files\Microsoft OneDrive\OneDrive.exe".into();
        let mk = |pid: u32, ppid: u32, ct: i64, name: &str| procs::Proc {
            pid,
            ppid,
            create_time: ct,
            name: name.into(),
            path: Some(format!(r"C:\Program Files\Microsoft OneDrive\{name}")),
        };
        let list = vec![
            mk(100, 50, 1000, "OneDrive.exe"),
            mk(200, 100, 1010, "child.exe"),
            mk(300, 200, 1020, "grandchild.exe"),
            // Orphan in Job (parent 600 exited), plus its own child 701:
            mk(700, 600, 1050, "orphan.exe"),
            mk(701, 700, 1060, "orphan-child.exe"),
        ];
        let mut cache = PathCache::new();
        // Job reports main, child, grandchild, and orphan:
        let res = detect_related_with_env(&item, &[100, 200, 300, 700], None, &list, &mut cache, &env);
        let depths: HashMap<u32, usize> = res.main_and_children.iter().map(|p| (p.pid, p.depth)).collect();
        assert_eq!(depths.get(&100), Some(&0));
        assert_eq!(depths.get(&200), Some(&1));
        assert_eq!(depths.get(&300), Some(&2), "grandchild in Job must keep depth=2");
        assert_eq!(depths.get(&700), Some(&1), "orphan in Job gets depth=1");
        assert_eq!(depths.get(&701), Some(&2), "child of orphan in Job gets depth=2");
    }

    #[test]
    fn phase2_pure_compliance_job_transition_and_daemon_schedule() {
        // is_compliant_raw: exact match, priority mismatch (incl. Realtime), EcoQoS unsupported fallback,
        // multi-group affinity unknown fallback, IO priority mismatch.
        assert!(is_compliant_raw(1, true, 2, true, 0x8000, 1, true, true, true, 0, true, 0x8000, 0xffff));
        assert!(!is_compliant_raw(1, true, 2, true, 0x8000, 6, true, true, true, 0, true, 0x8000, 0xffff));
        assert!(is_compliant_raw(1, true, 2, true, 0x8000, 1, false, false, true, 0, false, 0, 0xffff));
        assert!(!is_compliant_raw(1, true, 2, true, 0x8000, 1, true, true, true, 2, true, 0x8000, 0xffff));
        assert!(!is_compliant_raw(1, true, 2, true, 0x8000, 1, true, true, true, 0, true, 0xffff, 0xffff));

        // plan_job_transition: whenever has_job && restore_pids -> clear_job MUST be true.
        for bits in 0..16u8 {
            let has_job = (bits & 1) != 0;
            let prev_eff = (bits & 2) != 0;
            let new_act = (bits & 4) != 0;
            let pol_chg = (bits & 8) != 0;
            let p = plan_job_transition(has_job, prev_eff, new_act, pol_chg);
            assert!(!(p.clear_job && p.update_job));
            assert!(!(p.restore_pids && p.apply_pids));
            if has_job && p.restore_pids {
                assert!(p.clear_job);
            }
            if !has_job {
                assert!(!p.clear_job && !p.update_job);
            }
        }

        // daemon_next_step: zero-scan idle invariant & burst clamping.
        let idle = daemon_next_step(false, false, false, -1, 30_000);
        assert!(!idle.should_exit && !idle.should_scan && idle.wait_infinite && idle.wait_ms == 0);
        let one_shot_restore = daemon_next_step(false, false, true, -1, 30_000);
        assert!(!one_shot_restore.should_exit && one_shot_restore.should_scan && one_shot_restore.wait_infinite);
        let burst = daemon_next_step(false, true, false, 5_000, 30_000);
        assert!(!burst.should_exit && burst.should_scan && !burst.wait_infinite && burst.wait_ms == 5_000);
        let steady = daemon_next_step(false, true, false, 45_000, 30_000);
        assert_eq!(steady.wait_ms, 30_000);
        let stop = daemon_next_step(true, true, true, 5_000, 30_000);
        assert!(stop.should_exit && !stop.should_scan && !stop.wait_infinite && stop.wait_ms == 0);

        // Auditor #4: scoped_event_name must ALWAYS isolate test/non-default roots from production tray.
        let prev_root = core::paths::root();
        let tmp_a = std::env::temp_dir().join("LogonLoom-scoped-ev-a");
        let tmp_b = std::env::temp_dir().join("LogonLoom-scoped-ev-b");
        core::paths::set_root(tmp_a);
        let ev_a = scoped_event_name("LimitsBurst");
        core::paths::set_root(tmp_b);
        let ev_b = scoped_event_name("LimitsBurst");
        core::paths::set_root(prev_root);
        assert_ne!(ev_a, r"Local\LogonLoom.LimitsBurst");
        assert!(ev_a.starts_with(r"Local\LogonLoom.LimitsBurst.Test."));
        assert!(ev_b.starts_with(r"Local\LogonLoom.LimitsBurst.Test."));
        assert_ne!(ev_a, ev_b, "distinct isolated roots must get distinct event names");
    }

    #[test]
    fn phase3_ui_pure_helpers() {
        // toggle_core_mask_bit: clicking last active core is a no-op; never emits 0 for non-zero system_mask.
        assert_eq!(toggle_core_mask_bit(0x8000, 15, 0xffff), 0x8000);
        assert_eq!(toggle_core_mask_bit(0x8000, 14, 0xffff), 0xc000);
        assert_eq!(toggle_core_mask_bit(0xc000, 15, 0xffff), 0x4000);
        assert_eq!(toggle_core_mask_bit(0x0, 15, 0xffff), 0x8000);
        assert_eq!(toggle_core_mask_bit(0x0, 64, 0xffff), 0xffff);
        assert_eq!(toggle_core_mask_bit(0x1_0000, 20, 0xffff), 0xffff);
        assert_eq!(toggle_core_mask_bit(0x8000, 0, 0x0), 0x0);
        assert_eq!(toggle_core_mask_bit(0x8000_0000_0000_0000, 63, 0x8000_0000_0000_0001), 0x8000_0000_0000_0000);
        assert_eq!(toggle_core_mask_bit(0x8000_0000_0000_0001, 63, 0x8000_0000_0000_0001), 0x1);

        // plan_save_action + classify_save_toast
        assert_eq!(plan_save_action(false, false), SaveLimitAction::None);
        assert_eq!(plan_save_action(false, true), SaveLimitAction::Apply);
        assert_eq!(plan_save_action(true, true), SaveLimitAction::Apply);
        assert_eq!(plan_save_action(true, false), SaveLimitAction::Restore);

        assert_eq!(classify_save_toast(SaveLimitAction::None, 2, 1, 2), SaveToastKind::WillApplyOnLaunch);
        assert_eq!(classify_save_toast(SaveLimitAction::Apply, 2, 0, 0), SaveToastKind::AppliedRunning);
        assert_eq!(classify_save_toast(SaveLimitAction::Apply, 2, 1, 0), SaveToastKind::AccessDenied);
        assert_eq!(classify_save_toast(SaveLimitAction::Apply, 0, 1, 0), SaveToastKind::AccessDenied);
        assert_eq!(classify_save_toast(SaveLimitAction::Apply, 0, 0, 0), SaveToastKind::WillApplyOnLaunch);
        assert_eq!(classify_save_toast(SaveLimitAction::Restore, 0, 0, 2), SaveToastKind::RestoredRunning);
        assert_eq!(classify_save_toast(SaveLimitAction::Restore, 0, 1, 2), SaveToastKind::AccessDenied);
        assert_eq!(classify_save_toast(SaveLimitAction::Restore, 0, 0, 0), SaveToastKind::WillApplyOnLaunch);

        // sanitize_detected_extra
        assert!(sanitize_detected_extra("OneDrive.Sync.Service.exe", false, false, false));
        assert!(sanitize_detected_extra(r"C:\Program Files\App\helper.exe", true, false, false));
        assert!(!sanitize_detected_extra("", false, false, false));
        assert!(!sanitize_detected_extra("   ", false, false, false));
        assert!(!sanitize_detected_extra("powershell.exe", false, false, false));
        assert!(!sanitize_detected_extra("powershell", false, false, false));
        assert!(!sanitize_detected_extra(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe", true, false, false));
        assert!(!sanitize_detected_extra("explorer.exe", false, false, false));
        assert!(!sanitize_detected_extra("logonloom", false, false, false));
        assert!(!sanitize_detected_extra(r"C:\Windows\explorer.exe\", true, false, false));
        assert!(!sanitize_detected_extra("helper.exe", false, true, false));
        assert!(!sanitize_detected_extra("helper.exe", false, false, true));
        assert!(!sanitize_detected_extra(r"C:\Apps\..\evil.exe", true, false, false));
        assert!(!sanitize_detected_extra("bad\nname.exe", false, false, false));

        // Topology helper formatting
        let hyb = hybrid_16t_topo();
        assert_eq!(hyb.single_core_index(), Some(15));
        assert_eq!(hyb.logical_cpu_is_e_core(0), Some(false));
        assert_eq!(hyb.logical_cpu_is_e_core(15), Some(true));
        assert_eq!(homogeneous_16t_topo().logical_cpu_is_e_core(15), None);
        assert_eq!(CpuTopology::format_mask_cpus(0x8000), "CPU 15");
        assert_eq!(CpuTopology::format_mask_cpus(0xff00), "CPU 8–15");
        assert_eq!(CpuTopology::format_mask_cpus(0x000d), "CPU 0, 2–3");
    }

    #[test]
    fn layer_relaxation_ownership_and_path_guard_regressions() {
        // Layer relaxation planning
        let bg = resolve_policy(
            &ResourceLimits { preset: LimitPreset::BackgroundSaver, ..Default::default() },
            &hybrid_16t_topo(),
        )
        .unwrap();
        let eco_only = resolve_policy(
            &ResourceLimits {
                preset: LimitPreset::Custom,
                priority: CpuPriority::Default,
                efficiency_mode: true,
                io_priority: IoPriority::Default,
                affinity: CpuAffinity::All,
                ..Default::default()
            },
            &hybrid_16t_topo(),
        )
        .unwrap();
        let relax = plan_layer_relaxations(Some(&bg), &eco_only);
        assert!(relax.reset_priority && relax.reset_io && relax.reset_affinity);
        assert!(!plan_layer_relaxations(None, &eco_only).any());
        assert!(!plan_layer_relaxations(Some(&bg), &bg).any());

        // should_restore_pid never restores a PID owned by an active item.
        assert!(should_restore_pid(true, false));
        assert!(!should_restore_pid(true, true));
        assert!(!should_restore_pid(false, false));
        assert!(!should_restore_pid(false, true));

        // Extensionless full paths cannot bypass critical/generic guards or validate()/sanitize_detected_extra.
        assert!(is_critical_process(r"C:\Windows\explorer"));
        assert!(is_critical_process(r"C:\Windows\System32\svchost"));
        assert!(is_critical_process(r"C:\Program Files\LogonLoom\logonloom"));
        assert!(is_generic_host_name(r"C:\Program Files\Python312\python"));
        assert!(is_generic_host_name(r"C:\Program Files\PowerShell\7\pwsh"));
        assert!(procs::is_generic_host(r"C:\Program Files\Python312\python"));
        assert!(!sanitize_detected_extra(r"C:\Windows\explorer", true, false, false));
        assert!(!sanitize_detected_extra(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell", true, false, false));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\Python312", "python", &test_env()));
        assert!(!is_safe_install_dir_with_env(r"C:\Program Files\LogonLoom", "logonloom", &test_env()));
        let bad_paths = ResourceLimits {
            preset: LimitPreset::BackgroundSaver,
            extra_processes: vec![
                r"C:\Windows\explorer".into(),
                r"\\server\share\a.exe".into(),
                r"C:\Apps\..\evil.exe".into(),
            ],
            ..Default::default()
        };
        assert_eq!(bad_paths.validate("Demo").len(), 3);

        // Built-in Windows junctions & %PUBLIC% shared folders are rejected live,
        // and custom NTFS junctions to System32 vs dedicated app folders are resolved canonically.
        assert!(!is_safe_install_dir(r"C:\Users\All Users", "app.exe"));
        assert!(!is_safe_install_dir(r"C:\Documents and Settings", "app.exe"));
        assert!(!is_safe_install_dir(r"%USERPROFILE%\Application Data", "app.exe"));
        assert!(!is_safe_install_dir(r"%PUBLIC%", "app.exe"));
        assert!(!is_safe_install_dir(r"%PUBLIC%\Desktop", "app.exe"));
        assert!(!is_safe_install_dir(r"%PUBLIC%\Downloads", "app.exe"));

        // Live NTFS junction tests in a throwaway temp folder.
        let jroot = std::env::temp_dir().join(format!("LogonLoom-junc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&jroot);
        let safe_target = jroot.join("MyApp").join("1.2.3");
        std::fs::create_dir_all(&safe_target).unwrap();
        let bad_junc = jroot.join("link-to-sys32");
        let good_junc = jroot.join("MyApp").join("current");
        let mk_junc = |link: &Path, target: &Path| {
            std::process::Command::new(core::system_dir().join("cmd.exe"))
                .args(["/d", "/c", "mklink", "/J", &link.to_string_lossy(), &target.to_string_lossy()])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        let made_bad = mk_junc(&bad_junc, &core::system_dir());
        let made_good = mk_junc(&good_junc, &safe_target);
        if made_bad {
            assert_eq!(
                check_safe_install_dir(&bad_junc.to_string_lossy(), "app.exe"),
                Err(UnsafeInstallDirReason::UnderSystemRoot)
            );
        }
        if made_good {
            let resolved = check_safe_install_dir(&good_junc.to_string_lossy(), "app.exe")
                .expect("Scoop-style junction to safe app dir must succeed and resolve to target");
            assert!(
                resolved.contains(r"\myapp\1.2.3\"),
                "expected canonical target containing \\myapp\\1.2.3\\, got {resolved}"
            );
        }
        // Remove junctions before remove_dir_all (remove_dir on junction removes link only, never target!).
        let _ = std::fs::remove_dir(&bad_junc);
        let _ = std::fs::remove_dir(&good_junc);
        let _ = std::fs::remove_dir_all(&jroot);

        // Fail-closed create_time mismatch returns Exited on live process.
        use std::os::windows::process::CommandExt;
        let mut child = std::process::Command::new(core::system_dir().join("ping.exe"))
            .args(["-n", "20", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .expect("spawn ping");
        let pid = child.id();
        let real_st = read_process_state(pid).expect("read state");
        let real_ct = real_st.create_time.expect("create_time");
        let wrong_ct = real_ct.wrapping_add(1);
        assert_eq!(read_process_state_checked(pid, Some(wrong_ct)), Err(ApplyOutcome::Exited));
        assert_eq!(apply_to_pid_checked(pid, "ping.exe", Some(wrong_ct), &bg), ApplyOutcome::Exited);
        assert_eq!(restore_pid_checked(pid, "ping.exe", Some(wrong_ct)), ApplyOutcome::Exited);

        // Live layer relaxation test: apply BackgroundSaver, then relax Priority + I/O + Affinity while keeping EcoQoS.
        assert_eq!(apply_to_pid_checked(pid, "ping.exe", Some(real_ct), &bg), ApplyOutcome::Applied);
        assert_eq!(
            apply_layer_relaxations_to_pid(pid, "ping.exe", Some(real_ct), relax),
            ApplyOutcome::Restored
        );
        let after_relax = read_process_state_checked(pid, Some(real_ct)).expect("read after relax");
        assert_eq!(after_relax.priority, Some(CpuPriority::Normal));
        assert_eq!(after_relax.io_priority, Some(2));
        assert_eq!(after_relax.affinity_mask, Some(after_relax.system_affinity_mask));
        assert_eq!(after_relax.eco_qos, Some(true), "non-relaxed EcoQoS layer must stay active");

        let _ = child.kill();
        let _ = child.wait();
    }
}
