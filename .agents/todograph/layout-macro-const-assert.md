---
id: layout-macro-const-assert
description: Tie copy_dispatch/copy_padding hand-unrolled 8-arm macros to MAX_LAYOUT_COPIES with a compile-time assertion
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:25.875911882Z
updated_at: 2026-12-02T11:32:19.845171514Z
done_at: 2026-12-02T11:32:19.845171514Z
---
layout.rs copy_dispatch! and copy_padding! enumerate literal arms 0..7 while MAX_LAYOUT_COPIES is an independent `const 8`. Raising the const today compiles fine and turns into a runtime panic in copy_dispatch (the project prefers compile-time checks). Add `const _: () = assert!(MAX_LAYOUT_COPIES == 8);` (or per-macro arm-count consts asserted against the max) so the mismatch fails the build.