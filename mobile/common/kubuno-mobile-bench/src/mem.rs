//! The process memory, read from the OS: what a user would see in a task manager.
//!
//! * Windows: the working set (RSS), its peak and the private bytes (`K32GetProcessMemoryInfo`).
//! * Linux / Android: `VmRSS`, `VmHWM` (peak RSS) from `/proc/self/status`, `Pss` from `/proc/self/smaps_rollup`.
//! * macOS / iOS: the physical footprint and its lifetime peak (`proc_pid_rusage`, the figure Xcode and
//!   `footprint` report), and the resident size.

use std::fmt::Write as _;

/// One reading, in KiB (0 when the OS does not report it).
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub rss_kib: u64,
    pub peak_rss_kib: u64,
    /// Windows: private bytes; Linux / Android: PSS; macOS / iOS: the physical footprint.
    pub private_kib: u64,
    /// macOS / iOS: the lifetime peak of the physical footprint.
    pub peak_private_kib: u64,
}

impl Snapshot {
    pub fn describe(&self) -> String {
        let mut s = format!("rss {:.1} MiB (peak {:.1})", self.rss_kib as f64 / 1024.0, self.peak_rss_kib as f64 / 1024.0);
        if self.private_kib > 0 {
            let _ = write!(s, ", {} {:.1} MiB", PRIVATE_NAME, self.private_kib as f64 / 1024.0);
        }
        if self.peak_private_kib > 0 {
            let _ = write!(s, " (peak {:.1})", self.peak_private_kib as f64 / 1024.0);
        }
        s
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"rss_kib\": {}, \"peak_rss_kib\": {}, \"private_kind\": \"{}\", \"private_kib\": {}, \"peak_private_kib\": {}}}",
            self.rss_kib, self.peak_rss_kib, PRIVATE_NAME, self.private_kib, self.peak_private_kib
        )
    }
}

#[cfg(windows)]
const PRIVATE_NAME: &str = "private";
#[cfg(any(target_os = "linux", target_os = "android"))]
const PRIVATE_NAME: &str = "pss";
#[cfg(target_vendor = "apple")]
const PRIVATE_NAME: &str = "footprint";
#[cfg(not(any(windows, target_os = "linux", target_os = "android", target_vendor = "apple")))]
const PRIVATE_NAME: &str = "none";

#[cfg(windows)]
pub fn snapshot() -> Snapshot {
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut ProcessMemoryCountersEx, cb: u32) -> i32;
    }
    let mut c = ProcessMemoryCountersEx { cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32, ..Default::default() };
    // SAFETY: `c` is a correctly sized PROCESS_MEMORY_COUNTERS_EX and `cb` says so; the pseudo-handle needs no closing.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    if !ok {
        return Snapshot::default();
    }
    Snapshot {
        rss_kib: c.working_set_size as u64 / 1024,
        peak_rss_kib: c.peak_working_set_size as u64 / 1024,
        private_kib: c.private_usage as u64 / 1024,
        peak_private_kib: c.peak_pagefile_usage as u64 / 1024,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn snapshot() -> Snapshot {
    let field = |text: &str, key: &str| -> u64 {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    Snapshot {
        rss_kib: field(&status, "VmRSS:"),
        peak_rss_kib: field(&status, "VmHWM:"),
        private_kib: field(&rollup, "Pss:"),
        peak_private_kib: 0,
    }
}

#[cfg(target_vendor = "apple")]
pub fn snapshot() -> Snapshot {
    extern "C" {
        fn getpid() -> i32;
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    }
    // `struct rusage_info_v4` is 16 bytes of UUID then 64-bit counters: resident_size is word 8, phys_footprint word
    // 9, lifetime_max_phys_footprint word 30. The buffer is larger than the struct.
    const RUSAGE_INFO_V4: i32 = 4;
    let mut buf = [0u64; 64];
    // SAFETY: `buf` (512 bytes) is larger than `rusage_info_v4` (~300 bytes); the call only writes into it.
    let rc = unsafe { proc_pid_rusage(getpid(), RUSAGE_INFO_V4, buf.as_mut_ptr()) };
    if rc != 0 {
        return Snapshot::default();
    }
    Snapshot {
        rss_kib: buf[8] / 1024,
        peak_rss_kib: 0,
        private_kib: buf[9] / 1024,
        peak_private_kib: buf[30] / 1024,
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android", target_vendor = "apple")))]
pub fn snapshot() -> Snapshot {
    Snapshot::default()
}
