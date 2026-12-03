---
id: pair-fnmut-arms
description: ab_pair arms must be `Fn`, so stateful bodies need RefCell or two plain benches (losing drift cancellation); allow stateful arms
status: done
priority: 2
type: task
tags: [api, ab]
assignee: lane-ab
created_at: 2026-12-02T19:48:39.521953186Z
updated_at: 2026-12-03T05:40:37.260334633Z
done_at: 2026-12-03T05:40:37.260334633Z
---
Field feedback (AbsoluteX, 2026-12-03): the reporter's pair arms deliberately carry state (a reused decoder and output buffer, to match a dec-st bulk workload's semantics). The Fn contract forces RefCell; the documented alternative ("register two ordinary benches") loses the interleaved pair's drift cancellation, which is the reason to use a pair at all. The interface is genuinely awkward for this legitimate use case.

Why arms are Fn today: ab_pair/ab_pair_mut (lib.rs) wrap both routines in Arc<dyn Fn(_)> because the same closure instance serves the solo arm entries, the interleaved pair, and the layout-copy monomorphizations (layout.rs body_copy/body_copy_mut call back into the shared instance), plus the worker replay paths.

Candidate designs:
- Per-draw arm factories: accept a start thunk per arm (like the existing StartBody, `FnOnce() -> Body`) so every measurement draw (solo arm, each layout copy, confirmation redraw, worker replay) builds fresh state. Keeps interleaving, copies, and replay intact; the ab_pair read-only-input guarantee needs a rethought form (the factory captures its own reference).
- Additive variants alongside the existing entries (e.g. ab_pair_state), keeping the Fn contracts verbatim for existing users.

Index: lib.rs ab_pair/ab_pair_mut (~505-620), arm_start/arm_start_mut/pair_start/pair_start_mut, `type Body = Box<dyn FnMut()>` (lib.rs:122); solo entries already accept FnMut (bench_fn, bench_with_setup), so only the pair surface restricts.
