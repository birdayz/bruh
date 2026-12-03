use std::collections::BTreeMap;
use std::fs::File;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use bruh_session_store_prototype::{
    Jsonl, Mode, Query, SessionStore, Sqlite, assert_loaded_equal,
    fixture::{self, Manifest},
};
use serde::Serialize;

#[derive(Serialize)]
struct Timing {
    operation: String,
    backend: String,
    samples: usize,
    median_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
}

fn timing(operation: &str, backend: &str, mut values: Vec<f64>) -> Timing {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Timing {
        operation: operation.into(),
        backend: backend.into(),
        samples: n,
        median_ms: values[n / 2],
        p95_ms: values[(n * 95).div_ceil(100) - 1],
        min_ms: values[0],
        max_ms: values[n - 1],
    }
}

fn measure<T>(samples: usize, mut f: impl FnMut() -> Result<T>) -> Result<Vec<f64>> {
    let mut times = Vec::new();
    for _ in 0..samples {
        let start = Instant::now();
        black_box(f()?);
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(times)
}

// All six permutations, arranged so each directed predecessor pair occurs
// equally often across a complete cycle, including repetition boundaries.
fn backend_order(sample: usize) -> [usize; 3] {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [1, 2, 0],
        [2, 0, 1],
        [0, 2, 1],
        [2, 1, 0],
        [1, 0, 2],
    ];
    ORDERS[sample % ORDERS.len()]
}

