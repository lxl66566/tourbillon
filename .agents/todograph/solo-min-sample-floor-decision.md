---
id: solo-min-sample-floor-decision
description: Decide on a solo min-sample floor and small-n trim guard from the coverage simulation findings
status: open
priority: 3
type: decision
deps: [sequential-stop-coverage-simulation]
tags: [statistics, decision]
created_at: 2026-12-03T05:21:38.169414912Z
updated_at: 2026-12-03T05:21:38.169414912Z
---
Simulation finding (engine/sim.rs): a minimum-sample floor of 16 before the first solo precision check buys +8.6 coverage points on benches whose per-sample noise sits near --precision, at zero sample cost (19 vs 20 mean samples at precision 1%), and is inert where runs already stop late. The solo path currently trims and stops from the first 4-sample batch; the pair path already guards with its 16-pair trim minimum. Decision needed: adopt floor 16 (or 8) in solo::run, and whether the Tukey trim should engage only above a minimum sample count like the pair path does (the trim on 4-sample stops is the second coverage-eating mechanism, see the coverage table in docs/DESIGN.md section 4.2).