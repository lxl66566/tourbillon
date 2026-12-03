---
id: args-clone-probe-visibility
description: attribute args entries clone inside the timed body with no clone probe or share annotation; extend the clone-share probe to args entries
status: done
priority: 2
type: task
tags: [review]
assignee: lane-engine-r2
created_at: 2026-12-03T06:16:11.731310141Z
updated_at: 2026-12-03T07:12:28.12299161Z
done_at: 2026-12-03T07:12:28.12299161Z
---

Fresh review of main: attribute `args` entries (tourbillon-macros) do `Clone::clone(&*arg_static)` inside the timed runner and register with `clone_probe: None`, so unlike `bench_with_setup_mut`/`ab_pair_mut` there is no `clone N%` annotation or `clone_share_pct` field. `#[bench(args = [big_vec])]` silently measures clone+work — exactly the silent-misuse path the clone-share feature was built to expose. There is also no attribute form combining args with setup-outside-the-loop; the escape (`bench_with_setup` in `fn main()`) is undocumented.

Fix: extend the clone probe to args entries (same one-clone-per-call shape), and add a per-value setup recipe to the docs.
