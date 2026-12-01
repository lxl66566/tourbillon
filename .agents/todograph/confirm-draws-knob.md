---
id: confirm-draws-knob
description: "--confirm-draws K (default 1): p^K false-verdict survival for strict gates; JSON records draw count and per-draw verdicts"
status: done
priority: 2
type: task
deps: [pair-layout-bias-verdicts]
tags: [ab, statistics]
assignee: zcode-main
created_at: 2026-12-02T04:48:07.551653804Z
updated_at: 2026-12-02T05:48:24.736913516Z
done_at: 2026-12-02T05:48:24.733619953Z
---


## 2026-12-02 landed
`--confirm-draws K` (default 1, 0 disables, max 16) runs K confirmation draws; every draw must reproduce the verdict and its magnitude, so a false verdict with per-draw survival p survives K draws with probability p^K. The budget rule scales all-or-nothing with the count: the sequence runs only when K times the projected per-draw cost fits the quarter---max-time slice, so a recorded confirmed never quietly falls short of the requested count. `ConfirmDraw` moved to the shared contract types; Confirmed/Unconfirmed/Failed carry the completed draws; the JSON `confirmation` record lists every draw in its `draws` array when more than one ran (single-draw records keep their exact old shape); persisted records parse a missing `draws` as empty.