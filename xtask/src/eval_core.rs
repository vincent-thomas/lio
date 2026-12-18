#![allow(
  clippy::print_stdout,
  clippy::print_stderr,
  clippy::cast_precision_loss
)]

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

const DEFAULT_BENCH_RUNS: usize = 8;
const DEFAULT_MAX_REGRESSION_PCT: f64 = 5.0;
const DEFAULT_MIN_SPEEDUP_PCT: f64 = 1.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EvalExit {
  Faster,
  NotFaster,
  Failed,
}

#[allow(clippy::struct_excessive_bools)]
struct Config {
  base_ref: Option<String>,
  bench_runs: usize,
  max_regression_pct: f64,
  min_speedup_pct: f64,
  json_path: Option<PathBuf>,
  skip_bench: bool,
  skip_kani: bool,
  with_tests: bool,
  with_miri: bool,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      base_ref: None,
      bench_runs: DEFAULT_BENCH_RUNS,
      max_regression_pct: DEFAULT_MAX_REGRESSION_PCT,
      min_speedup_pct: DEFAULT_MIN_SPEEDUP_PCT,
      json_path: None,
      skip_bench: false,
      skip_kani: false,
      with_tests: false,
      with_miri: false,
    }
  }
}

struct StageResult {
  name: &'static str,
  passed: bool,
  skipped: bool,
  duration_secs: f64,
  detail: String,
}

struct HotpathFn {
  name: String,
  calls: u64,
  avg_ns: Option<f64>,
  total_bytes: Option<f64>,
  total_count: Option<f64>,
}

struct BenchComparison {
  name: String,
  calls: u64,
  base_ns: f64,
  candidate_ns: f64,
  speedup_pct: f64,
  base_alloc_bytes: Option<f64>,
  candidate_alloc_bytes: Option<f64>,
  base_alloc_count: Option<f64>,
  candidate_alloc_count: Option<f64>,
  regressed: bool,
  regression_reason: Option<String>,
}

struct BenchSummary {
  rounds: usize,
  baseline_only: bool,
  geomean_speedup_pct: f64,
  alloc_improved: bool,
  any_regression: bool,
  benchmarks: Vec<BenchComparison>,
}

struct TempWorktree {
  repo_root: PathBuf,
  path: PathBuf,
}

impl TempWorktree {
  fn cleanup(repo_root: &Path, path: &Path) {
    let _ = Command::new("git")
      .current_dir(repo_root)
      .args(["worktree", "remove", "--force"])
      .arg(path)
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .status();
    let _ = fs::remove_dir_all(path);
    let _ = Command::new("git")
      .current_dir(repo_root)
      .args(["worktree", "prune"])
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .status();
  }

