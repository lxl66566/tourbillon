//! Run-start environment census: one pass over sysfs warns when the
//! machine's CPU frequency management will make wall-clock timings
//! fluctuate. nanobench's `gatherStabilityInformation` is the model:
//! per-CPU governor and scaling range plus the intel_pstate turbo
//! switch. Linux only; other platforms collect nothing (a documented
//! no-op — the same census on Windows would need a different API
//! surface for the same honesty).

/// One CPU's cpufreq policy, as exposed under
/// `/sys/devices/system/cpu/cpu<N>/cpufreq`. `None` fields are absent
/// sysfs files: some kernels and VMs expose no cpufreq at all, and an
/// unreadable hint warns nothing.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuFreq {
    /// CPU index (`cpu<N>`).
    pub cpu: usize,
    /// `scaling_governor`, trimmed.
    pub governor: Option<String>,
    /// `scaling_min_freq`, in kHz.
    pub min_khz: Option<u64>,
    /// `scaling_max_freq`, in kHz.
    pub max_khz: Option<u64>,
}

/// Judge one machine's census. Pure: unit-tested with synthetic sysfs
/// values while the actual reads stay thin and cfg-gated. CPUs sharing
/// one policy are grouped into a single warning naming them, so a
/// uniform machine emits a handful of lines, and a policy change on a
/// subset stays visible as its own line.
#[cfg(any(target_os = "linux", test))]
pub fn judge(cpus: &[CpuFreq], turbo_enabled: Option<bool>) -> Vec<String> {
    // One distinct (governor, min, max) policy with the CPUs sharing it,
    // in first-seen order.
    type Policy<'a> = (Option<&'a str>, Option<u64>, Option<u64>);
    let mut warnings = Vec::new();
    let mut policies: Vec<(Policy, Vec<usize>)> = Vec::new();
    for cpu in cpus {
        let policy = (cpu.governor.as_deref(), cpu.min_khz, cpu.max_khz);
        match policies.iter_mut().find(|(known, _)| *known == policy) {
            Some((_, ids)) => ids.push(cpu.cpu),
            None => policies.push((policy, vec![cpu.cpu])),
        }
    }
    for ((governor, min_khz, max_khz), ids) in &policies {
        if let Some(governor) = governor
            && *governor != "performance"
        {
            warnings.push(format!(
                "cpufreq governor `{governor}` (not `performance`) on CPUs {}",
                cpu_list(ids)
            ));
        }
        if let (Some(min), Some(max)) = (min_khz, max_khz)
            && min != max
        {
            warnings.push(format!(
                "CPU frequency scaling active on CPUs {}: {}-{} MHz",
                cpu_list(ids),
                min / 1_000,
                max / 1_000
            ));
        }
    }
    if turbo_enabled == Some(true) {
        warnings.push("intel_pstate turbo enabled: CPU frequency will fluctuate".to_owned());
    }
    warnings
}

/// Census the machine once per run. Missing sysfs paths — no cpufreq on
/// this kernel or VM, no `intel_pstate` on non-Intel machines — are
/// silently skipped, never errors: an unreadable hint warns nothing.
pub fn collect() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        judge(&read_cpu_freqs(), read_turbo_enabled())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Compact CPU id list: `0-3,7`, `0,2`, `5`.
#[cfg(any(target_os = "linux", test))]
fn cpu_list(ids: &[usize]) -> String {
    use std::fmt::Write as _;
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut out = String::new();
    let mut i = 0;
    while i < ids.len() {
        let start = i;
        while i + 1 < ids.len() && ids[i + 1] == ids[i] + 1 {
            i += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        if i == start {
            out.push_str(&ids[start].to_string());
        } else {
            let _ = write!(out, "{}-{}", ids[start], ids[i]);
        }
        i += 1;
    }
    out
}

/// Per-CPU policies from `/sys/devices/system/cpu/cpu*/cpufreq`. An
/// unreadable cpu directory (or the whole tree) yields no entries.
#[cfg(target_os = "linux")]
fn read_cpu_freqs() -> Vec<CpuFreq> {
    let mut cpus = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return cpus;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(cpu) = name
            .strip_prefix("cpu")
            .and_then(|rest| rest.parse::<usize>().ok())
        else {
            continue;
        };
        let cpufreq = entry.path().join("cpufreq");
        cpus.push(CpuFreq {
            cpu,
            governor: read_trimmed(&cpufreq.join("scaling_governor")),
            min_khz: read_trimmed(&cpufreq.join("scaling_min_freq"))
                .and_then(|raw| raw.parse().ok()),
            max_khz: read_trimmed(&cpufreq.join("scaling_max_freq"))
                .and_then(|raw| raw.parse().ok()),
        });
    }
    cpus.sort_unstable_by_key(|c: &CpuFreq| c.cpu);
    cpus
}

