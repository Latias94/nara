use super::{AllocSnapshot, measure_allocs};
// The scene-cook feature already supplies Serde and the JSON wire codec.
use nara_asset::import_settings_serde as serde;
use nara_reflect::runtime_wire::{decode_json, encode_json};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Write},
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

#[derive(Default)]
pub(super) struct Bench {
    pub(super) timing: bool,
    allocations: BTreeMap<String, AllocSnapshot>,
    results: Vec<Scenario>,
}

pub(super) fn benchmark(workload: fn(&mut Bench)) {
    // Rebuild the fixture so timing starts at the same simulation step,
    // including for one-shot animations and fixed-step physics.
    static MEASUREMENT: Mutex<()> = Mutex::new(());
    let _lock = MEASUREMENT.lock().unwrap_or_else(|e| e.into_inner());
    let mut bench = Bench::default();
    workload(&mut bench);
    bench.timing = true;
    workload(&mut bench);
    assert!(bench.allocations.is_empty(), "missing timing pass");
    if let Some(path) = env::var_os("NARA_PERF_SOAK_JSON") {
        append_lines(Path::new(&path), &bench.results).expect("append perf_soak JSON lines");
    }
    if let Some(path) = env::var_os("NARA_PERF_SOAK_REPORT") {
        publish(Path::new(&path), bench.results).expect("write perf_soak report");
    }
}

impl Bench {
    pub(super) fn counters(&mut self, counters: &[(&str, usize)]) {
        if self.timing {
            let result = self.results.last_mut().expect("measured scenario");
            for &(key, value) in counters {
                result.counters.insert(key.to_owned(), value);
            }
        }
    }

    #[track_caller]
    pub(super) fn steady(
        &mut self,
        name: &str,
        ticks: usize,
        allocs: usize,
        reallocs: usize,
        mut tick: impl FnMut(),
    ) {
        let scenario = format!("{name} steady");
        if self.timing {
            return self.sample(scenario, ticks, tick);
        }
        let m = measure_allocs(|| {
            for _ in 0..ticks {
                tick();
            }
        });
        println!("{scenario} x{ticks} {m:?}");
        assert!(
            m.alloc_count <= allocs && m.realloc_count <= reallocs,
            "{name} exceeded {allocs} allocations / {reallocs} reallocations: {m:?}"
        );
        assert_eq!(m.live_bytes_delta, 0, "{name} retained memory: {m:?}");
        self.allocations.insert(scenario, m);
    }

    #[track_caller]
    pub(super) fn soak(&mut self, name: &str, cycles: usize, mut cycle: impl FnMut()) {
        cycle();
        cycle(); // Populate free lists and both sides of double-buffered queues.
        let scenario = format!("{name} soak");
        if self.timing {
            return self.sample(scenario, cycles, cycle);
        }
        let mut total = AllocSnapshot::default();
        let mut peak = 0;
        for _ in 0..cycles {
            let m = measure_allocs(&mut cycle);
            total.alloc_count += m.alloc_count;
            total.realloc_count += m.realloc_count;
            total.alloc_bytes += m.alloc_bytes;
            total.live_bytes_delta += m.live_bytes_delta;
            peak = peak.max(total.live_bytes_delta);
        }
        let live = total.live_bytes_delta;
        println!("{scenario} x{cycles} peak={peak} final={live} B");
        assert_eq!((peak, live), (0, 0), "{name} retained memory");
        self.allocations.insert(scenario, total);
    }

    fn sample(&mut self, name: String, count: usize, mut step: impl FnMut()) {
        let m = self.allocations.remove(&name).expect("allocation pass");
        let mut samples = Vec::with_capacity(count);
        for _ in 0..count {
            let start = Instant::now();
            step();
            samples.push(start.elapsed());
        }
        let result = Scenario::summarize(name, samples, m);
        println!("{result:?}");
        self.results.push(result);
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(crate = "serde")]
struct Scenario {
    name: String,
    sample_count: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    mean_ms: f64,
    alloc_count: usize,
    realloc_count: usize,
    net_retained_bytes: i64,
    #[serde(skip)]
    alloc_bytes: usize,
    #[serde(skip)]
    counters: BTreeMap<String, usize>,
}

impl Scenario {
    fn summarize(name: String, mut samples: Vec<Duration>, m: AllocSnapshot) -> Self {
        samples.sort_unstable();
        let sample_count = samples.len();
        let ms = |d: Duration| d.as_nanos() as f64 / 1_000_000.0;
        // Nearest rank is one-based, including when n is smaller than 100.
        let rank = |pct: usize| ms(samples[(sample_count * pct).div_ceil(100) - 1]);
        Self {
            name,
            sample_count,
            min_ms: ms(samples[0]),
            p50_ms: rank(50),
            p95_ms: rank(95),
            p99_ms: rank(99),
            max_ms: ms(samples[sample_count - 1]),
            mean_ms: ms(samples.iter().sum()) / sample_count as f64,
            alloc_count: m.alloc_count,
            realloc_count: m.realloc_count,
            net_retained_bytes: m.live_bytes_delta,
            alloc_bytes: m.alloc_bytes,
            counters: BTreeMap::new(),
        }
    }
}

// Totals over the allocation pass, including successful reallocations and their new layouts.
#[derive(Serialize)]
#[serde(crate = "serde")]
struct Baseline<'a> {
    scenario: &'a str,
    samples: usize,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    steady_allocs: usize,
    steady_bytes: usize,
    counters: &'a BTreeMap<String, usize>,
}