  fn create(repo_root: &Path, git_ref: &str) -> Result<Self, String> {
    let path = repo_root.join("target/eval-core/base-worktree");
    Self::cleanup(repo_root, &path);
    if let Some(parent) = path.parent() {
      fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let output = Command::new("git")
      .current_dir(repo_root)
      .args(["worktree", "add", "--detach"])
      .arg(&path)
      .arg(git_ref)
      .output()
      .map_err(|e| format!("failed to run git worktree add: {e}"))?;
    if !output.status.success() {
      return Err(format!(
        "git worktree add --detach {} {git_ref} failed: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr).trim()
      ));
    }
    Ok(Self { repo_root: repo_root.to_path_buf(), path })
  }
}

impl Drop for TempWorktree {
  fn drop(&mut self) {
    Self::cleanup(&self.repo_root, &self.path);
  }
}

pub fn run(args: &[String]) -> Result<EvalExit, String> {
  let Some(cfg) = parse_args(args)? else {
    print_usage();
    return Ok(EvalExit::Faster);
  };

  let repo_root = git_repo_root()?;
  let report_path = cfg
    .json_path
    .unwrap_or_else(|| repo_root.join("target/eval-core/report.json"));
  let _ = fs::remove_file(&report_path);

  let base_ref = resolve_base_ref(&repo_root, cfg.base_ref.as_deref())?;
  let base_sha = git_rev_parse(&repo_root, &base_ref)?;
  let head_sha = git_rev_parse(&repo_root, "HEAD")?;
  if !git_is_ancestor(&repo_root, &base_sha, "HEAD") {
    return Err(format!(
      "HEAD ({}) is behind {base_ref} ({}); rebase or merge {base_ref} first",
      short_sha(&head_sha),
      short_sha(&base_sha),
    ));
  }

  eprintln!(
    "=== lio-core eval (base: {base_ref} @ {}, head: {}) ===",
    short_sha(&base_sha),
    short_sha(&head_sha),
  );

  let base_worktree = TempWorktree::create(&repo_root, &base_sha)?;
  let base_target_dir = repo_root.join("target/eval-core/base-target");

  let mut stages = Vec::new();
  let mut all_gates_passed = true;

  let public_api = run_stage("public_api", false, || {
    check_public_api(&repo_root, &base_worktree.path, &base_target_dir)
  });
  if !public_api.passed {
    all_gates_passed = false;
  }
  stages.push(public_api);

  let verus = run_stage("formal_verus", false, || {
    run_verus(&repo_root, &base_worktree.path)
  });
  if !verus.passed {
    all_gates_passed = false;
  }
  stages.push(verus);

  let kani = if cfg.skip_kani {
    StageResult {
      name: "formal_kani",
      passed: true,
      skipped: true,
      duration_secs: 0.0,
      detail: "skipped (--skip-kani)".to_owned(),
    }
  } else {
    run_stage("formal_kani", false, || {
      run_kani(&repo_root, &base_worktree.path, &base_target_dir)
    })
  };
  if !kani.passed {
    all_gates_passed = false;
  }
  stages.push(kani);

  let tests = if cfg.with_tests {
    run_stage("tests_and_purity", false, || run_tests_and_purity(&repo_root))
  } else {
    StageResult {
      name: "tests_and_purity",
      passed: true,
      skipped: true,
      duration_secs: 0.0,
      detail: "skipped (default; pass --with-tests to run)".to_owned(),
    }
  };
  if !tests.passed {
    all_gates_passed = false;
  }
  stages.push(tests);

  let memory = if cfg.with_miri {
    run_stage("memory_safety", false, || run_memory_safety(&repo_root))
  } else {
    StageResult {
      name: "memory_safety",
      passed: true,
      skipped: true,
      duration_secs: 0.0,
      detail: "skipped (default; pass --with-miri to run)".to_owned(),
    }
  };
  if !memory.passed {
    all_gates_passed = false;
  }
  stages.push(memory);

  let mut bench_summary: Option<BenchSummary> = None;
  let bench_stage = if cfg.skip_bench {
    StageResult {
      name: "benchmarks",
      passed: true,
      skipped: true,
      duration_secs: 0.0,
      detail: "skipped (--skip-bench)".to_owned(),
    }
  } else {
    let start = Instant::now();
    eprintln!("\n--- [benchmarks] ---");
    match run_benchmarks(
      &repo_root,
      &base_worktree.path,
      &base_target_dir,
      cfg.bench_runs,
      cfg.max_regression_pct,
    ) {
      Ok(summary) => {
        let detail = if summary.baseline_only {
          format!(
            "base lacks hotpath; recorded {} candidate functions ({} rounds)",
            summary.benchmarks.len(),
            summary.rounds
          )
        } else {
          format!(
            "geomean {:+.2}%, alloc_improved={} over {} rounds (any_regression={})",
            summary.geomean_speedup_pct,
            summary.alloc_improved,
            summary.rounds,
            summary.any_regression
          )
        };
        let passed = !summary.any_regression;
        bench_summary = Some(summary);
        StageResult {
          name: "benchmarks",
          passed,
          skipped: false,
          duration_secs: start.elapsed().as_secs_f64(),
          detail,
        }
      }
      Err(err) => {
        all_gates_passed = false;
        StageResult {
          name: "benchmarks",
          passed: false,
          skipped: false,
          duration_secs: start.elapsed().as_secs_f64(),
          detail: err,
        }
      }
    }
  };
  stages.push(bench_stage);

  drop(base_worktree);

  let (verdict, exit_code) = if !all_gates_passed {
    ("FAIL", EvalExit::Failed)
  } else if let Some(ref bench) = bench_summary {
    if bench.baseline_only {
      ("PASS_BASELINE_ONLY", EvalExit::Faster)
    } else if bench.any_regression {
      ("FAIL_REGRESSION", EvalExit::Failed)
    } else if bench.geomean_speedup_pct >= cfg.min_speedup_pct
      || bench.alloc_improved
    {
      ("PASS_FASTER", EvalExit::Faster)
    } else {
      ("PASS_NOT_FASTER", EvalExit::NotFaster)
    }
  } else {
    ("PASS_CORRECTNESS_ONLY", EvalExit::Faster)
  };

  write_json_report(
    &report_path,
    verdict,
    &base_ref,
    &base_sha,
    &head_sha,
    &stages,
    bench_summary.as_ref(),
  )?;

  print_summary(
    verdict,
    &base_ref,
    &stages,
    bench_summary.as_ref(),
    &report_path,
  );

  Ok(exit_code)
}

fn parse_args(args: &[String]) -> Result<Option<Config>, String> {
  let mut cfg = Config::default();
  let mut iter = args.iter();
  while let Some(arg) = iter.next() {
    match arg.as_str() {
      "-h" | "--help" => return Ok(None),
      "--base" => {
        let val = iter.next().ok_or("missing value for --base")?;
        cfg.base_ref = Some(val.clone());
      }
      "--bench-runs" => {
        let val = iter.next().ok_or("missing value for --bench-runs")?;
        let n: usize =
          val.parse().map_err(|_| format!("invalid --bench-runs: {val}"))?;
        if n == 0 {
          return Err("--bench-runs must be >= 1".to_owned());
        }
        cfg.bench_runs = n;
      }
      "--max-regression" => {
        let val = iter.next().ok_or("missing value for --max-regression")?;
        let parsed: f64 = val
          .parse()
          .map_err(|_| format!("invalid --max-regression: {val}"))?;
        if !parsed.is_finite() || !(0.0..100.0).contains(&parsed) {
          return Err(format!(
            "--max-regression must be finite and in [0, 100): {val}"
          ));
        }
        cfg.max_regression_pct = parsed;
      }
      "--min-speedup" => {
        let val = iter.next().ok_or("missing value for --min-speedup")?;
        let parsed: f64 =
          val.parse().map_err(|_| format!("invalid --min-speedup: {val}"))?;
        if !parsed.is_finite() || parsed < 0.0 {
          return Err(format!("--min-speedup must be finite and >= 0: {val}"));
        }
        cfg.min_speedup_pct = parsed;
      }
      "--json" => {
        let val = iter.next().ok_or("missing value for --json")?;
        cfg.json_path = Some(PathBuf::from(val));
      }
      "--skip-bench" => cfg.skip_bench = true,
      "--skip-kani" => cfg.skip_kani = true,
      "--skip-miri" => cfg.with_miri = false,
      "--with-tests" => cfg.with_tests = true,
      "--with-miri" => cfg.with_miri = true,
      other => return Err(format!("unknown argument for eval-core: {other}")),
    }
  }
  Ok(Some(cfg))
}

fn print_usage() {
  eprintln!(
    "\
Usage: cargo xtask eval-core [OPTIONS]

Evaluates lio-core against a base revision:
  1. Public API   Exact cargo-public-api equality vs base
  2. Formal       xtask verify: Verus (0 errors, verified >= base) + Kani function contracts
  3. Benchmarks   Interleaved release hotpath core_bench vs base (wall/throughput, CPU, allocs)
  Optional:       --with-tests (fmt/asserts/purity/doc/tests), --with-miri (Miri)

Exit codes:
  0  PASS_FASTER (all gates passed and better hotpath numbers than base; or --skip-bench passed)
  1  FAIL / FAIL_REGRESSION (a gate failed or a benchmark regressed)
  2  PASS_NOT_FASTER (all correctness gates passed, no regression, not faster than base)

Options:
  --base <git-ref>          Base branch/commit (default: origin/main, fallback main)
  --bench-runs <N>          Interleaved benchmark rounds (default: {DEFAULT_BENCH_RUNS})
  --max-regression <PCT>    Max per-benchmark regression % (default: {DEFAULT_MAX_REGRESSION_PCT})
  --min-speedup <PCT>       Min geomean speedup % (default: {DEFAULT_MIN_SPEEDUP_PCT})
  --json <path>             Write JSON report (default: target/eval-core/report.json)
  --skip-bench              Skip benchmark stage
  --skip-kani               Skip Kani stage
  --with-tests              Also run fmt, asserts, purity, rustdoc, and test suite
  --with-miri               Also run Miri memory-safety stage
  --skip-miri               Skip Miri stage (default)"
  );
}

fn run_stage(
  name: &'static str,
  skipped: bool,
  f: impl FnOnce() -> Result<String, String>,
) -> StageResult {
  eprintln!("\n--- [{name}] ---");
  let start = Instant::now();
  match f() {
    Ok(detail) => {
      let secs = start.elapsed().as_secs_f64();
      eprintln!("[{name}] PASS ({secs:.2}s): {detail}");
      StageResult { name, passed: true, skipped, duration_secs: secs, detail }
    }
    Err(err) => {
      let secs = start.elapsed().as_secs_f64();
      eprintln!("[{name}] FAIL ({secs:.2}s): {err}");
      StageResult {
        name,
        passed: false,
        skipped,
        duration_secs: secs,
        detail: err,
      }
    }
  }
}

fn check_public_api(
  repo_root: &Path,
  base_worktree: &Path,
  base_target_dir: &Path,
) -> Result<String, String> {
  crate::ensure_cargo_tool("public-api", "cargo-public-api")?;

  let args = ["public-api", "--color", "never", "-p", "lio-core"];
  let base_target_str =
    base_target_dir.to_str().ok_or("non-utf8 base target dir")?;

  let base_api = cmd_stdout(
    base_worktree,
    "cargo",
    &args,
    &[("CARGO_TARGET_DIR", base_target_str), ("RUSTDOCFLAGS", "")],
  )?;
  let cand_api =
    cmd_stdout(repo_root, "cargo", &args, &[("RUSTDOCFLAGS", "")])?;

  if base_api == cand_api {
    let count = cand_api.lines().filter(|l| !l.trim().is_empty()).count();
    return Ok(format!("public-api: identical ({count} public API items)"));
  }

  let base_lines: BTreeSet<&str> = base_api.lines().collect();
  let cand_lines: BTreeSet<&str> = cand_api.lines().collect();
  let mut diff = String::new();
  for line in base_lines.difference(&cand_lines) {
    let _ = writeln!(diff, "-{line}");
  }
  for line in cand_lines.difference(&base_lines) {
    let _ = writeln!(diff, "+{line}");
  }
  Err(format!("public API changed:\n{diff}"))
}

fn run_verus(repo_root: &Path, base_worktree: &Path) -> Result<String, String> {
  let (cand_verified, cand_summary) = run_verus_in(repo_root)?;
  let (base_verified, _) = run_verus_in(base_worktree)?;
  if cand_verified < base_verified {
    return Err(format!(
      "Verus verified count decreased compared to base: base={base_verified}, candidate={cand_verified}"
    ));
  }
  Ok(format!("{cand_summary} (base={base_verified})"))
}

fn run_verus_in(dir: &Path) -> Result<(usize, String), String> {
  let output = Command::new("bash")
    .current_dir(dir)
    .args(["scripts/verify-verus.sh", "-p", "lio-core"])
    .env_remove("RUSTUP_TOOLCHAIN")
    .output()
    .map_err(|e| format!("failed to spawn verify-verus.sh: {e}"))?;

  let stdout = String::from_utf8_lossy(&output.stdout);
  let stderr = String::from_utf8_lossy(&output.stderr);
  if !stdout.is_empty() {
    eprint!("{stdout}");
  }
  if !stderr.is_empty() {
    eprint!("{stderr}");
  }
  if !output.status.success() {
    return Err(format!("verify-verus.sh failed with {}", output.status));
  }
  let summary = stdout
    .lines()
    .chain(stderr.lines())
    .find(|l| l.contains("verification results::"))
    .ok_or_else(|| {
      "Verus output missing 'verification results::' summary".to_owned()
    })?
    .trim()
    .to_owned();
  let (verified, errors) = parse_verus_summary(&summary)?;
  if verified == 0 || errors != 0 {
    return Err(format!(
      "Verus verification failed or empty: {verified} verified, {errors} errors"
    ));
  }
  Ok((verified, summary))
}

fn parse_verus_summary(line: &str) -> Result<(usize, usize), String> {
  let rest = line
    .split_once("verification results::")
    .map(|(_, r)| r)
    .ok_or_else(|| format!("malformed Verus summary: {line}"))?;
  let mut verified = None;
  let mut errors = None;
  for part in rest.split(',') {
    let mut words = part.split_whitespace();
    if let (Some(n_str), Some(label)) = (words.next(), words.next())
      && let Ok(n) = n_str.parse::<usize>()
    {
      if label == "verified" {
        verified = Some(n);
      } else if label == "errors" || label == "error" {
        errors = Some(n);
      }
    }
  }
  match (verified, errors) {
    (Some(v), Some(e)) => Ok((v, e)),
    _ => Err(format!("could not parse Verus counts from: {line}")),
  }
}

fn run_kani(
  repo_root: &Path,
  base_worktree: &Path,
  base_target_dir: &Path,
) -> Result<String, String> {
  let harness_count =
    verify_kani_harnesses_preserved(repo_root, base_worktree, base_target_dir)?;
  run_cmd(
    repo_root,
    "cargo",
    &[
      "kani",
      "-Z",
      "function-contracts",
      "-p",
      "lio-core",
      "-j",
      "--output-format",
      "terse",
    ],
    &[],
  )?;
  Ok(format!("{harness_count} lio-core Kani harnesses verified"))
}

fn verify_kani_harnesses_preserved(
  repo_root: &Path,
  base_worktree: &Path,
  base_target_dir: &Path,
) -> Result<usize, String> {
  let base_target_str =
    base_target_dir.to_str().ok_or("non-utf8 base target dir")?;
  let base_harnesses = list_kani_harnesses(
    base_worktree,
    &[("CARGO_TARGET_DIR", base_target_str)],
  )?;
  let cand_harnesses = list_kani_harnesses(repo_root, &[])?;
  let missing: Vec<&str> =
    base_harnesses.difference(&cand_harnesses).map(String::as_str).collect();
  if !missing.is_empty() {
    return Err(format!(
      "compiled Kani harness(es) missing compared to base: {}",
      missing.join(", ")
    ));
  }
  Ok(cand_harnesses.len())
}

fn list_kani_harnesses(
  dir: &Path,
  envs: &[(&str, &str)],
) -> Result<BTreeSet<String>, String> {
  let out = cmd_stdout(
    &dir.join("lio-core"),
    "cargo",
    &["kani", "list", "-Z", "function-contracts", "--format", "pretty"],
    envs,
  )?;
  let mut harnesses = BTreeSet::new();
  for line in out.lines() {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') {
      continue;
    }
    let cols: Vec<&str> =
      trimmed.trim_matches('|').split('|').map(str::trim).collect();
    if cols.len() >= 4 && cols[1] == "lio_core" && !cols[3].is_empty() {
      harnesses.insert(format!("{}::{}", cols[2], cols[3]));
    } else if cols.len() == 3 && cols[1] == "lio_core" && !cols[2].is_empty() {
      harnesses.insert(cols[2].to_owned());
    }
  }
  if harnesses.is_empty() {
    return Err(format!(
      "no compiled Kani harnesses discovered in {}",
      dir.display()
    ));
  }
  Ok(harnesses)
}

