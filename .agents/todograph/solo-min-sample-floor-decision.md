---
id: solo-min-sample-floor-decision
description: Decide on a solo min-sample floor and small-n trim guard from the coverage simulation findings
status: open
priority: 3
type: decision
deps: [sequential-stop-coverage-simulation]
tags: [statistics, decision]
created_at: 2026-12-03T05:21:38.169414912Z
updated_at: 2026-12-03T06:43:48.010083306Z
---
Simulation finding (engine/sim.rs): a minimum-sample floor of 16 before the first solo precision check buys +8.6 coverage points on benches whose per-sample noise sits near --precision, at zero sample cost (19 vs 20 mean samples at precision 1%), and is inert where runs already stop late. The solo path currently trims and stops from the first 4-sample batch; the pair path already guards with its 16-pair trim minimum. Decision needed: adopt floor 16 (or 8) in solo::run, and whether the Tukey trim should engage only above a minimum sample count like the pair path does (the trim on 4-sample stops is the second coverage-eating mechanism, see the coverage table in docs/DESIGN.md section 4.2).
2026-12-03 caveat: the floor coverage cells behind this decision came from sim.rs's `SoloVariant::Floor`, whose checkpoint gating diverges from the shipped floor rule (see sim-floor-variant-fidelity); re-derive the numbers from the fixed replay before settling the floor.2026-12-03 re-derivation (sim-floor-variant-fidelity landed): the floor cells now replay the shipped rule with min_samples raised (checkpoint schedule unchanged, only the stop gated). At precision 1% the cv 2% cell reads shipped 81.5% at 20 mean samples, floor 8: 85.9% at 22 (+4.4 points for 2 samples), floor 16: 89.2% at 23 (+7.7 for 3); the lognormal cell is unchanged (89.9% shipped, 90.3% at both floors, +0.4); the spiky cell reads 90.7% shipped, floor 8: 92.5%, floor 16: 92.8% at 125 mean samples. The earlier zero-sample-cost claim was an artifact of the divergent checkpoint gating: a floor costs a few extra samples on early-stopping benches.