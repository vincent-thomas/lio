#![allow(clippy::print_stderr)]

mod eval_core;

use std::env;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
  let mut args = env::args().skip(1);
  let Some(cmd) = args.next() else {
    print_usage();
    return ExitCode::SUCCESS;
  };
  let rest: Vec<String> = args.collect();

  if cmd == "eval-core" {
    return match eval_core::run(&rest) {
      Ok(eval_core::EvalExit::Faster) => ExitCode::SUCCESS,
      Ok(eval_core::EvalExit::NotFaster) => ExitCode::from(2),
      Ok(eval_core::EvalExit::Failed) => ExitCode::FAILURE,
      Err(err) => {
        eprintln!("error: {err}");
        ExitCode::FAILURE
      }
    };
  }

  let result = match cmd.as_str() {
    "static" => run_static(),
    "core" => run_core(),
    "os" => run_os(),
    "workspace" => run_workspace(),
    "ffi" => run_ffi(),
    "wasi" => {
      ensure_wasmtime().and_then(|()| run_script("scripts/test-wasi.sh", &rest))
    }
    "test" => run_test(),
    "ci" => run_static()
      .and_then(|()| run_core())
      .and_then(|()| run_os())
      .and_then(|()| run_lio()),
    "miri" => {
      ensure_miri().and_then(|()| run_script("scripts/test-miri.sh", &rest))
    }
    "mutants" => ensure_cargo_tool("mutants", "cargo-mutants")
      .and_then(|()| run_script("scripts/mutants.sh", &rest)),
    "gate-guard" => run_script("scripts/check-pr-gate.sh", &rest),
    "sanitizers" => run_sanitizers(),
    "semver" => run_semver(),
    "verify" => run_verify(&rest),
    "-h" | "--help" | "help" => {
      print_usage();
      Ok(())
    }
    other => Err(format!("unknown subcommand: {other}")),
  };

  match result {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      eprintln!("error: {err}");
      ExitCode::FAILURE
    }
  }
}

fn print_usage() {
  eprintln!(
    "\
Usage: cargo xtask <command>

Commands:
  static     rustfmt, assert rules, and cargo-deny
  core       lio-core purity, rustdoc, and tests
  os         OS-coupled crates check, clippy, and tests
  workspace  Linux full-workspace check, clean-rebuild, clippy, doc, and extra crate tests
  ffi        build C ABI, verify lio.h, and run C/C++ FFI tests
  wasi       wasm32-wasip3 tests and examples under wasmtime
  test       full core and workspace test suites
  ci         local CI loop (static + core + os)
  miri       core bookkeeping tests under Miri
  mutants    cargo-mutants (pass --diff for PR diff)
  gate-guard verify PR diff does not weaken tests/oracle or touch unsafe
  sanitizers run ASan/LSan and TSan on real-OS backends and FFI (Linux nightly)
  semver     run cargo-semver-checks on public crates
  verify     run Verus and Kani formal verification (optional: -p <pkg>...)
  eval-core  full lio-core autonomous eval (API, Verus, Kani, tests, Miri, bench vs base)"
  );
}

fn run_static() -> Result<(), String> {
  run("cargo", &["fmt", "--check"], &[])?;
  run_script("scripts/check-asserts.sh", &[])?;
  ensure_cargo_tool("deny", "cargo-deny")?;
  run("cargo", &["deny", "check", "licenses", "bans", "sources"], &[])
}

fn run_core() -> Result<(), String> {
  let env = [("RUSTFLAGS", "-Dwarnings"), ("RUSTDOCFLAGS", "-Dwarnings")];
  run_script("scripts/check-core.sh", &[])?;
  run(
    "cargo",
    &["check", "-p", "lio-core", "--target", "wasm32-wasip3"],
    &env,
  )?;
  run("cargo", &["doc", "--no-deps", "-p", "lio-core"], &env)?;
  run("cargo", &["test", "-p", "lio-core", "--all-targets"], &env)?;
  run("cargo", &["test", "--doc", "-p", "lio-core"], &env)
}

fn run_os() -> Result<(), String> {
  let env = [("RUSTFLAGS", "-Dwarnings")];
  let mut check_args = vec!["check", "-p", "lio-backends"];
  let mut clippy_args = vec!["clippy", "-p", "lio-backends"];
  if cfg!(target_os = "linux") {
    check_args.extend(["-p", "lio-uring"]);
    clippy_args.extend(["-p", "lio-uring"]);
  }
  check_args.extend(["--all-targets", "--all-features"]);
  clippy_args.extend(["--all-targets", "--all-features"]);

  run("cargo", &check_args, &env)?;
  run("cargo", &clippy_args, &env)?;
  run("cargo", &["test", "-p", "lio-backends", "--all-targets"], &env)?;
  run("cargo", &["test", "--doc", "-p", "lio-backends", "--all-features"], &env)
}

