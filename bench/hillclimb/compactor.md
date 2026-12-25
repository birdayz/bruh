# Hill climb: the compactor

Goal: when bruh compacts, the work after it goes on as if it had not: pass
rate not below the uncompacted reference, and fewer tokens than not
compacting. Guard: pass rate.

Model: Claude Sonnet 5.6 (Claude subscription), effort medium, tool mode
script. Numbers from another model start a new series.

Tune set: `cmp-tune` (bench/tbench.toml), 20 DeepSWE tasks of
`script-tune-x2` whose median peak context in hc7
(20261224-195308-script-tune-x2-hc7, Sonnet 5.6) was over ~115k tokens, the
two with no pass in six hc7 trials left out. All compacting arms use
`compaction.trigger_tokens: 100000`, so every trial compacts at least once.

Held-out: long TB 4.1 tasks (`tb41-sonnet-long`) at the natural 366k trigger,
and long DeepSWE tasks of `script-holdout-x2`; not read while climbing.

Metrics per arm: pass; input, uncached (input minus cache reads), output and
auxiliary tokens; $ at API prices (Sonnet $3/M input, cache read 0.1x, write
1.25x, output $15/M); compactions, summary size, the summary call's cache hit;
steps after the first compaction; after compaction: re-reads of files read
before it, repeated identical failing commands.

## Maxima

| Version | Commit | Change | Measured on | Pass | Cost |
|---|---|---|---|---|---|

## Rounds

### Round 1: engines (71515000)

Arms (config only, one binary): `cmp-off` (no compaction on these tasks),
`cmp-default` (default engine, 100k), `cmp-chunked` (chunked engine),
`cmp-structured` (default engine, structured_output). k=2.