fn run_tests_and_purity(repo_root: &Path) -> Result<String, String> {
  let warn_env = [("RUSTFLAGS", "-Dwarnings"), ("RUSTDOCFLAGS", "-Dwarnings")];

  run_cmd(repo_root, "cargo", &["fmt", "--check"], &[])?;
  run_cmd(repo_root, "bash", &["scripts/check-asserts.sh", "lio-core/"], &[])?;
  run_cmd(repo_root, "bash", &["scripts/check-core.sh"], &[])?;
  run_cmd(
    repo_root,
    "cargo",
    &["doc", "--no-deps", "-p", "lio-core"],
    &warn_env,
  )?;
  run_cmd(
    repo_root,
    "cargo",
    &["test", "-p", "lio-core", "--all-targets"],
    &warn_env,
  )?;
  run_cmd(
    repo_root,
    "cargo",
    &["test", "-p", "lio-core", "--all-targets", "--release"],
    &warn_env,
  )?;
  run_cmd(repo_root, "cargo", &["test", "--doc", "-p", "lio-core"], &warn_env)?;
  run_cmd(
    repo_root,
    "cargo",
    &["check", "-p", "lio-core", "--target", "wasm32-wasip3"],
    &warn_env,
  )?;

  Ok(
    "fmt, asserts, purity, doc, debug+release+doc+wasm tests passed".to_owned(),
  )
}

