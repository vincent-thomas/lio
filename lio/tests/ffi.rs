#![allow(clippy::print_stdout, clippy::print_stderr, clippy::exit)]
//! Integration tests for the lio FFI (C API).
//!
//! These tests compile the C test programs in tests/ffi/ with both C and C++
//! compilers to verify the header works with both languages.

#![cfg(all(unix, feature = "unstable_ffi"))]

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Once;

static BUILD_STATICLIB: Once = Once::new();

/// Ensure the static library is built before running FFI tests.
fn ensure_staticlib_built() {
  BUILD_STATICLIB.call_once(|| {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let workspace_dir =
      PathBuf::from(&manifest_dir).parent().unwrap().to_path_buf();
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let status = Command::new(cargo)
      .args([
        "rustc",
        "-p",
        "lio",
        "--crate-type",
        "dylib,staticlib",
        "--features",
        "unstable_ffi",
        "--release",
      ])
      .current_dir(&workspace_dir)
      .status()
      .expect("Failed to run cargo rustc for the C library");
    assert!(status.success(), "Failed to build staticlib");
  });
}

fn get_lib_dir() -> PathBuf {
  let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
  let target_dir =
    PathBuf::from(&manifest_dir).parent().unwrap().join("target");

  // Prefer release since the C library build uses --release
  if target_dir.join("release").join("liblio.a").exists() {
    target_dir.join("release")
  } else if target_dir.join("debug").join("liblio.a").exists() {
    target_dir.join("debug")
  } else {
    target_dir.join("release")
  }
}

fn get_include_dir() -> PathBuf {
  let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
  PathBuf::from(&manifest_dir).join("include")
}

fn get_ffi_test_dir() -> PathBuf {
  let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
  PathBuf::from(&manifest_dir).join("tests").join("ffi")
}

fn get_c_compiler() -> &'static str {
  if Command::new("clang").arg("--version").output().is_ok() {
    "clang"
  } else {
    "gcc"
  }
}

fn get_cpp_compiler() -> &'static str {
  // conda g++ from mise.toml ships libstdc++. conda clang 18 has no
  // clang++, and a system clang++ does not search that library.
  // macOS keeps the platform clang++.
  #[cfg(target_os = "linux")]
  if Command::new("g++").arg("--version").output().is_ok() {
    return "g++";
  }
  if Command::new("clang++").arg("--version").output().is_ok() {
    "clang++"
  } else {
    "g++"
  }
}

fn compile_test(source: &Path, output: &Path, compiler: &str) -> Output {
  ensure_staticlib_built();
  let lib_dir = get_lib_dir();
  let include_dir = get_include_dir();
  let ffi_test_dir = get_ffi_test_dir();

  #[cfg(target_os = "macos")]
  {
    let static_lib = lib_dir.join("liblio.a");
    Command::new(compiler)
      .arg(source)
      .arg("-o")
      .arg(output)
      .arg(format!("-I{}", include_dir.display()))
      .arg(format!("-I{}", ffi_test_dir.display()))
      .arg(&static_lib)
      .arg("-lpthread")
      .arg("-framework")
      .arg("CoreFoundation")
      .output()
      .expect("Failed to execute compiler")
  }

  #[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
  ))]
  {
    let static_lib = lib_dir.join("liblio.a");
    Command::new(compiler)
      .arg(source)
      .arg("-o")
      .arg(output)
      .arg(format!("-I{}", include_dir.display()))
      .arg(format!("-I{}", ffi_test_dir.display()))
      .arg(&static_lib)
      .arg("-lpthread")
      .arg("-lm")
      .output()
      .expect("Failed to execute compiler")
  }
}

fn run_test_binary(binary: &Path) -> Output {
  let lib_dir = get_lib_dir();
  let mut cmd = Command::new(binary);

  #[cfg(target_os = "macos")]
  cmd.env("DYLD_LIBRARY_PATH", &lib_dir);

  #[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
  ))]
  cmd.env("LD_LIBRARY_PATH", &lib_dir);

  cmd.output().expect("Failed to execute test binary")
}

fn run_c_test(test_name: &str) {
  run_test_with_compiler(test_name, get_c_compiler(), "C");
}

fn run_cpp_test(test_name: &str) {
  run_test_with_compiler(test_name, get_cpp_compiler(), "C++");
}

fn run_test_with_compiler(test_name: &str, compiler: &str, lang: &str) {
  let ffi_test_dir = get_ffi_test_dir();
  let source = ffi_test_dir.join(format!("{test_name}.c"));

  assert!(source.exists(), "Test source not found: {}", source.display());

  let temp_dir = env::temp_dir().join("lio_ffi_tests");
  std::fs::create_dir_all(&temp_dir).expect("Failed to create temp dir");

  let output_binary = temp_dir.join(format!("{test_name}_{lang}"));

  let compile_result = compile_test(&source, &output_binary, compiler);

  if !compile_result.status.success() {
    eprintln!("=== {lang} compilation failed for {test_name} ===");
    eprintln!("stdout: {}", String::from_utf8_lossy(&compile_result.stdout));
    eprintln!("stderr: {}", String::from_utf8_lossy(&compile_result.stderr));
    panic!("{lang} compilation failed for {test_name}");
  }

  let run_result = run_test_binary(&output_binary);
  let stdout = String::from_utf8_lossy(&run_result.stdout);
  let stderr = String::from_utf8_lossy(&run_result.stderr);

  if !stdout.is_empty() {
    println!("{stdout}");
  }

  if !run_result.status.success() {
    eprintln!("=== {lang} test failed: {test_name} ===");
    if !stderr.is_empty() {
      eprintln!("stderr: {stderr}");
    }
    panic!(
      "{} test {} failed with exit code: {:?}",
      lang,
      test_name,
      run_result.status.code()
    );
  }

  let _ = std::fs::remove_file(&output_binary);
}

macro_rules! ffi_test {
  ($name:ident, $c_fn:ident, $cpp_fn:ident) => {
    #[test]
    fn $c_fn() {
      run_c_test(stringify!($name));
    }

    #[test]
    fn $cpp_fn() {
      run_cpp_test(stringify!($name));
    }
  };
}

ffi_test!(test_sleep, test_sleep_c, test_sleep_cpp);
ffi_test!(test_send_recv, test_send_recv_c, test_send_recv_cpp);
ffi_test!(test_connect, test_connect_c, test_connect_cpp);
ffi_test!(test_openat, test_openat_c, test_openat_cpp);
