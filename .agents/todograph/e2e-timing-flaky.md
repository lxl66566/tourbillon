---
id: e2e-timing-flaky
description: E2E compare verdict tests are flaky under machine noise
status: open
priority: 2
type: task
tags: [e2e, tests]
created_at: 2026-12-01T16:53:53.237378043Z
updated_at: 2026-12-01T16:53:53.237378043Z
---
When cargo test -p tourbillon --test e2e runs under load, identical-binary replay comparisons occasionally exceed the 5% noise threshold and flag unchanged benches as regressed (observed takes_n/4096 at 11.9%), or a loaded comparison flips an expected-exit-0 child to 1. ~1 failure in 3 full-suite runs. Ideas: raise the noise threshold or max pairs in KNOBS, or retry verdict-sensitive child runs.