---
id: published-crate-docs-reach
description: package include omits skills/ and docs/, so README doc links 404 on crates.io/docs.rs; make rustdoc canonical and purge DESIGN refs from public docs
status: cancelled
priority: 2
type: task
tags: [review]
created_at: 2026-12-03T06:16:16.543858842Z
updated_at: 2026-12-03T06:35:16.870696791Z
---

Fresh review of main (packaging):

- `tourbillon/Cargo.toml` `include` lists only LICENSE/README/benches/src/tests; `skills/` and `docs/` stay out of the package, so the README "Documentation" links to `skills/tourbillon/reference/*.md` 404 on crates.io and docs.rs. The full flag reference, JSON schema, and verdict semantics are repo-only.
- Public doc comments still cite "DESIGN section N.M" (lib.rs `AbPairSpec::layout_copies`, `bench_with_setup`, `tourbillon-macros/src/lib.rs` header, etc.), dangling for published-crate consumers; the reference docs are good but unreachable.
- `json.rs` writes `schema_version: 1` and promises renames bump it, but `skills/tourbillon/reference/output.md` never documents the field.

Direction: make lib.rs rustdoc the canonical external reference (port usage/output/fine-control content into module docs or doc-include), or include the reference docs in the package; purge DESIGN-section citations from public items; document `schema_version` for downstream scripts.

2026-12-03 maintainer decision: skills are excluded from the published package by design; the packaging half of this todo is withdrawn. The DESIGN-ref purge keeps following the opportunistic on-touch policy (scrub-design-section-refs). The one surviving concrete item — `schema_version` missing from output.md's JSON section — moved into diff-review-polish-batch.