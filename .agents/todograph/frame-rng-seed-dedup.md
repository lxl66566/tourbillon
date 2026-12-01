---
id: frame-rng-seed-dedup
description: Frame::new hand-rolls the same wall-clock + Stafford mix13 seeding as LayoutPadRng; share one seed/mix helper
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:29.251881536Z
updated_at: 2026-12-02T11:32:19.845712867Z
done_at: 2026-12-02T11:32:19.845712867Z
---
compare.rs Frame::new() (wall-clock nanos ^ spawn counter, then mix13 constants 0xbf58476d1ce4e5b9/0x94d049bb133111eb) and LayoutPadRng::from_clock/from_state duplicate the same seeding technique with different inline constants. Extract one small mix/seed helper so both draw from one audited implementation.