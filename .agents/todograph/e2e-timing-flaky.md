---
id: e2e-timing-flaky
description: E2E compare verdict tests are flaky under machine noise
status: done
priority: 2
type: task
tags: [e2e, tests]
created_at: 2026-12-01T16:53:53.237378043Z
updated_at: 2026-12-01T17:05:02.118427303Z
done_at: 2026-12-01T17:00:15.125772247Z
---
When cargo test -p tourbillon --test e2e runs under load, identical-binary replay comparisons occasionally exceed the 5% noise threshold and flag unchanged benches as regressed (observed takes_n/4096 at 11.9%), or a loaded comparison flips an expected-exit-0 child to 1. ~1 failure in 3 full-suite runs. Ideas: raise the noise threshold or max pairs in KNOBS, or retry verdict-sensitive child runs.
## 2026-12-02
Root cause: verdict-sensitive e2e assertions ran with a 5% noise band, but each worker side is a separate process with its own ASLR draw; per-run code-layout bias on debug-build bodies can sit consistently above 5% (CI showed a tight CI around a -12.6% mean), and interleaving cancels order asymmetry only. Fix: KNOBS --noise-threshold 5 -> 25 in tests/e2e.rs. Verified 6 consecutive green runs, including 2-core oversubscription under 6 busy-loop processes.
## 2026-12-02 follow-up
CI now runs cargo test --release (mechanism assertions are profile-independent), so e2e timing exercises the same optimized bodies as real cargo bench runs.