fn run_lio() -> Result<(), String> {
  let env = [("RUSTFLAGS", "-Dwarnings")];
  run(
    "cargo",
    &["check", "-p", "lio", "--all-targets", "--all-features"],
    &env,
  )?;
  run(
    "cargo",
    &["clippy", "-p", "lio", "--all-targets", "--all-features"],
    &env,
  )?;
  run("cargo", &["test", "-p", "lio"], &env)?;
  run("cargo", &["test", "--doc", "-p", "lio", "--all-features"], &env)
}

fn run_workspace() -> Result<(), String> {
  let env = [("RUSTFLAGS", "-Dwarnings"), ("RUSTDOCFLAGS", "-Dwarnings")];
  run(
    "cargo",
    &["check", "--workspace", "--all-targets", "--all-features"],
    &env,
  )?;
  run("bash", &["scripts/check-clean.sh"], &env)?;
  run(
    "cargo",
    &["clippy", "--workspace", "--all-targets", "--all-features"],
    &env,
  )?;
  run(
    "cargo",
    &[
      "doc",
      "--no-deps",
      "--workspace",
      "--exclude",
      "lio-wasi-example",
      "--all-features",
    ],
    &env,
  )?;
  run(
    "cargo",
    &["test", "-p", "lio", "-p", "lio-tls", "-p", "lio-dns", "--all-targets"],
    &env,
  )?;
  run(
    "cargo",
    &[
      "test",
      "--doc",
      "-p",
      "lio",
      "-p",
      "lio-test",
      "-p",
      "lio-tls",
      "-p",
      "lio-dns",
      "--all-features",
    ],
    &env,
  )
}

fn run_ffi() -> Result<(), String> {
  run(
    "cargo",
    &[
      "rustc",
      "-p",
      "lio",
      "--crate-type",
      "dylib,staticlib",
      "--features",
      "unstable_ffi",
      "--release",
    ],
    &[],
  )?;
  run("git", &["diff", "--exit-code", "lio/include/lio.h"], &[])?;
  run(
    "cargo",
    &[
      "test",
      "-p",
      "lio",
      "--features",
      "unstable_ffi",
      "--release",
      "--test",
      "ffi",
    ],
    &[],
  )
}

fn run_test() -> Result<(), String> {
  let env = [("RUSTFLAGS", "-Dwarnings")];
  run("cargo", &["test", "-p", "lio-core", "--all-targets"], &env)?;
  run("cargo", &["test", "--doc", "-p", "lio-core"], &env)?;
  run(
    "cargo",
    &[
      "test",
      "-p",
      "lio-backends",
      "-p",
      "lio",
      "-p",
      "lio-tls",
      "-p",
      "lio-dns",
      "--all-targets",
    ],
    &env,
  )?;
  run(
    "cargo",
    &[
      "test",
      "--doc",
      "-p",
      "lio-backends",
      "-p",
      "lio",
      "-p",
      "lio-test",
      "-p",
      "lio-tls",
      "-p",
      "lio-dns",
      "--all-features",
    ],
    &env,
  )
}

fn run_sanitizers() -> Result<(), String> {
  if !cfg!(target_os = "linux") {
    return Err("sanitizers xtask is only supported on Linux".to_owned());
  }
  let target = if cfg!(target_arch = "aarch64") {
    "aarch64-unknown-linux-gnu"
  } else {
    "x86_64-unknown-linux-gnu"
  };
  let asan_env =
    [("RUSTFLAGS", "-Zsanitizer=address"), ("ASAN_OPTIONS", "detect_leaks=1")];
  run(
    "cargo",
    &[
      "+nightly",
      "test",
      "-Zbuild-std",
      "--target",
      target,
      "-p",
      "lio-backends",
      "-p",
      "lio-uring",
      "--all-targets",
    ],
    &asan_env,
  )?;
  run(
    "cargo",
    &[
      "+nightly",
      "test",
      "-Zbuild-std",
      "--target",
      target,
      "-p",
      "lio",
      "--features",
      "unstable_ffi",
      "--lib",
      "ffi::",
    ],
    &asan_env,
  )?;
  let tsan_env = [("RUSTFLAGS", "-Zsanitizer=thread")];
  run(
    "cargo",
    &[
      "+nightly",
      "test",
      "-Zbuild-std",
      "--target",
      target,
      "-p",
      "lio",
      "--test",
      "callbacks",
    ],
    &tsan_env,
  )
}

