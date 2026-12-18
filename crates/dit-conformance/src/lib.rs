//! Black-box conformance runner for the dit HTTP hub protocol.
//!
//! Usage:
//! ```text
//! dit-conformance <hub-url> --token-file <path>
//! ```

pub mod client;
pub mod pack;
pub mod suite;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Parser;

pub use suite::{CaseResult, SuiteConfig, SuiteReport, run_suite};

/// Black-box conformance test runner for the dit HTTP hub protocol.
#[derive(Debug, Parser)]
#[command(name = "dit-conformance", version, about)]
pub struct Cli {
    /// Base URL (origin) of the target hub, e.g. `http://127.0.0.1:18088` or `https://hub.example.com`.
    pub hub_url: String,

    /// Path to a file containing the Bearer authentication token.
    #[arg(long = "token-file", value_name = "PATH")]
    pub token_file: PathBuf,

    /// API base prefix on the hub (default `/api/dit/v1`).
    #[arg(long = "api-prefix", default_value = "/api/dit/v1")]
    pub api_prefix: String,

    /// Existing hub project ID to create the conformance repository in (optional).
    #[arg(long = "project-id")]
    pub project_id: Option<i64>,

    /// Existing hub repository ID to run conformance checks against directly (skips project/repo creation).
    #[arg(long = "repo-id")]
    pub repo_id: Option<i64>,

    /// Explicit machine ID to send in `X-Machine-Id` (defaults to a fresh random 32-hex ID).
    #[arg(long = "machine-id")]
    pub machine_id: Option<String>,

    /// Explicit machine name to send in `X-Device-Name` and save/commit metadata.
    #[arg(long = "machine-name")]
    pub machine_name: Option<String>,

    /// Stop executing cases after the first failure.
    #[arg(long = "fail-fast")]
    pub fail_fast: bool,

    /// Emit the conformance report as JSON on stdout.
    #[arg(long = "json")]
    pub json: bool,
}

/// Reads and validates a Bearer token from `path`.
pub fn read_token_file(path: &Path) -> Result<String, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("could not read token file `{}`: {err}", path.display()))?;
    let token = raw.trim().to_string();
    if token.is_empty() {
        return Err(format!("token file `{}` is empty", path.display()));
    }
    Ok(token)
}

/// Runs the CLI from parsed arguments, writing output to `out` and `err_out`,
/// returning the process exit code (`0` when all cases pass, `1` otherwise).
pub fn execute(cli: Cli, out: &mut dyn Write, err_out: &mut dyn Write) -> i32 {
    let token = match read_token_file(&cli.token_file) {
        Ok(token) => token,
        Err(message) => {
            let _ = writeln!(err_out, "error: {message}");
            return 2;
        }
    };

    let config = SuiteConfig {
        hub_url: cli.hub_url,
        api_prefix: cli.api_prefix,
        token,
        project_id: cli.project_id,
        repo_id: cli.repo_id,
        machine_id: cli.machine_id,
        machine_name: cli.machine_name,
        fail_fast: cli.fail_fast,
    };

    let report = match run_suite(&config) {
        Ok(report) => report,
        Err(message) => {
            let _ = writeln!(err_out, "error: {message}");
            return 2;
        }
    };

    if cli.json {
        let json = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());
        let _ = writeln!(out, "{json}");
    } else {
        write_human_report(&report, out);
    }

    if report.all_passed() { 0 } else { 1 }
}

/// Formats a clean human-readable pass/fail summary table.
pub fn write_human_report(report: &SuiteReport, out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "dit-conformance target: {}{}",
        report.hub_url, report.api_prefix
    );
    for case in &report.cases {
        let tag = if case.passed {
            "PASS"
        } else if case.skipped {
            "SKIP"
        } else {
            "FAIL"
        };
        let _ = writeln!(out, "  [{tag}] {:<42} ({} ms)", case.name, case.duration_ms);
        if let Some(error) = &case.error
            && !case.skipped
        {
            let _ = writeln!(out, "         {error}");
        }
    }
    let _ = writeln!(
        out,
        "Summary: {} passed, {} failed, {} skipped",
        report.passed, report.failed, report.skipped
    );
}
