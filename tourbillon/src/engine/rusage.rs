//! Kernel-time distortion signal (DESIGN section 4.5): `getrusage`
//! (RUSAGE_SELF) snapshots around each bench's sampling; when the process
//! spent a significant fraction of the sampled wall time in kernel mode,
//! the wall clock counted page faults and syscalls, not the bench body.
//! Two syscalls per bench, never per sample. tango's `cpu_sys` warning
//! and hyperfine's per-run user/system metrics are the models. Unix
//! only: a snapshot on other platforms is a zero that reports no share
//! (Windows GetProcessTimes is a documented v1 non-goal, DESIGN
//! section 4.5).

/// Cumulative system time of this process, in ns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Snapshot(u64);

impl Snapshot {
    /// Take a snapshot via `getrusage`. The call is infallible for
    /// `RUSAGE_SELF`; a failed call reports as a zero delta.
    #[cfg(unix)]
    pub(super) fn take() -> Self {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: `getrusage` with `RUSAGE_SELF` writes a valid `rusage`
        // and only reads the pointer it is given. A failed call reports
        // as a zero delta.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return Snapshot(0);
        }
        // SAFETY: the call succeeded and populated the struct.
        let usage = unsafe { usage.assume_init() };
        let secs = u64::try_from(usage.ru_stime.tv_sec).unwrap_or(0);
        let usecs = u64::try_from(usage.ru_stime.tv_usec).unwrap_or(0);
        Snapshot(
            secs.saturating_mul(1_000_000_000)
                .saturating_add(usecs.saturating_mul(1_000)),
        )
    }

    /// Take a snapshot; a no-op off Unix, where no share is ever
    /// reported.
    #[cfg(not(unix))]
    pub(super) fn take() -> Self {
        Snapshot(0)
    }
}

/// Kernel-mode fraction of the sampled wall time between two snapshots.
/// Pure over injected values; `None` off Unix (no snapshot API worth the
/// v1 surface) and when no wall time was sampled. The saturating
/// subtraction treats a clock oddity as no kernel time rather than a
/// negative share.
pub(super) fn kernel_share(before: Snapshot, after: Snapshot, wall_ns: u64) -> Option<f64> {
    if cfg!(not(unix)) || wall_ns == 0 {
        return None;
    }
    Some(after.0.saturating_sub(before.0) as f64 / wall_ns as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fraction_matches_hand_computation() {
        // 0.6 ms of kernel time in a 5 ms sampling window.
        assert_eq!(
            kernel_share(Snapshot(100_000), Snapshot(700_000), 5_000_000),
            Some(0.12)
        );
        // No kernel time at all is a real zero, not an unknown.
        assert_eq!(kernel_share(Snapshot(0), Snapshot(0), 5_000_000), Some(0.0));
    }

    #[test]
    fn degenerate_inputs_report_none() {
        // Nothing sampled: no share. A backwards delta saturates to a
        // zero share instead of going negative.
        assert_eq!(kernel_share(Snapshot(0), Snapshot(0), 0), None);
        assert_eq!(
            kernel_share(Snapshot(900), Snapshot(100), 5_000_000),
            Some(0.0)
        );
    }

    #[test]
    fn snapshots_advance_on_unix() {
        // The real snapshot API runs wherever the tests run; on Unix the
        // system time of a CPU-bound process must not go backwards.
        let before = Snapshot::take();
        let after = Snapshot::take();
        assert!(after.0 >= before.0);
    }
}