fn run_memory_safety(repo_root: &Path) -> Result<String, String> {
  let miri_tc =
    env::var("MIRI_TOOLCHAIN").unwrap_or_else(|_| "nightly".to_owned());
  let tc_arg = format!("+{miri_tc}");

  run_cmd(
    repo_root,
    "cargo",
    &[
      &tc_arg,
      "miri",
      "test",
      "-p",
      "lio-core",
      "--lib",
      "--test",
      "checked_unwind",
      "--test",
      "no_global_alloc",
      "--test",
      "bug_proptests",
    ],
    &[
      ("PROPTEST_CASES", "8"),
      ("MIRIFLAGS", "-Zmiri-disable-isolation -Zmiri-strict-provenance"),
      ("RUSTFLAGS", ""),
    ],
  )?;

  run_cmd(
    repo_root,
    "cargo",
    &[
      &tc_arg,
      "miri",
      "test",
      "-p",
      "lio-core",
      "--lib",
      "--test",
      "checked_unwind",
      "--test",
      "no_global_alloc",
    ],
    &[
      ("PROPTEST_CASES", "8"),
      (
        "MIRIFLAGS",
        "-Zmiri-disable-isolation -Zmiri-strict-provenance -Zmiri-tree-borrows",
      ),
      ("RUSTFLAGS", ""),
    ],
  )?;

  Ok(
    "Miri passed (stacked borrows + tree borrows + strict provenance + leak check)"
      .to_owned(),
  )
}

