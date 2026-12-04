---
id: doc-check-rustdoc-warnings
description: cargo doc -D warnings fails on 9 intra-doc errors; CI has no docs job to catch them
status: done
priority: 3
type: task
tags: [docs]
assignee: r2-docs
created_at: 2026-12-04T19:35:05.83786712Z
updated_at: 2026-12-04T19:49:04.682922858Z
done_at: 2026-12-04T19:49:04.682922858Z
---
Reproduce: `RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --workspace`. Errors:

- lib.rs:904 `[main]` is ambiguous (fn vs attribute macro) in a public doc comment.
- engine/pair.rs:244 unresolved link `ConfirmDraw` (doc-hidden module).
- engine/clock.rs:85 public docs link private `MAX_OBSERVATIONS` and `BUDGET`.
- engine/worker.rs:42,90 public docs link private `LAYOUT_PAD_KEY` / `RPC_TOKEN_KEY`.
- engine/mod.rs:142 public docs link private `validate_cfg`.

Most sites are in doc-hidden modules, so this is hygiene rather than user-facing breakage; lib.rs `main` is documented surface. Fix the links (backticks for private items, `main()` / `attribute@main`, import or fully qualify `ConfirmDraw`) and consider adding a `cargo doc` check to the check job.