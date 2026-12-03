//! Kernel-time distortion signal: `getrusage` (RUSAGE_SELF) snapshots
//! around each bench's sampling; when the process spent a significant
//! fraction of the sampling's wall time in kernel mode, the measured
//! clock counted page faults and syscalls, not the bench body. Two
//! syscalls per bench, never per sample. tango's `cpu_sys` warning
//! and hyperfine's per-run user/system metrics are the models. Unix
//! only: a snapshot on other platforms reports no share (Windows
//! GetProcessTimes is a documented v1 non-goal).

/// Cumulative system time of this process, in ns; `None` when the
/// platform or syscall provides no snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Snapshot(Option<u64>);

impl Snapshot {
    /// Take a snapshot via `getrusage`. A failed call yields `None`.
    #[cfg(unix)]
    pub(super) fn take() -> Self {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: `getrusage` with `RUSAGE_SELF` writes a valid `rusage`
        // and only reads the pointer it is given.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return Snapshot(None);
        }
        // SAFETY: the call succeeded and populated the struct.
        let usage = unsafe { usage.assume_init() };
        let secs = u64::try_from(usage.ru_stime.tv_sec).unwrap_or(0);
        let usecs = u64::try_from(usage.ru_stime.tv_usec).unwrap_or(0);
        Snapshot(Some(
            secs.saturating_mul(1_000_000_000)
                .saturating_add(usecs.saturating_mul(1_000)),
        ))
    }

    /// Take a snapshot; unavailable off Unix.
    #[cfg(not(unix))]
    pub(super) fn take() -> Self {
        Snapshot(None)
    }
}

/// Kernel-mode fraction of the sampling's wall time between two
/// snapshots. The caller supplies the wall quantity to divide: the
/// accumulated sample values on wall-clock runs, the sampling window's
/// wall duration on CPU-clock runs, whose sample values carry CPU
/// time. Pure over injected values; `None` when either snapshot is
/// unavailable or the denominator is zero. The saturating subtraction
/// treats a clock oddity as no kernel time rather than a negative
/// share.
pub(super) fn kernel_share(before: Snapshot, after: Snapshot, wall_ns: u64) -> Option<f64> {
    let (Some(before), Some(after)) = (before.0, after.0) else {
        return None;
    };
    if wall_ns == 0 {
        return None;
    }
    Some(after.saturating_sub(before) as f64 / wall_ns as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fraction_matches_hand_computation() {
        // 0.6 ms of kernel time in a 5 ms sampling window.
        assert_eq!(
            kernel_share(Snapshot(Some(100_000)), Snapshot(Some(700_000)), 5_000_000),
            Some(0.12)
        );
        // No kernel time at all is a real zero, not an unknown.
        assert_eq!(
            kernel_share(Snapshot(Some(0)), Snapshot(Some(0)), 5_000_000),
            Some(0.0)
        );
    }

    #[test]
    fn degenerate_inputs_report_none() {
        // Nothing sampled or missing snapshot: no share. A backwards
        // delta saturates to a zero share instead of going negative.
        assert_eq!(kernel_share(Snapshot(Some(0)), Snapshot(Some(0)), 0), None);
        assert_eq!(
            kernel_share(Snapshot(None), Snapshot(Some(100)), 5_000_000),
            None
        );
        assert_eq!(
            kernel_share(Snapshot(Some(0)), Snapshot(None), 5_000_000),
            None
        );
        assert_eq!(
            kernel_share(Snapshot(Some(900)), Snapshot(Some(100)), 5_000_000),
            Some(0.0)
        );
    }

    #[test]
    fn snapshots_advance_on_unix() {
        let before = Snapshot::take();
        let after = Snapshot::take();
        #[cfg(unix)]
        assert!(matches!((before.0, after.0), (Some(b), Some(a)) if a >= b));
        #[cfg(not(unix))]
        assert_eq!(kernel_share(before, after, 5_000_000), None);
    }
}