fn run_benchmarks(
  repo_root: &Path,
  base_worktree: &Path,
  base_target_dir: &Path,
  rounds: usize,
  max_regression_pct: f64,
) -> Result<BenchSummary, String> {
  let eval_dir = repo_root.join("target/eval-core");
  fs::create_dir_all(&eval_dir)
    .map_err(|e| format!("failed to create {}: {e}", eval_dir.display()))?;

  if !supports_lio_core_feature(repo_root, "hotpath") {
    return Err(
      "candidate lio-core does not define the `hotpath` feature".to_owned(),
    );
  }

  let base_has_hotpath = supports_lio_core_feature(base_worktree, "hotpath");
  let cand_timing_bin = build_bench_binary(repo_root, None, "hotpath")?;
  let cand_alloc_bin = build_bench_binary(repo_root, None, "hotpath-alloc")?;

  let cand_timing_path = eval_dir.join("hotpath-candidate-timing.json");
  let cand_alloc_bytes_path =
    eval_dir.join("hotpath-candidate-alloc-bytes.json");
  let cand_alloc_count_path =
    eval_dir.join("hotpath-candidate-alloc-count.json");
  let cand_table_path = eval_dir.join("hotpath-candidate-table.txt");
  save_hotpath_table(&cand_alloc_bin, &cand_table_path)?;

  if !base_has_hotpath {
    eprintln!(
      "note: base does not support hotpath; recording candidate baseline only"
    );
    let timing = exec_hotpath(&cand_timing_bin, &cand_timing_path, None)?;
    let bytes =
      exec_hotpath(&cand_alloc_bin, &cand_alloc_bytes_path, Some("bytes"))?;
    let counts =
      exec_hotpath(&cand_alloc_bin, &cand_alloc_count_path, Some("count"))?;
    let bytes_map: BTreeMap<String, f64> = bytes
      .into_iter()
      .filter_map(|f| Some((f.name, f.total_bytes?)))
      .collect();
    let count_map: BTreeMap<String, f64> = counts
      .into_iter()
      .filter_map(|f| Some((f.name, f.total_count?)))
      .collect();
    let benchmarks = timing
      .into_iter()
      .filter(|f| f.name != "core_bench::main")
      .filter_map(|f| {
        let ns = f.avg_ns?;
        Some(BenchComparison {
          base_alloc_bytes: bytes_map.get(&f.name).copied(),
          candidate_alloc_bytes: bytes_map.get(&f.name).copied(),
          base_alloc_count: count_map.get(&f.name).copied(),
          candidate_alloc_count: count_map.get(&f.name).copied(),
          name: f.name,
          calls: f.calls,
          base_ns: ns,
          candidate_ns: ns,
          speedup_pct: 0.0,
          regressed: false,
          regression_reason: None,
        })
      })
      .collect();
    return Ok(BenchSummary {
      rounds: 1,
      baseline_only: true,
      geomean_speedup_pct: 0.0,
      alloc_improved: false,
      any_regression: false,
      benchmarks,
    });
  }

  let base_timing_bin =
    build_bench_binary(base_worktree, Some(base_target_dir), "hotpath")?;
  let base_alloc_bin =
    build_bench_binary(base_worktree, Some(base_target_dir), "hotpath-alloc")?;

  let base_timing_path = eval_dir.join("hotpath-base-timing.json");
  let base_alloc_bytes_path = eval_dir.join("hotpath-base-alloc-bytes.json");
  let base_alloc_count_path = eval_dir.join("hotpath-base-alloc-count.json");
  let base_table_path = eval_dir.join("hotpath-base-table.txt");
  save_hotpath_table(&base_alloc_bin, &base_table_path)?;

  let mut base_ns_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
  let mut cand_ns_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
  let mut calls_map: BTreeMap<String, u64> = BTreeMap::new();
  let mut order: Vec<String> = Vec::new();

  for round in 0..rounds {
    eprintln!("hotpath timing round {}/{rounds}...", round + 1);
    let (base_run, cand_run) = if round % 2 == 0 {
      (
        exec_hotpath(&base_timing_bin, &base_timing_path, None)?,
        exec_hotpath(&cand_timing_bin, &cand_timing_path, None)?,
      )
    } else {
      let c = exec_hotpath(&cand_timing_bin, &cand_timing_path, None)?;
      let b = exec_hotpath(&base_timing_bin, &base_timing_path, None)?;
      (b, c)
    };
    if order.is_empty() {
      order = base_run
        .iter()
        .filter(|f| f.name != "core_bench::main")
        .map(|f| f.name.clone())
        .collect();
    }
    for f in base_run {
      if let Some(ns) = f.avg_ns {
        base_ns_samples.entry(f.name).or_default().push(ns);
      }
    }
    for f in cand_run {
      calls_map.insert(f.name.clone(), f.calls);
      if let Some(ns) = f.avg_ns {
        cand_ns_samples.entry(f.name).or_default().push(ns);
      }
    }
  }

  eprintln!("hotpath alloc pass (bytes & count)...");
  let base_bytes: BTreeMap<String, f64> =
    exec_hotpath(&base_alloc_bin, &base_alloc_bytes_path, Some("bytes"))?
      .into_iter()
      .filter_map(|f| Some((f.name, f.total_bytes?)))
      .collect();
  let cand_bytes: BTreeMap<String, f64> =
    exec_hotpath(&cand_alloc_bin, &cand_alloc_bytes_path, Some("bytes"))?
      .into_iter()
      .filter_map(|f| Some((f.name, f.total_bytes?)))
      .collect();
  let base_counts: BTreeMap<String, f64> =
    exec_hotpath(&base_alloc_bin, &base_alloc_count_path, Some("count"))?
      .into_iter()
      .filter_map(|f| Some((f.name, f.total_count?)))
      .collect();
  let cand_counts: BTreeMap<String, f64> =
    exec_hotpath(&cand_alloc_bin, &cand_alloc_count_path, Some("count"))?
      .into_iter()
      .filter_map(|f| Some((f.name, f.total_count?)))
      .collect();

  let mut comparisons = Vec::new();
  let mut log_ratio_sum = 0.0f64;
  let mut alloc_improved = false;
  let mut any_regression = false;

  for name in order {
    let (Some(base_vals), Some(cand_vals)) =
      (base_ns_samples.get(&name), cand_ns_samples.get(&name))
    else {
      continue;
    };
    let base_ns = median(base_vals);
    let candidate_ns = median(cand_vals);
    if !base_ns.is_finite()
      || base_ns <= 0.0
      || !candidate_ns.is_finite()
      || candidate_ns <= 0.0
    {
      continue;
    }
    let speedup_pct = (base_ns - candidate_ns) / base_ns * 100.0;
    let base_b = base_bytes.get(&name).copied();
    let cand_b = cand_bytes.get(&name).copied();
    let base_c = base_counts.get(&name).copied();
    let cand_c = cand_counts.get(&name).copied();

    let mut reasons = Vec::new();
    if speedup_pct < -max_regression_pct {
      reasons.push(format!("avg {speedup_pct:+.1}%"));
    }
    if let (Some(bb), Some(cb)) = (base_b, cand_b) {
      if cb > bb * (1.0 + max_regression_pct / 100.0) && cb > bb + 1.0 {
        reasons.push(format!("bytes {bb:.0}->{cb:.0}"));
      } else if cb + 1.0 < bb {
        alloc_improved = true;
      }
    }
    if let (Some(bc), Some(cc)) = (base_c, cand_c) {
      if cc > bc + 0.5 {
        reasons.push(format!("allocs {bc:.0}->{cc:.0}"));
      } else if cc + 0.5 < bc {
        alloc_improved = true;
      }
    }
    let regressed = !reasons.is_empty();
    let regression_reason = regressed.then(|| reasons.join(", "));
    if regressed {
      any_regression = true;
    }
    log_ratio_sum += (base_ns / candidate_ns).ln();
    comparisons.push(BenchComparison {
      calls: calls_map.get(&name).copied().unwrap_or(0),
      name,
      base_ns,
      candidate_ns,
      speedup_pct,
      base_alloc_bytes: base_b,
      candidate_alloc_bytes: cand_b,
      base_alloc_count: base_c,
      candidate_alloc_count: cand_c,
      regressed,
      regression_reason,
    });
  }

  if comparisons.is_empty() {
    return Err(
      "no common hotpath functions found between base and candidate".to_owned(),
    );
  }

  let geomean_speedup_pct =
    (log_ratio_sum / comparisons.len() as f64).exp_m1() * 100.0;
  if !geomean_speedup_pct.is_finite() {
    return Err("non-finite geomean speedup".to_owned());
  }

  Ok(BenchSummary {
    rounds,
    baseline_only: false,
    geomean_speedup_pct,
    alloc_improved,
    any_regression,
    benchmarks: comparisons,
  })
}

