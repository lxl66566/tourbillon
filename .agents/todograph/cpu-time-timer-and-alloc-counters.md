---
id: cpu-time-timer-and-alloc-counters
description: "Review P3-7: optional CPU-time timer; alloc/counter outputs post-v1; multithread contention stays out of scope"
status: done
priority: 3
type: task
tags: [review, p3, statistics]
assignee: lane-report
created_at: 2026-12-02T08:44:24.761841408Z
updated_at: 2026-12-03T05:49:24.864769868Z
done_at: 2026-12-03T05:49:24.864769868Z
---
Roadmap items from the review (P3-7): an optional CPU-time timer (clock_threadtime/clock_gettime(CLOCK_THREAD_CPUTIME_ID)) would separate CPU work from wall waits; alloc counters (peak heap, allocation count via global alloc hooks) are post-v1 and need a plumbing decision (estimate fields are a schema addition). Multithread contention measurement is explicitly not a goal (peer survey verdict). Design constraint: the timer choice must stay out of config_hash or get its own dimension, since it changes what the numbers mean.