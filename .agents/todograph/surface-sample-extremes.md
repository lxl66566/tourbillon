---
id: surface-sample-extremes
description: Surface min/max and Tukey-fenced extremes (ld15iqr/hd15iqr) from persisted raw samples in the estimate, table, and JSON
status: done
priority: 3
type: task
tags: [honesty]
assignee: lane-c
created_at: 2026-12-02T04:48:07.573038454Z
updated_at: 2026-12-02T05:41:13.8038016Z
done_at: 2026-12-02T05:41:13.8038016Z
---


## Resolution (2026-12-02, lane-c)

Estimate gains min/max and fenced_lo/fenced_hi (ld15iqr/hd15iqr), computed in
the solo estimate from the sorted set; stats.rs gains the fenced-extremes
helper. JSON and the persisted record carry the fields additively; old records
backfill from the persisted raw samples. The table keeps time/CI only: the
extremes are JSON-only (documented in DESIGN 7.1).