fn supports_lio_core_feature(dir: &Path, feature: &str) -> bool {
  let Ok(toml) = fs::read_to_string(dir.join("lio-core/Cargo.toml")) else {
    return false;
  };
  let prefix = format!("{feature} =");
  let mut in_features = false;
  for line in toml.lines() {
    let trimmed = line.trim();
    if trimmed.starts_with('[') {
      in_features = trimmed == "[features]";
      continue;
    }
    if in_features && trimmed.starts_with(&prefix) {
      return true;
    }
  }
  false
}

fn build_bench_binary(
  dir: &Path,
  target_dir: Option<&Path>,
  feature: &str,
) -> Result<PathBuf, String> {
  let mut cmd = Command::new("cargo");
  cmd.current_dir(dir).env_remove("RUSTUP_TOOLCHAIN").args([
    "bench",
    "-p",
    "lio-core",
    "--bench",
    "core_bench",
    "--features",
    feature,
    "--no-run",
    "--message-format=json",
  ]);
  if let Some(td) = target_dir {
    cmd.env("CARGO_TARGET_DIR", td);
  }
  let output = cmd.output().map_err(|e| {
    format!("failed to build core_bench in {}: {e}", dir.display())
  })?;
  if !output.status.success() {
    return Err(format!(
      "cargo bench --no-run failed in {}:\n{}",
      dir.display(),
      String::from_utf8_lossy(&output.stderr)
    ));
  }
  let stdout = String::from_utf8_lossy(&output.stdout);
  for line in stdout.lines().rev() {
    if line.contains("\"core_bench\"")
      && line.contains("\"executable\":\"")
      && let Some(exe) = extract_json_string(line, "\"executable\":")
    {
      return Ok(PathBuf::from(exe));
    }
  }
  Err(format!("could not locate core_bench executable in {}", dir.display()))
}

fn save_hotpath_table(bin: &Path, output_path: &Path) -> Result<(), String> {
  let _ = fs::remove_file(output_path);
  let output = Command::new(bin)
    .env("HOTPATH_METRICS_SERVER_OFF", "1")
    .env("HOTPATH_OUTPUT_FORMAT", "table")
    .env("HOTPATH_OUTPUT_PATH", output_path)
    .env("NO_COLOR", "1")
    .output()
    .map_err(|e| format!("failed to execute {}: {e}", bin.display()))?;
  if !output.status.success() {
    return Err(format!(
      "benchmark {} (table) failed with {}: {}",
      bin.display(),
      output.status,
      String::from_utf8_lossy(&output.stderr)
    ));
  }
  Ok(())
}

fn exec_hotpath(
  bin: &Path,
  output_path: &Path,
  alloc_metric: Option<&str>,
) -> Result<Vec<HotpathFn>, String> {
  let _ = fs::remove_file(output_path);
  let mut cmd = Command::new(bin);
  cmd
    .env("HOTPATH_METRICS_SERVER_OFF", "1")
    .env("HOTPATH_OUTPUT_FORMAT", "json")
    .env("HOTPATH_OUTPUT_PATH", output_path);
  if let Some(metric) = alloc_metric {
    cmd.env("HOTPATH_ALLOC_METRIC", metric);
  }
  let output = cmd
    .output()
    .map_err(|e| format!("failed to execute {}: {e}", bin.display()))?;
  if !output.status.success() {
    return Err(format!(
      "benchmark {} failed with {}: {}",
      bin.display(),
      output.status,
      String::from_utf8_lossy(&output.stderr)
    ));
  }
  let raw = fs::read_to_string(output_path).map_err(|e| {
    format!("failed to read hotpath report {}: {e}", output_path.display())
  })?;
  let section_key = if alloc_metric.is_some() {
    "\"functions_alloc\""
  } else {
    "\"functions_timing\""
  };
  parse_hotpath_section(&raw, section_key, alloc_metric)
}

fn parse_hotpath_section(
  raw: &str,
  section_key: &str,
  alloc_metric: Option<&str>,
) -> Result<Vec<HotpathFn>, String> {
  let Some(sec_pos) = raw.find(section_key) else {
    return Err(format!("hotpath report missing {section_key}"));
  };
  let sec = &raw[sec_pos..];
  let Some(data_pos) = sec.find("\"data\"") else {
    return Err(format!("hotpath {section_key} missing \"data\""));
  };
  let after_data = &sec[data_pos..];
  let Some(arr_start) = after_data.find('[') else {
    return Err(format!("hotpath {section_key} malformed \"data\" array"));
  };
  let mut depth = 0usize;
  let mut arr_end = None;
  let mut in_str = false;
  let mut escape = false;
  for (i, ch) in after_data[arr_start..].char_indices() {
    if in_str {
      if escape {
        escape = false;
      } else if ch == '\\' {
        escape = true;
      } else if ch == '"' {
        in_str = false;
      }
      continue;
    }
    match ch {
      '"' => in_str = true,
      '[' => depth += 1,
      ']' => {
        depth -= 1;
        if depth == 0 {
          arr_end = Some(arr_start + i);
          break;
        }
      }
      _ => {}
    }
  }
  let Some(arr_end) = arr_end else {
    return Err(format!("hotpath {section_key} unterminated \"data\" array"));
  };
  let arr = &after_data[arr_start + 1..arr_end];

  let mut out = Vec::new();
  let mut obj_depth = 0usize;
  let mut obj_start = None;
  in_str = false;
  escape = false;
  for (i, ch) in arr.char_indices() {
    if in_str {
      if escape {
        escape = false;
      } else if ch == '\\' {
        escape = true;
      } else if ch == '"' {
        in_str = false;
      }
      continue;
    }
    match ch {
      '"' => in_str = true,
      '{' => {
        if obj_depth == 0 {
          obj_start = Some(i);
        }
        obj_depth += 1;
      }
      '}' => {
        obj_depth -= 1;
        if obj_depth == 0
          && let Some(start) = obj_start.take()
        {
          let obj = &arr[start..=i];
          let Some(name) = extract_json_string(obj, "\"name\":") else {
            continue;
          };
          let calls = extract_json_u64(obj, "\"calls\":").unwrap_or(0);
          let avg_str = extract_json_string(obj, "\"avg\":");
          let total_str = extract_json_string(obj, "\"total\":");
          let avg_ns = (alloc_metric.is_none())
            .then(|| avg_str.as_deref().and_then(parse_duration_ns))
            .flatten();
          let total_bytes = (alloc_metric == Some("bytes"))
            .then(|| total_str.as_deref().and_then(parse_bytes))
            .flatten();
          let total_count = (alloc_metric == Some("count"))
            .then(|| total_str.as_deref().and_then(parse_count))
            .flatten();
          out.push(HotpathFn { name, calls, avg_ns, total_bytes, total_count });
        }
      }
      _ => {}
    }
  }
  Ok(out)
}