fn write_lines(mut out: impl Write, scenarios: &[Scenario]) -> io::Result<()> {
    for s in scenarios {
        let line = Baseline {
            scenario: &s.name,
            samples: s.sample_count,
            p50_us: s.p50_ms * 1000.0,
            p95_us: s.p95_ms * 1000.0,
            p99_us: s.p99_ms * 1000.0,
            steady_allocs: s.alloc_count + s.realloc_count,
            steady_bytes: s.alloc_bytes,
            counters: &s.counters,
        };
        out.write_all(&encode_json(&line).map_err(io::Error::other)?)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn append_lines(path: &Path, scenarios: &[Scenario]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // An append-only handle cannot be locked on Windows. Serialize nextest writers too.
    let file = fs::File::options()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    file.lock()?;
    write_lines(file, scenarios)
}

#[derive(Deserialize, Serialize)]
#[serde(crate = "serde")]
struct Report {
    run_id: String,
    host_fingerprint: String,
    host_platform: String,
    host_arch: String,
    git_sha: Option<String>,
    scenarios: Vec<Scenario>,
}

fn host_fingerprint() -> io::Result<String> {
    if let Ok(value) = env::var("NARA_PERF_SOAK_HOST_FINGERPRINT")
        && !value.trim().is_empty()
    {
        return Ok(value);
    }
    let host = ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .find_map(|key| env::var(key).ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            let output = std::process::Command::new("hostname").output().ok()?;
            String::from_utf8(output.stdout).ok()
        })
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| io::Error::other("set NARA_PERF_SOAK_HOST_FINGERPRINT for this host"))?;
    let identity = format!("{}:{}:{}", env::consts::OS, env::consts::ARCH, host.trim());
    Ok(blake3::hash(identity.as_bytes()).to_hex().to_string())
}

fn publish(path: &Path, scenarios: Vec<Scenario>) -> io::Result<()> {
    // nextest uses one process per test. Lock a stable sibling across the
    // read/merge/atomic replace so concurrent writers and retries compose.
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_added_extension("lock"))?;
    lock.lock()?;
    static RUN_ID: OnceLock<String> = OnceLock::new();
    let run_id = RUN_ID.get_or_init(|| {
        env::var("NEXTEST_RUN_ID").unwrap_or_else(|_| {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap();
            format!("{}-{}", std::process::id(), now.as_nanos())
        })
    });
    let mut report = Report {
        run_id: run_id.clone(),
        host_fingerprint: host_fingerprint()?,
        host_platform: env::consts::OS.into(),
        host_arch: env::consts::ARCH.into(),
        git_sha: env::var("GIT_SHA").or_else(|_| env::var("GITHUB_SHA")).ok(),
        scenarios,
    };
    match fs::read(path) {
        Ok(bytes) if !bytes.is_empty() => {
            let previous: Report = decode_json(&bytes).map_err(io::Error::other)?;
            if previous.run_id == report.run_id
                && previous.host_fingerprint == report.host_fingerprint
            {
                for row in previous.scenarios {
                    if !report.scenarios.iter().any(|s| s.name == row.name) {
                        report.scenarios.push(row);
                    }
                }
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    report.scenarios.sort_by(|a, b| a.name.cmp(&b.name));
    let bytes = encode_json(&report).map_err(io::Error::other)?;
    nara_core::vfs::write_atomic_ephemeral(path, &bytes)
}

#[test]
fn nearest_rank_keeps_exact_and_fractional_ranks() {
    let samples = (1..=20).rev().map(Duration::from_millis).collect();
    let stats = Scenario::summarize("test".into(), samples, AllocSnapshot::default());
    assert_eq!(stats.sample_count, 20);
    assert_eq!(
        (stats.min_ms, stats.mean_ms, stats.max_ms),
        (1.0, 10.5, 20.0)
    );
    assert_eq!(
        (stats.p50_ms, stats.p95_ms, stats.p99_ms),
        (10.0, 19.0, 20.0)
    );
}

#[test]
fn json_lines_preserve_units_totals_and_escaped_names() {
    #[derive(Deserialize)]
    #[serde(crate = "serde")]
    struct Row {
        scenario: String,
        samples: usize,
        p50_us: f64,
        p95_us: f64,
        p99_us: f64,
        steady_allocs: usize,
        steady_bytes: usize,
        counters: BTreeMap<String, usize>,
    }

    let mut out = Vec::new();
    for phase in ["steady", "soak"] {
        let mut row = Scenario::summarize(
            format!("two\nviews {phase}"),
            (1..=100).map(Duration::from_millis).collect(),
            AllocSnapshot {
                alloc_count: 2,
                realloc_count: 1,
                alloc_bytes: 144,
                ..Default::default()
            },
        );
        row.counters.insert("views".into(), 2);
        write_lines(&mut out, &[row]).unwrap();
    }
    let lines = std::str::from_utf8(&out).unwrap();
    assert!(lines.ends_with('\n'));
    assert_eq!(lines.lines().count(), 2);
    for (line, phase) in lines.lines().zip(["steady", "soak"]) {
        let row: Row = decode_json(line.as_bytes()).unwrap();
        assert_eq!(row.scenario, format!("two\nviews {phase}"));
        assert_eq!(row.samples, 100);
        assert_eq!(
            (row.p50_us, row.p95_us, row.p99_us),
            (50_000.0, 95_000.0, 99_000.0)
        );
        assert_eq!((row.steady_allocs, row.steady_bytes), (3, 144));
        assert_eq!(row.counters["views"], 2);
    }
}
