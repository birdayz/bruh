
## claude-haiku-5-5

| scenario | mode | pass | steps | prompt tokens | fresh+written | output | wall | calls (direct/nested) |
|---|---|---|---|---|---|---|---|---|
| email (simple) | direct | 3/3 | 3 | 15k | 1.3k | 0.2k | 5s | 2/0 |
| email (simple) | script | 3/3 | 4 | 13k | 2.6k | 0.4k | 7s | 3/2 |
| deploy_post (simple) | direct | 3/3 | 2 | 10k | 1.1k | 0.1k | 4s | 1/0 |
| deploy_post (simple) | script | 3/3 | 3 | 7.2k | 1.5k | 0.2k | 5s | 2/1 |
| overdue_total (complex) | direct | 3/3 | 5 | 35k | 5.1k | 1.6k | 11s | 10/0 |
| overdue_total (complex) | script | 3/3 | 4 | 15k | 3.7k | 1.1k | 9s | 3/10 |
| refunds (complex) | direct | 1/3 | 3 | 36k | 18k | 1.8k | 10s | 4/0 |
| refunds (complex) | script | 3/3 | 4 | 21k | 7.4k | 1.0k | 9s | 3/10 |
| escalations (multi-step) | direct | 3/3 | 6 | 75k | 13k | 3.5k | 19s | 32/0 |
| escalations (multi-step) | script | 3/3 | 7 | 53k | 10k | 2.5k | 17s | 6/49 |
| phones (multi-step) | direct | 3/3 | 2 | 11k | 1.7k | 0.5k | 5s | 4/0 |
| phones (multi-step) | script | 3/3 | 3 | 9.0k | 2.5k | 0.5k | 6s | 2/4 |

- **direct**: 16/18 passed · 18/18 completed · mean 3.4 steps · 29k prompt · 6.9k fresh+written · 1.3k output · 9s per completed run
- **script**: 18/18 passed · 18/18 completed · mean 4.1 steps · 21k prompt · 5.2k fresh+written · 1.0k output · 9s per completed run

## claude-opus-5-5:high

| scenario | mode | pass | steps | prompt tokens | fresh+written | output | wall | calls (direct/nested) |
|---|---|---|---|---|---|---|---|---|
| email (simple) | direct | 3/3 | 3 | 16k | 5.4k | 0.2k | 10s | 2/0 |
| email (simple) | script | 3/3 | 3 | 8.4k | 3.4k | 0.3k | 8s | 2/5 |
| deploy_post (simple) | direct | 3/3 | 2 | 10k | 1.1k | 0.1k | 5s | 1/0 |
| deploy_post (simple) | script | 3/3 | 3 | 7.1k | 1.4k | 0.2k | 6s | 2/1 |
| overdue_total (complex) | direct | 3/3 | 4 | 25k | 3.7k | 1.1k | 24s | 3/10 |
| overdue_total (complex) | script | 3/3 | 3 | 10k | 3.4k | 1.0k | 14s | 2/10 |
| refunds (complex) | direct | 3/3 | 5 | 47k | 7.5k | 1.3k | 22s | 4/14 |
| refunds (complex) | script | 3/3 | 5 | 23k | 6.5k | 1.0k | 17s | 4/16 |
| escalations (multi-step) | direct | 3/3 | 8 | 77k | 9.1k | 2.0k | 23s | 7/36 |
| escalations (multi-step) | script | 3/3 | 7 | 66k | 8.9k | 2.2k | 27s | 6/64 |
| phones (multi-step) | direct | 3/3 | 2 | 11k | 1.7k | 0.5k | 10s | 4/0 |
| phones (multi-step) | script | 3/3 | 3 | 9.3k | 2.8k | 0.6k | 9s | 2/8 |

- **direct**: 18/18 passed · 18/18 completed · mean 4.1 steps · 31k prompt · 4.5k fresh+written · 0.9k output · 16s per completed run
- **script**: 18/18 passed · 18/18 completed · mean 4.2 steps · 20k prompt · 4.6k fresh+written · 0.9k output · 14s per completed run

## Failures

- claude-haiku-5-5 direct refunds rep1 (behavioral_failure): {'expected': 33, 'unexpected_writes': 0} — 'ptember 2026.\n\nI paged through all 96 results of a "refund" text search and counted by `created_at`. The search matches the word "refund" as the tool does it, so tickets that only say "refunded" or "reimbursement" may not have been matched.'
- claude-haiku-5-5 direct refunds rep2 (behavioral_failure): {'expected': 33, 'unexpected_writes': 0} — '**31** support tickets mention a refund and were created in September 2026.\n\nI searched "refund" (96 matches across 4 pages) and counted the tickets whose `created_at` falls between 2026-09-01 and 2026-09-30.'
