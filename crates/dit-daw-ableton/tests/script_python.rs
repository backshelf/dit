//! Runs the Live script's Python tests (`script/tests`, no Live needed) with `python -m unittest`, so `cargo test`
//! covers the script's wire. A machine without a working Python 3 interpreter skips them and says so.

use std::path::Path;
use std::process::Command;

const CANDIDATES: &[(&str, &[&str])] = &[("python3", &[]), ("python", &[]), ("py", &["-3"])];

fn is_python3_version(output: &str) -> bool {
    output.trim_start().starts_with("Python 3.")
}

fn find_python3() -> Option<(&'static str, &'static [&'static str])> {
    for &(program, prefix) in CANDIDATES {
        let Ok(output) = Command::new(program).args(prefix).arg("--version").output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_python3_version(&stdout) || is_python3_version(&stderr) {
            return Some((program, prefix));
        }
    }
    None
}

#[test]
fn the_script_protocol_python_tests_pass() {
    let Some((program, prefix)) = find_python3() else {
        eprintln!("skipped: Python 3 is not available (probed python3, python, py -3)");
        return;
    };
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("script/tests");
    let output = Command::new(program)
        .args(prefix)
        .args(["-m", "unittest", "discover", "-s"])
        .arg(&tests)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn detects_python3_version_output_and_rejects_store_stub_or_python2() {
    assert!(is_python3_version("Python 3.12.1\n"));
    assert!(is_python3_version("Python 3.11.9\r\n"));
    assert!(!is_python3_version("Python 2.7.18\n"));
    assert!(!is_python3_version(
        "Python was not found; run without arguments to install from the Microsoft Store"
    ));
    assert!(!is_python3_version(""));
}