/// `intel_pstate/no_turbo`: `Some(true)` when turbo is enabled, `Some(false)`
/// when disabled, `None` when the file is absent or unreadable.
#[cfg(target_os = "linux")]
fn read_turbo_enabled() -> Option<bool> {
    match read_trimmed(std::path::Path::new(
        "/sys/devices/system/cpu/intel_pstate/no_turbo",
    ))
    .as_deref()
    {
        Some("0") => Some(true),
        Some("1") => Some(false),
        _ => None,
    }
}

/// File contents trimmed; `None` when absent or unreadable.
#[cfg(target_os = "linux")]
fn read_trimmed(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|raw| raw.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu(index: usize, governor: Option<&str>, min: Option<u64>, max: Option<u64>) -> CpuFreq {
        CpuFreq {
            cpu: index,
            governor: governor.map(str::to_owned),
            min_khz: min,
            max_khz: max,
        }
    }

    #[test]
    fn quiet_machine_warns_nothing() {
        // Performance governor, pinned range, turbo off: no warnings,
        // and the census of a machine without cpufreq (all fields None)
        // says nothing either.
        let quiet = [
            cpu(0, Some("performance"), Some(3_500_000), Some(3_500_000)),
            cpu(1, Some("performance"), Some(3_500_000), Some(3_500_000)),
        ];
        assert_eq!(judge(&quiet, Some(false)), Vec::<String>::new());
        let no_cpufreq = [cpu(0, None, None, None), cpu(1, None, None, None)];
        assert_eq!(judge(&no_cpufreq, None), Vec::<String>::new());
    }

    #[test]
    fn uniform_policy_groups_into_one_warning_per_condition() {
        // 32 CPUs sharing one `powersave` governor and an active scaling
        // range: two warnings, each naming the whole range.
        let cpus: Vec<CpuFreq> = (0..32)
            .map(|i| cpu(i, Some("powersave"), Some(1_492_514), Some(5_386_028)))
            .collect();
        let warnings = judge(&cpus, None);
        assert_eq!(warnings, vec![
            "cpufreq governor `powersave` (not `performance`) on CPUs 0-31".to_owned(),
            "CPU frequency scaling active on CPUs 0-31: 1492-5386 MHz".to_owned(),
        ]);
    }

    #[test]
    fn distinct_policies_warn_separately() {
        // Two CPUs pinned to `performance`, two more on `schedutil` with
        // a range: each policy gets its own line naming its CPUs.
        let cpus = [
            cpu(0, Some("performance"), Some(3_000_000), Some(3_000_000)),
            cpu(1, Some("performance"), Some(3_000_000), Some(3_000_000)),
            cpu(4, Some("schedutil"), Some(800_000), Some(3_500_000)),
            cpu(7, Some("schedutil"), Some(800_000), Some(3_500_000)),
        ];
        let warnings = judge(&cpus, None);
        assert_eq!(warnings, vec![
            "cpufreq governor `schedutil` (not `performance`) on CPUs 4,7".to_owned(),
            "CPU frequency scaling active on CPUs 4,7: 800-3500 MHz".to_owned(),
        ]);
    }

    #[test]
    fn turbo_enabled_warns_once() {
        assert_eq!(judge(&[], Some(true)), vec![
            "intel_pstate turbo enabled: CPU frequency will fluctuate".to_owned()
        ]);
        assert_eq!(judge(&[], Some(false)), Vec::<String>::new());
        assert_eq!(judge(&[], None), Vec::<String>::new());
    }

    #[test]
    fn governor_without_scaling_range_still_names_the_governor() {
        // cpufreq exposing a governor but no freqs (or vice versa):
        // each present fact is judged on its own.
        let cpus = [cpu(2, Some("ondemand"), None, None)];
        assert_eq!(judge(&cpus, None), vec![
            "cpufreq governor `ondemand` (not `performance`) on CPUs 2".to_owned()
        ]);
        let cpus = [cpu(2, None, Some(800_000), Some(1_200_000))];
        assert_eq!(judge(&cpus, None), vec![
            "CPU frequency scaling active on CPUs 2: 800-1200 MHz".to_owned()
        ]);
    }

    #[test]
    fn cpu_list_compresses_ranges() {
        assert_eq!(cpu_list(&[3]), "3");
        assert_eq!(cpu_list(&[0, 1, 2, 3, 7]), "0-3,7");
        assert_eq!(cpu_list(&[0, 2, 5, 6]), "0,2,5-6");
        // Unsorted and duplicated input still compresses.
        assert_eq!(cpu_list(&[6, 5, 6, 0, 2]), "0,2,5-6");
        assert_eq!(cpu_list(&[]), "");
    }

    #[test]
    fn collect_runs_on_this_platform() {
        // The thin read layer runs wherever the tests run; on this
        // machine it exercises the real sysfs, elsewhere it is the
        // documented no-op. Either way it must not panic.
        let _ = collect();
    }
}
