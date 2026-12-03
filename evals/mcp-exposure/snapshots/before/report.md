
## claude-haiku-5-5

| scenario | mode | pass | steps | prompt tokens | fresh+written | output | wall | calls (direct/nested) |
|---|---|---|---|---|---|---|---|---|
| email (simple) | direct | 3/3 | 3 | 15k | 1.3k | 0.2k | 6s | 2/0 |
| email (simple) | script | 3/3 | 7 | 21k | 2.9k | 0.7k | 10s | 6/2 |
| deploy_post (simple) | direct | 3/3 | 2 | 9.9k | 1.1k | 0.1k | 5s | 1/0 |
| deploy_post (simple) | script | 3/3 | 5 | 12k | 2.0k | 0.5k | 9s | 4/1 |
| overdue_total (complex) | direct | 3/3 | 6 | 42k | 5.7k | 1.9k | 15s | 12/0 |
| overdue_total (complex) | script | 3/3 | 8 | 29k | 5.3k | 1.6k | 16s | 7/13 |
| refunds (complex) | direct | 3/3 | 3 | 36k | 18k | 1.9k | 11s | 4/0 |
| refunds (complex) | script | 3/3 | 6 | 23k | 6.3k | 0.9k | 11s | 5/5 |
| escalations (multi-step) | direct | 3/3 | 7 | 80k | 12k | 3.7k | 20s | 33/0 |
| escalations (multi-step) | script | 3/3 | 10 | 64k | 10k | 2.7k | 21s | 9/43 |
| phones (multi-step) | direct | 3/3 | 2 | 11k | 1.7k | 0.5k | 5s | 4/0 |
| phones (multi-step) | script | 3/3 | 5 | 13k | 2.6k | 0.7k | 8s | 4/4 |

- **direct**: 18/18 passed · 18/18 completed · mean 3.8 steps · 32k prompt · 6.7k fresh+written · 1.4k output · 10s per completed run
- **script**: 18/18 passed · 18/18 completed · mean 6.8 steps · 27k prompt · 4.9k fresh+written · 1.2k output · 13s per completed run

## claude-opus-5-5:high

| scenario | mode | pass | steps | prompt tokens | fresh+written | output | wall | calls (direct/nested) |
|---|---|---|---|---|---|---|---|---|
| email (simple) | direct | 3/3 | 3 | 15k | 5.3k | 0.3k | 6s | 2/0 |
| email (simple) | script | 3/3 | 6 | 16k | 3.6k | 0.6k | 18s | 5/5 |
| deploy_post (simple) | direct | 3/3 | 2 | 9.9k | 1.1k | 0.1k | 7s | 1/0 |
| deploy_post (simple) | script | 3/3 | 4 | 9.4k | 1.6k | 0.3k | 8s | 3/1 |
| overdue_total (complex) | direct | 3/3 | 6 | 39k | 5.5k | 1.4k | 18s | 12/0 |
| overdue_total (complex) | script | 3/3 | 4 | 13k | 4.0k | 1.1k | 17s | 3/10 |
| refunds (complex) | direct | 3/3 | 5 | 56k | 19k | 2.1k | 24s | 6/0 |
| refunds (complex) | script | 3/3 | 6 | 23k | 6.0k | 1.1k | 23s | 5/14 |
| escalations (multi-step) | direct | 3/3 | 8 | 102k | 13k | 3.5k | 32s | 34/0 |
| escalations (multi-step) | script | 3/3 | 9 | 54k | 10k | 2.2k | 31s | 8/51 |
| phones (multi-step) | direct | 3/3 | 2 | 11k | 1.7k | 0.5k | 8s | 4/0 |
| phones (multi-step) | script | 3/3 | 4 | 10k | 2.2k | 0.6k | 13s | 3/4 |

- **direct**: 18/18 passed · 18/18 completed · mean 4.3 steps · 38k prompt · 7.3k fresh+written · 1.3k output · 17s per completed run
- **script**: 18/18 passed · 18/18 completed · mean 5.4 steps · 21k prompt · 4.7k fresh+written · 1.1k output · 18s per completed run
