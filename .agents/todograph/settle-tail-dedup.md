---
id: settle-tail-dedup
description: "Dedup the settle tail: compare_bench and run_ab_pairs repeat the settle + unconfirmed-to-inconclusive annotation block verbatim"
status: done
priority: 3
type: task
tags: [refactor]
created_at: 2026-12-02T11:17:22.421805096Z
updated_at: 2026-12-02T11:32:19.844748928Z
done_at: 2026-12-02T11:32:19.844748928Z
---
Both sites do: let (settled, confirmation) = settle(...); outcome.verdict = settled; outcome.confirmation = confirmation; if let (Inconclusive, Some(Unconfirmed)) set inconclusive_reason = Some(Unconfirmed). Extract e.g. `fn settle_into(outcome: &mut impl {verdict, confirmation, inconclusive_reason}, ...)` or fold the Unconfirmed reason assignment into settle()'s return so callers cannot forget the third field.