fn parse_duration_ns(s: &str) -> Option<f64> {
  let trimmed = s.trim();
  if let Some(v) = trimmed.strip_suffix("ns") {
    v.trim().parse::<f64>().ok()
  } else if let Some(v) =
    trimmed.strip_suffix("µs").or_else(|| trimmed.strip_suffix("us"))
  {
    Some(v.trim().parse::<f64>().ok()? * 1_000.0)
  } else if let Some(v) = trimmed.strip_suffix("ms") {
    Some(v.trim().parse::<f64>().ok()? * 1_000_000.0)
  } else if let Some(v) = trimmed.strip_suffix('s') {
    Some(v.trim().parse::<f64>().ok()? * 1_000_000_000.0)
  } else {
    None
  }
}

fn parse_bytes(s: &str) -> Option<f64> {
  let trimmed = s.trim();
  if let Some(v) = trimmed.strip_suffix("GB") {
    Some(v.trim().parse::<f64>().ok()? * 1024.0 * 1024.0 * 1024.0)
  } else if let Some(v) = trimmed.strip_suffix("MB") {
    Some(v.trim().parse::<f64>().ok()? * 1024.0 * 1024.0)
  } else if let Some(v) = trimmed.strip_suffix("KB") {
    Some(v.trim().parse::<f64>().ok()? * 1024.0)
  } else if let Some(v) = trimmed.strip_suffix('B') {
    v.trim().parse::<f64>().ok()
  } else {
    None
  }
}

fn parse_count(s: &str) -> Option<f64> {
  s.trim().replace(',', "").parse::<f64>().ok()
}

fn extract_json_u64(slice: &str, key: &str) -> Option<u64> {
  let pos = slice.find(key)?;
  let rest = slice[pos + key.len()..].trim_start();
  let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
  rest[..end].parse::<u64>().ok()
}

fn extract_json_string(line: &str, key: &str) -> Option<String> {
  let start = line.find(key)? + key.len();
  let rest = line[start..].trim_start();
  let after_quote = rest.strip_prefix('"')?;
  let end = after_quote.find('"')?;
  Some(after_quote[..end].replace("\\\\", "\\"))
}

fn median(values: &[f64]) -> f64 {
  let mut sorted = values.to_vec();
  sorted.sort_by(f64::total_cmp);
  let mid = sorted.len() / 2;
  if sorted.len() % 2 == 1 {
    sorted[mid]
  } else {
    f64::midpoint(sorted[mid - 1], sorted[mid])
  }
}

fn print_summary(
  verdict: &str,
  base_ref: &str,
  stages: &[StageResult],
  bench: Option<&BenchSummary>,
  report_path: &Path,
) {
  println!("\n================ lio-core eval summary ================");
  for s in stages {
    let status = if s.skipped {
      "SKIP"
    } else if s.passed {
      "PASS"
    } else {
      "FAIL"
    };
    println!(
      "  [{status:<4}] {:<18} {:>6.2}s  {}",
      s.name, s.duration_secs, s.detail
    );
  }
  if let Some(b) = bench {
    println!(
      "\nHotpath functions vs {base_ref} ({} rounds{}):",
      b.rounds,
      if b.baseline_only { ", baseline only" } else { "" }
    );
    println!(
      "  {:<50} {:>8} {:>10} {:>10} {:>8} {:>16}",
      "function", "calls", "base (ns)", "cand (ns)", "delta", "allocs / bytes"
    );
    for item in &b.benchmarks {
      let short = item.name.strip_prefix("lio_core::").unwrap_or(&item.name);
      let alloc_col =
        match (item.candidate_alloc_count, item.candidate_alloc_bytes) {
          (Some(c), Some(by)) => format!("{c:.0} / {by:.0}B"),
          (None, Some(by)) => format!("{by:.0}B"),
          _ => "n/a".to_owned(),
        };
      let flag = item
        .regression_reason
        .as_deref()
        .map_or_else(String::new, |r| format!(" REGRESSION ({r})"));
      println!(
        "  {:<50} {:>8} {:>10.1} {:>10.1} {:>+7.2}% {:>16}{flag}",
        short,
        item.calls,
        item.base_ns,
        item.candidate_ns,
        item.speedup_pct,
        alloc_col
      );
    }
    if !b.baseline_only {
      println!("  geomean speedup: {:+.2}%", b.geomean_speedup_pct);
      if b.alloc_improved {
        println!("  allocations:     improved");
      }
    }
    if let Some(dir) = report_path.parent()
      && let Ok(table) =
        fs::read_to_string(dir.join("hotpath-candidate-table.txt"))
    {
      println!(
        "\n--- raw hotpath output (candidate) ---\n{}",
        table.trim_end()
      );
    }
  }
  println!("\nVERDICT: {verdict}");
  println!("REPORT:  {}", report_path.display());
}

