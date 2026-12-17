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

struct Config {
  base_ref: Option<String>,
  bench_runs: usize,
  max_regression_pct: f64,
  min_speedup_pct: f64,
  json_path: Option<PathBuf>,
  skip_bench: bool,
  skip_kani: bool,
  skip_miri: bool,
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
      skip_miri: false,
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

struct BenchComparison {
  name: String,
  base_ns: f64,
  candidate_ns: f64,
  speedup_pct: f64,
  regressed: bool,
}

struct BenchSummary {
  rounds: usize,
  geomean_speedup_pct: f64,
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

  let tests =
    run_stage("tests_and_purity", false, || run_tests_and_purity(&repo_root));
  if !tests.passed {
    all_gates_passed = false;
  }
  stages.push(tests);

  let memory = if cfg.skip_miri {
    StageResult {
      name: "memory_safety",
      passed: true,
      skipped: true,
      duration_secs: 0.0,
      detail: "skipped (--skip-miri)".to_owned(),
    }
  } else {
    run_stage("memory_safety", false, || run_memory_safety(&repo_root))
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
        let detail = format!(
          "geomean {:+.2}% over {} rounds (any_regression={})",
          summary.geomean_speedup_pct, summary.rounds, summary.any_regression
        );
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
    if bench.any_regression {
      ("FAIL_REGRESSION", EvalExit::Failed)
    } else if bench.geomean_speedup_pct >= cfg.min_speedup_pct {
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
      "--skip-miri" => cfg.skip_miri = true,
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
  2. Formal       Verus (0 errors, verified >= base) + Kani function contracts
  3. Tests        fmt, asserts, purity, rustdoc, debug+release+doc+wasm tests
  4. Memory       Miri (Stacked Borrows + Tree Borrows + strict provenance + leaks)
  5. Benchmarks   Interleaved release core_bench vs base (median + geomean)

Exit codes:
  0  PASS_FASTER (all gates passed and faster than base; or --skip-bench passed)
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
  --skip-miri               Skip Miri stage"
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
  let base_bin = build_bench_binary(base_worktree, Some(base_target_dir))?;
  let cand_bin = build_bench_binary(repo_root, None)?;

  let mut base_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
  let mut cand_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
  let mut order: Vec<String> = Vec::new();

  for round in 0..rounds {
    eprintln!("benchmark round {}/{rounds}...", round + 1);
    let (base_run, cand_run) = if round % 2 == 0 {
      (exec_bench_binary(&base_bin)?, exec_bench_binary(&cand_bin)?)
    } else {
      let c = exec_bench_binary(&cand_bin)?;
      let b = exec_bench_binary(&base_bin)?;
      (b, c)
    };
    if order.is_empty() {
      order = base_run.iter().map(|(k, _)| k.clone()).collect();
    }
    for (name, ns) in base_run {
      base_samples.entry(name).or_default().push(ns);
    }
    for (name, ns) in cand_run {
      cand_samples.entry(name).or_default().push(ns);
    }
  }

  let mut comparisons = Vec::new();
  let mut log_ratio_sum = 0.0f64;
  let mut any_regression = false;

  for name in order {
    let base_vals = base_samples
      .get(&name)
      .ok_or_else(|| format!("missing base samples for {name}"))?;
    let cand_vals = cand_samples
      .get(&name)
      .ok_or_else(|| format!("missing candidate samples for {name}"))?;
    let base_ns = median(base_vals);
    let candidate_ns = median(cand_vals);
    if !base_ns.is_finite()
      || base_ns <= 0.0
      || !candidate_ns.is_finite()
      || candidate_ns <= 0.0
    {
      return Err(format!(
        "invalid non-positive/non-finite benchmark timing for {name}: base={base_ns}, candidate={candidate_ns}"
      ));
    }
    let ratio = base_ns / candidate_ns;
    let speedup_pct = (base_ns - candidate_ns) / base_ns * 100.0;
    if !ratio.is_finite() || !speedup_pct.is_finite() {
      return Err(format!("non-finite speedup ratio for {name}"));
    }
    let regressed = speedup_pct < -max_regression_pct;
    if regressed {
      any_regression = true;
    }
    log_ratio_sum += ratio.ln();
    comparisons.push(BenchComparison {
      name,
      base_ns,
      candidate_ns,
      speedup_pct,
      regressed,
    });
  }

  if comparisons.is_empty() {
    return Err("no benchmark results parsed".to_owned());
  }

  let geomean_ratio = (log_ratio_sum / comparisons.len() as f64).exp();
  let geomean_speedup_pct = (geomean_ratio - 1.0) * 100.0;
  if !geomean_speedup_pct.is_finite() {
    return Err("non-finite geomean speedup".to_owned());
  }

  Ok(BenchSummary {
    rounds,
    geomean_speedup_pct,
    any_regression,
    benchmarks: comparisons,
  })
}

fn build_bench_binary(
  dir: &Path,
  target_dir: Option<&Path>,
) -> Result<PathBuf, String> {
  let mut cmd = Command::new("cargo");
  cmd.current_dir(dir).env_remove("RUSTUP_TOOLCHAIN").args([
    "bench",
    "-p",
    "lio-core",
    "--bench",
    "core_bench",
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
      && let Some(exe) = extract_json_string(line, "\"executable\":\"")
    {
      return Ok(PathBuf::from(exe));
    }
  }
  Err(format!("could not locate core_bench executable in {}", dir.display()))
}

fn exec_bench_binary(bin: &Path) -> Result<Vec<(String, f64)>, String> {
  let output = Command::new(bin)
    .arg("--json")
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
  let stdout = String::from_utf8_lossy(&output.stdout);
  parse_bench_output(&stdout)
}

fn parse_bench_output(stdout: &str) -> Result<Vec<(String, f64)>, String> {
  for line in stdout.lines() {
    let trimmed = line.trim();
    if trimmed.starts_with("{\"benchmarks\":[") {
      return parse_bench_json_line(trimmed);
    }
  }
  let mut out = Vec::new();
  for line in stdout.lines() {
    let mut parts = line.split_whitespace();
    let Some(name) = parts.next() else { continue };
    let Some(val_str) = parts.next() else { continue };
    let Some(unit) = parts.next() else { continue };
    if unit == "ns/iter"
      && let Ok(ns) = val_str.parse::<f64>()
    {
      out.push((name.to_owned(), ns));
    }
  }
  if out.is_empty() {
    return Err(format!("could not parse core_bench output:\n{stdout}"));
  }
  Ok(out)
}

fn parse_bench_json_line(line: &str) -> Result<Vec<(String, f64)>, String> {
  let mut out = Vec::new();
  let mut rest = line;
  while let Some(name_pos) = rest.find("\"name\":\"") {
    let after_name = &rest[name_pos + 8..];
    let Some(name_end) = after_name.find('"') else {
      return Err("malformed benchmark JSON (name)".to_owned());
    };
    let name = after_name[..name_end].to_owned();
    let after_key = &after_name[name_end + 1..];
    let Some(ns_pos) = after_key.find("\"ns_per_iter\":") else {
      return Err(format!("malformed benchmark JSON (ns_per_iter for {name})"));
    };
    let num_slice = &after_key[ns_pos + 14..];
    let num_end = num_slice
      .find(|c: char| {
        !c.is_ascii_digit()
          && c != '.'
          && c != 'e'
          && c != 'E'
          && c != '+'
          && c != '-'
      })
      .unwrap_or(num_slice.len());
    let ns: f64 = num_slice[..num_end]
      .parse()
      .map_err(|_| format!("invalid ns_per_iter for {name}"))?;
    out.push((name, ns));
    rest = &num_slice[num_end..];
  }
  if out.is_empty() {
    return Err("empty benchmark JSON".to_owned());
  }
  Ok(out)
}

fn extract_json_string(line: &str, key: &str) -> Option<String> {
  let start = line.find(key)? + key.len();
  let rest = &line[start..];
  let end = rest.find('"')?;
  Some(rest[..end].replace("\\\\", "\\"))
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
      "\nBenchmarks vs {base_ref} (median of {} interleaved rounds):",
      b.rounds
    );
    println!(
      "  {:<32} {:>12} {:>12} {:>10}",
      "benchmark", "base (ns)", "cand (ns)", "delta"
    );
    for item in &b.benchmarks {
      let flag = if item.regressed { " REGRESSION" } else { "" };
      println!(
        "  {:<32} {:>12.1} {:>12.1} {:>+9.2}%{flag}",
        item.name, item.base_ns, item.candidate_ns, item.speedup_pct
      );
    }
    println!("  geomean speedup: {:+.2}%", b.geomean_speedup_pct);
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
    let _ = writeln!(
      json,
      "    \"geomean_speedup_pct\": {:.3},",
      b.geomean_speedup_pct
    );
    let _ = writeln!(json, "    \"any_regression\": {},", b.any_regression);
    json.push_str("    \"items\": [\n");
    for (i, item) in b.benchmarks.iter().enumerate() {
      let comma = if i + 1 < b.benchmarks.len() { "," } else { "" };
      let _ = writeln!(
        json,
        "      {{\"name\":\"{}\",\"base_ns\":{:.3},\"candidate_ns\":{:.3},\"speedup_pct\":{:.3},\"regressed\":{}}}{comma}",
        json_escape(&item.name),
        item.base_ns,
        item.candidate_ns,
        item.speedup_pct,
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