fn group<T>(
    operation: &str,
    stores: &[&dyn SessionStore; 3],
    samples: usize,
    f: impl Fn(&dyn SessionStore) -> Result<T>,
) -> Result<Vec<Timing>> {
    // Balance position and predecessor, not just position. Inputs are fixed and
    // results consumed. The last untimed backend also closes the initial cycle.
    let mut times = vec![Vec::new(); stores.len()];
    for store in stores {
        black_box(f(*store)?);
    }
    for n in 0..samples {
        for i in backend_order(n) {
            let start = Instant::now();
            black_box(f(stores[i])?);
            times[i].push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    Ok(stores
        .iter()
        .zip(times)
        .map(|(s, t)| timing(operation, s.label(), t))
        .collect())
}

fn command_output(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default()
}

#[derive(Serialize)]
struct Report {
    cache: String,
    manifest: Manifest,
    sqlite_version: String,
    sqlite_pragmas: String,
    system: String,
    rust: String,
    rg: String,
    filesystem: String,
    sizes: BTreeMap<String, u64>,
    timings: Vec<Timing>,
}

fn bytes(path: &Path) -> Result<u64> {
    if path.is_file() {
        return Ok(std::fs::metadata(path)?.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        total += bytes(&entry?.path())?;
    }
    Ok(total)
}

fn rg_ids(files: &Jsonl, word: &str) -> Result<Vec<i64>> {
    let output = Command::new("rg")
        .args([
            "--no-config",
            "--no-ignore",
            "--hidden",
            "--fixed-strings",
            "--word-regexp",
            "--files-with-matches",
            "--glob",
            "*.jsonl",
            "--",
            word,
        ])
        .arg(files.root.join("sessions"))
        .output()
        .context("run ripgrep")?;
    ensure!(
        matches!(output.status.code(), Some(0 | 1)),
        "rg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut ids = String::from_utf8(output.stdout)?
        .lines()
        .map(|line| {
            let p = Path::new(line);
            Ok(p.file_stem()
                .context("rg filename")?
                .to_string_lossy()
                .parse::<i64>()?)
        })
        .collect::<Result<Vec<_>>>()?;
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn warm(
    manifest: &Manifest,
    files: &Jsonl,
    sqlite: &Sqlite,
    indexed: &Sqlite,
    samples: usize,
) -> Result<Vec<Timing>> {
    let stores: [&dyn SessionStore; 3] = [files, sqlite, indexed];
    let mut timings = Vec::new();
    black_box(files.current_picker(50)?);
    timings.push(timing(
        "current-picker-filenames-only",
        "jsonl",
        measure(samples, || files.current_picker(50))?,
    ));
    black_box(files.picker_cached_stat(50)?);
    timings.push(timing(
        "picker-stat-once-filenames-only",
        "jsonl",
        measure(samples, || files.picker_cached_stat(50))?,
    ));
    let deep = fixture::info((manifest.sessions as i64 / 10).max(1)).key();
    for (label, query) in [
        (
            "list/first-50",
            Query {
                limit: 50,
                ..Default::default()
            },
        ),
        (
            "list/deep-90pct-50",
            Query {
                after: Some(deep),
                limit: 50,
                project: None,
            },
        ),
        (
            "list/project-50",
            Query {
                project: Some("/projects/project-01"),
                limit: 50,
                after: None,
            },
        ),
        (
            "list/project-deep-50",
            Query {
                project: Some("/projects/project-01"),
                limit: 50,
                after: Some(deep),
            },
        ),
    ] {
        let expected = files.list(&query)?;
        for store in stores {
            ensure!(
                store.list(&query)? == expected,
                "list mismatch: {}",
                store.label()
            );
        }
        timings.extend(group(label, &stores, samples, |s| s.list(&query))?);
    }
    for word in ["rareterm", "sessionword", "absenttokenqz"] {
        let all = Query {
            limit: manifest.sessions + manifest.cases.len(),
            ..Default::default()
        };
        let expected = files.search(word, &all)?;
        for store in stores {
            ensure!(
                store.search(word, &all)? == expected,
                "search mismatch: {}",
                store.label()
            );
        }
        let mut expected_ids: Vec<_> = expected.iter().map(|i| i.id).collect();
        expected_ids.sort_unstable();
        ensure!(
            rg_ids(files, word)? == expected_ids,
            "raw rg corpus parity failed for {word}"
        );
        timings.extend(group(
            &format!("search-all/{word}"),
            &stores,
            samples,
            |s| s.search(word, &all),
        )?);
        timings.push(timing(
            &format!("search-all/{word}"),
            "rg+id-collection",
            measure(samples, || rg_ids(files, word))?,
        ));
        for (label, project) in [
            ("first-50", None),
            ("project-50", Some("/projects/project-01")),
        ] {
            let query = Query {
                limit: 50,
                project,
                after: None,
            };
            let expected = files.search(word, &query)?;
            for store in stores {
                ensure!(
                    store.search(word, &query)? == expected,
                    "filtered search mismatch"
                );
            }
            timings.extend(group(
                &format!("search-{label}/{word}"),
                &stores,
                samples,
                |s| s.search(word, &query),
            )?);
        }
    }
    for case in &manifest.cases {
        let expected = files.load(case.id)?;
        let replay = serde_json::to_value(files.replay(case.id)?)?;
        for store in stores {
            assert_loaded_equal(&expected, &store.load(case.id)?);
            ensure!(
                serde_json::to_value(store.replay(case.id)?)? == replay,
                "replay mismatch: {}",
                store.label()
            );
        }
        timings.extend(group(
            &format!("load-full/{}", case.label),
            &stores,
            samples,
            |s| s.load(case.id),
        )?);
        timings.extend(group(
            &format!("replay/{}", case.label),
            &stores,
            samples,
            |s| s.replay(case.id),
        )?);
    }
    Ok(timings)
}

#[cfg(unix)]
fn evict_file(path: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    let file = File::open(path)?;
    // Dirty pages cannot be advised away. These are exclusively this generated
    // benchmark's files; never flush/drop global caches or touch user sessions.
    file.sync_data()?;
    let result = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    ensure!(
        result == 0,
        "fadvise {}: {}",
        path.display(),
        std::io::Error::from_raw_os_error(result)
    );
    Ok(())
}

#[cfg(not(unix))]
fn evict_file(_path: &Path) -> Result<()> {
    anyhow::bail!("advised-cold mode requires Unix")
}

fn cold(
    manifest: &Manifest,
    files: &Jsonl,
    sqlite: &Sqlite,
    indexed: &Sqlite,
    samples: usize,
) -> Result<Vec<Timing>> {
    let stores: [&dyn SessionStore; 3] = [files, sqlite, indexed];
    sqlite.checkpoint_wal()?;
    indexed.checkpoint_wal()?;
    let mut timings = Vec::new();
    for case in &manifest.cases {
        let expected = serde_json::to_value(files.replay(case.id)?)?;
        for store in stores {
            ensure!(
                serde_json::to_value(store.replay(case.id)?)? == expected,
                "cold replay mismatch"
            );
        }
        let mut values = vec![Vec::new(); 3];
        for n in 0..samples {
            for i in backend_order(n) {
                match i {
                    0 => {
                        evict_file(&files.path(case.id))?;
                    }
                    1 => {
                        sqlite.connection.execute_batch("PRAGMA shrink_memory")?;
                        evict_file(&sqlite.path)?;
                    }
                    _ => {
                        indexed.connection.execute_batch("PRAGMA shrink_memory")?;
                        evict_file(&indexed.path)?;
                        evict_file(&files.path(case.id))?;
                        evict_file(&files.metadata_path(case.id))?;
                    }
                }
                let start = Instant::now();
                black_box(stores[i].replay(case.id)?);
                values[i].push(start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        for (store, values) in stores.iter().zip(values) {
            timings.push(timing(
                &format!("replay/{}", case.label),
                store.label(),
                values,
            ));
        }
    }
    Ok(timings)
}

fn plans(sqlite: &Sqlite, root: &Path, sessions: usize) -> Result<()> {
    let mut text = String::new();
    let deep = fixture::info((sessions as i64 / 10).max(1)).key();
    for (label, q, word) in [
        (
            "global-first",
            Query {
                limit: 50,
                ..Default::default()
            },
            None,
        ),
        (
            "global-deep",
            Query {
                limit: 50,
                after: Some(deep),
                project: None,
            },
            None,
        ),
        (
            "project-deep",
            Query {
                limit: 50,
                after: Some(deep),
                project: Some("/projects/project-01"),
            },
            None,
        ),
        (
            "rare-search",
            Query {
                limit: 50,
                ..Default::default()
            },
            Some("rareterm"),
        ),
        (
            "common-search",
            Query {
                limit: 50,
                ..Default::default()
            },
            Some("sessionword"),
        ),
        (
            "project-common-search",
            Query {
                limit: 50,
                project: Some("/projects/project-01"),
                after: None,
            },
            Some("sessionword"),
        ),
    ] {
        text.push_str(&format!(
            "{label}:\n{}\n\n",
            sqlite.query_plan(&q, word)?.join("\n")
        ));
    }
    let replay_id = sessions as i64 + 3;
    let (checkpoint, head): (i64, i64) = sqlite.connection.query_row(
        "SELECT checkpoint,head FROM sessions WHERE id=?",
        [replay_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    for (label, sql) in [
        (
            "replay-suffix",
            "SELECT payload,byte_offset,byte_length FROM records WHERE session_id=?1 AND seq>=?2 AND seq<=?3 AND kind IN ('item','compacted') ORDER BY seq",
        ),
        (
            "compat-usage",
            "SELECT payload,byte_offset,byte_length FROM records WHERE session_id=?1 AND kind='usage' AND seq<=?3 ORDER BY seq",
        ),
    ] {
        let mut statement = sqlite
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let rows = statement
            .query_map(rusqlite::params![replay_id, checkpoint, head], |r| {
                r.get::<_, String>(3)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        text.push_str(&format!("{label}:\n{}\n\n", rows.join("\n")));
    }
    print!("{text}");
    std::fs::write(root.join("plans.txt"), text)?;
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() >= 3,
        "usage: session-store seed DIR [sessions=10000] [turns=2] [tool-bytes=2048] | bench DIR [samples=24] | cold DIR [samples=24] | plans DIR"
    );
    let root = PathBuf::from(&args[2]);
    let number = |n: usize, default: usize| -> Result<usize> {
        Ok(args
            .get(n)
            .map(|s| s.parse())
            .transpose()?
            .unwrap_or(default))
    };
    if args[1] == "seed" {
        let manifest = fixture::seed(&root, number(3, 10000)?, number(4, 2)?, number(5, 2048)?)?;
        println!("{}", serde_json::to_string_pretty(&manifest)?);
        return Ok(());
    }
    let manifest: Manifest = serde_json::from_reader(
        File::open(root.join("manifest.json")).context("open generated corpus manifest")?,
    )?;
    ensure!(manifest.version == 1, "unsupported corpus version");
    let files = Jsonl::new(&root)?;
    let sqlite = Sqlite::open(&root.join("sessions.sqlite"), files.clone(), Mode::Payloads)?;
    let indexed = Sqlite::open(&root.join("index.sqlite"), files.clone(), Mode::Offsets)?;
    if args[1] == "plans" {
        return plans(&sqlite, &root, manifest.sessions);
    }
    let samples = number(3, 24)?;
    ensure!(samples > 0, "samples must be positive");
    let (cache, timings, filename) = match args[1].as_str() {
        "bench" => (
            "warm OS cache; position and predecessor balanced over six samples",
            warm(&manifest, &files, &sqlite, &indexed, samples)?,
            "warm.json",
        ),
        "cold" => (
            "best-effort advised-cold replay data pages; directory caches remain warm; not global cold cache",
            cold(&manifest, &files, &sqlite, &indexed, samples)?,
            "cold.json",
        ),
        _ => anyhow::bail!("unknown command"),
    };
    let sizes = BTreeMap::from([
        ("jsonl".into(), bytes(&root.join("sessions"))?),
        ("metadata".into(), bytes(&root.join("metadata"))?),
        ("sqlite-with-fts".into(), bytes(&sqlite.path)?),
        ("offset-index-with-fts".into(), bytes(&indexed.path)?),
    ]);
    let report = Report {
        cache:cache.into(),manifest,sqlite_version:rusqlite::version().into(),
        sqlite_pragmas:"WAL; synchronous=FULL; cache_size=-32768 (32 MiB per connection); foreign_keys=ON; busy_timeout=5000ms".into(),
        system:command_output("uname",&["-sm"]),rust:command_output("rustc",&["--version"]),rg:command_output("rg",&["--version"]),
        filesystem:command_output("stat",&["-f","-c","%T",&root.to_string_lossy()]),sizes,timings,
    };
    println!("operation\tbackend\tmedian_ms\tp95_ms");
    for t in &report.timings {
        println!(
            "{}\t{}\t{:.3}\t{:.3}",
            t.operation, t.backend, t.median_ms, t.p95_ms
        );
    }
    std::fs::write(root.join(filename), serde_json::to_vec_pretty(&report)?)?;
    Ok(())
}

fn main() -> Result<()> {
    run()
}

#[cfg(test)]
mod tests {
    use super::backend_order;

    #[test]
    fn schedule_balances_positions_and_predecessors_including_boundaries() {
        let mut positions = [[0; 3]; 3];
        let mut predecessors = [[0; 3]; 3];
        // Warm-up ends on backend 2, as does every full schedule cycle.
        let mut previous = 2;
        for n in 0..24 {
            for (position, backend) in backend_order(n).into_iter().enumerate() {
                positions[backend][position] += 1;
                predecessors[previous][backend] += 1;
                previous = backend;
            }
        }
        assert_eq!(positions, [[8; 3]; 3]);
        assert_eq!(predecessors, [[0, 12, 12], [12, 0, 12], [12, 12, 0]]);
    }
}