fn write_json_report(
  path: &Path,
  verdict: &str,
  base_ref: &str,
  base_sha: &str,
  head_sha: &str,
  stages: &[StageResult],
  bench: Option<&BenchSummary>,
) -> Result<(), String> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent)
      .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
  }
  let mut json = String::new();
  json.push_str("{\n");
  let _ = writeln!(json, "  \"verdict\": \"{}\",", json_escape(verdict));
  let _ = writeln!(json, "  \"base_ref\": \"{}\",", json_escape(base_ref));
  let _ = writeln!(json, "  \"base_sha\": \"{}\",", json_escape(base_sha));
  let _ = writeln!(json, "  \"head_sha\": \"{}\",", json_escape(head_sha));
  json.push_str("  \"stages\": [\n");
  for (i, s) in stages.iter().enumerate() {
    let comma = if i + 1 < stages.len() { "," } else { "" };
    let _ = writeln!(
      json,
      "    {{\"name\":\"{}\",\"passed\":{},\"skipped\":{},\"duration_secs\":{:.3},\"detail\":\"{}\"}}{comma}",
      json_escape(s.name),
      s.passed,
      s.skipped,
      s.duration_secs,
      json_escape(&s.detail)
    );
  }
  json.push_str("  ],\n");
  if let Some(b) = bench {
    json.push_str("  \"benchmarks\": {\n");
    let _ = writeln!(json, "    \"rounds\": {},", b.rounds);
    let _ = writeln!(json, "    \"baseline_only\": {},", b.baseline_only);
    let _ = writeln!(
      json,
      "    \"geomean_speedup_pct\": {:.3},",
      b.geomean_speedup_pct
    );
    let _ = writeln!(json, "    \"alloc_improved\": {},", b.alloc_improved);
    let _ = writeln!(json, "    \"any_regression\": {},", b.any_regression);
    json.push_str("    \"items\": [\n");
    for (i, item) in b.benchmarks.iter().enumerate() {
      let comma = if i + 1 < b.benchmarks.len() { "," } else { "" };
      let reason = item.regression_reason.as_deref().map_or_else(
        || "null".to_owned(),
        |r| format!("\"{}\"", json_escape(r)),
      );
      let _ = writeln!(
        json,
        "      {{\"name\":\"{}\",\"calls\":{},\"base_ns\":{:.3},\"candidate_ns\":{:.3},\"speedup_pct\":{:.3},\"base_alloc_bytes\":{},\"candidate_alloc_bytes\":{},\"base_alloc_count\":{},\"candidate_alloc_count\":{},\"regressed\":{},\"regression_reason\":{reason}}}{comma}",
        json_escape(&item.name),
        item.calls,
        item.base_ns,
        item.candidate_ns,
        item.speedup_pct,
        fmt_opt_f64(item.base_alloc_bytes),
        fmt_opt_f64(item.candidate_alloc_bytes),
        fmt_opt_f64(item.base_alloc_count),
        fmt_opt_f64(item.candidate_alloc_count),
        item.regressed
      );
    }
    json.push_str("    ]\n  }\n");
  } else {
    json.push_str("  \"benchmarks\": null\n");
  }
  json.push_str("}\n");
  fs::write(path, json)
    .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn fmt_opt_f64(v: Option<f64>) -> String {
  v.filter(|x| x.is_finite())
    .map_or_else(|| "null".to_owned(), |x| format!("{x:.3}"))
}

fn json_escape(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  for ch in s.chars() {
    match ch {
      '\\' => out.push_str("\\\\"),
      '"' => out.push_str("\\\""),
      '\n' => out.push_str("\\n"),
      '\r' => out.push_str("\\r"),
      '\t' => out.push_str("\\t"),
      c if c.is_control() => out.push(' '),
      c => out.push(c),
    }
  }
  out
}

fn git_repo_root() -> Result<PathBuf, String> {
  let out =
    cmd_stdout(Path::new("."), "git", &["rev-parse", "--show-toplevel"], &[])?;
  Ok(PathBuf::from(out.trim()))
}

fn resolve_base_ref(
  repo_root: &Path,
  explicit: Option<&str>,
) -> Result<String, String> {
  if let Some(r) = explicit {
    return Ok(r.to_owned());
  }
  for candidate in ["origin/main", "main"] {
    if git_ref_exists(repo_root, candidate) {
      return Ok(candidate.to_owned());
    }
  }
  Err(
    "could not resolve base ref (tried origin/main and main; pass --base)"
      .to_owned(),
  )
}

fn git_ref_exists(repo_root: &Path, git_ref: &str) -> bool {
  Command::new("git")
    .current_dir(repo_root)
    .args(["rev-parse", "--verify", "--quiet", git_ref])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .is_ok_and(|s| s.success())
}

fn git_is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str) -> bool {
  Command::new("git")
    .current_dir(repo_root)
    .args(["merge-base", "--is-ancestor", ancestor, descendant])
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .is_ok_and(|s| s.success())
}

fn git_rev_parse(repo_root: &Path, git_ref: &str) -> Result<String, String> {
  let out = cmd_stdout(repo_root, "git", &["rev-parse", git_ref], &[])?;
  Ok(out.trim().to_owned())
}

fn short_sha(sha: &str) -> &str {
  sha.get(..10).unwrap_or(sha)
}

fn cmd_stdout(
  cwd: &Path,
  program: &str,
  args: &[&str],
  envs: &[(&str, &str)],
) -> Result<String, String> {
  let output = Command::new(program)
    .current_dir(cwd)
    .args(args)
    .env_remove("RUSTUP_TOOLCHAIN")
    .envs(envs.iter().copied())
    .output()
    .map_err(|e| format!("failed to spawn {program}: {e}"))?;
  if !output.status.success() {
    return Err(format!(
      "{program} {} failed ({}): {}",
      args.join(" "),
      output.status,
      String::from_utf8_lossy(&output.stderr).trim()
    ));
  }
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_cmd(
  cwd: &Path,
  program: &str,
  args: &[&str],
  envs: &[(&str, &str)],
) -> Result<(), String> {
  eprintln!("$ {program} {}", args.join(" "));
  let status = Command::new(program)
    .current_dir(cwd)
    .args(args)
    .env_remove("RUSTUP_TOOLCHAIN")
    .envs(envs.iter().copied())
    .status()
    .map_err(|e| format!("failed to spawn {program}: {e}"))?;
  if status.success() {
    Ok(())
  } else {
    Err(format!("{program} {} exited with {status}", args.join(" ")))
  }
}