fn run_semver() -> Result<(), String> {
  ensure_cargo_tool("semver-checks", "cargo-semver-checks")?;
  let base = env::var("GITHUB_BASE_REF")
    .map_or_else(|_| "origin/main".to_owned(), |r| format!("origin/{r}"));
  run(
    "cargo",
    &[
      "semver-checks",
      "check-release",
      "--baseline-rev",
      &base,
      "-p",
      "lio-backends",
      "-p",
      "lio",
    ],
    &[],
  )
}

fn has_tool(program: &str) -> bool {
  Command::new(program)
    .arg("--version")
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .is_ok_and(|s| s.success())
}

pub(crate) fn ensure_cargo_tool(
  subcmd: &str,
  crate_name: &str,
) -> Result<(), String> {
  let ok = Command::new("cargo")
    .args([subcmd, "--version"])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .is_ok_and(|s| s.success());
  if ok {
    return Ok(());
  }
  if has_tool("cargo-binstall") {
    run("cargo", &["binstall", "-y", crate_name], &[])
  } else {
    run("cargo", &["install", "--locked", crate_name], &[])
  }
}

fn ensure_wasmtime() -> Result<(), String> {
  if has_tool("wasmtime") {
    return Ok(());
  }
  run("bash", &["-c", "curl https://wasmtime.dev/install.sh -sSf | bash"], &[])
}

fn ensure_miri() -> Result<(), String> {
  let ok = Command::new("cargo")
    .args(["+nightly", "miri", "--version"])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .status()
    .is_ok_and(|s| s.success());
  if ok {
    return Ok(());
  }
  run(
    "rustup",
    &[
      "toolchain",
      "install",
      "nightly",
      "--profile",
      "minimal",
      "--component",
      "miri,rust-src",
    ],
    &[],
  )
}

fn run_script(script: &str, args: &[String]) -> Result<(), String> {
  let mut full_args = Vec::with_capacity(1 + args.len());
  full_args.push(script);
  full_args.extend(args.iter().map(String::as_str));
  run("bash", &full_args, &[])
}

fn run_verify(args: &[String]) -> Result<(), String> {
  let mut pkgs = Vec::new();
  let mut run_verus = true;
  let mut run_kani = true;
  let mut iter = args.iter();
  while let Some(arg) = iter.next() {
    match arg.as_str() {
      "-p" | "--package" => {
        let Some(pkg) = iter.next() else {
          return Err(format!("missing package name after {arg}"));
        };
        pkgs.push(pkg.clone());
      }
      s if s.starts_with("-p=") => pkgs.push(s[3..].to_owned()),
      s if s.starts_with("--package=") => pkgs.push(s[10..].to_owned()),
      "--verus-only" => run_kani = false,
      "--kani-only" => run_verus = false,
      other => return Err(format!("unknown argument for verify: {other}")),
    }
  }

  if run_verus {
    let verus_args: Vec<String> =
      pkgs.iter().flat_map(|p| ["-p".to_owned(), p.clone()]).collect();
    run_script("scripts/verify-verus.sh", &verus_args)?;
  }

  if run_kani {
    let kani_pkgs: Vec<&str> = if pkgs.is_empty() {
      vec!["lio-core", "lio-dns"]
    } else {
      pkgs.iter().map(String::as_str).collect()
    };
    for pkg in kani_pkgs {
      run(
        "cargo",
        &[
          "kani",
          "-Z",
          "function-contracts",
          "-p",
          pkg,
          "-j",
          "--output-format",
          "terse",
        ],
        &[],
      )?;
    }
  }
  Ok(())
}

fn run(
  program: &str,
  args: &[&str],
  envs: &[(&str, &str)],
) -> Result<(), String> {
  eprintln!("$ {program} {}", args.join(" "));
  let status = Command::new(program)
    .args(args)
    .env_remove("RUSTUP_TOOLCHAIN")
    .envs(envs.iter().copied())
    .status()
    .map_err(|e| format!("failed to spawn {program}: {e}"))?;
  if status.success() {
    Ok(())
  } else {
    Err(format!("{program} exited with {status}"))
  }
}
