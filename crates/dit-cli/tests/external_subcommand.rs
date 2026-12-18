//! End-to-end tests for git-style external subcommand dispatch in `dit`.

use std::fs;
use std::path::Path;
use std::process::Command;

fn copy_bin(dest: &Path) {
    fs::copy(env!("CARGO_BIN_EXE_dit"), dest).expect("copy dit binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn external_subcommand_resolves_sibling_binary_and_passes_args_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let suffix = std::env::consts::EXE_SUFFIX;
    let dit_copy = bin_dir.join(format!("dit{suffix}"));
    let plugin = bin_dir.join(format!("dit-siblingtest{suffix}"));
    copy_bin(&dit_copy);
    copy_bin(&plugin);

    // Sibling resolution works even with an empty PATH, passing `--version` through and exiting 0.
    let ok = Command::new(&dit_copy)
        .current_dir(&work_dir)
        .env("PATH", "")
        .env("DIT_HOME", &work_dir)
        .env("DIT_CONFIG_DIR", work_dir.join("dit"))
        .args(["siblingtest", "--version"])
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(stdout.starts_with("dit "), "unexpected stdout: {stdout:?}");

    // Non-zero exit code (1) from the external binary is returned unchanged.
    let fail = Command::new(&dit_copy)
        .current_dir(&work_dir)
        .env("PATH", "")
        .env("DIT_HOME", &work_dir)
        .env("DIT_CONFIG_DIR", work_dir.join("dit"))
        .args(["siblingtest", "status"])
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&fail.stderr).contains("Not a dit repo"),
        "stderr: {}",
        String::from_utf8_lossy(&fail.stderr)
    );
}

#[test]
fn external_subcommand_resolves_on_path_and_forwards_global_json() {
    let dir = tempfile::tempdir().unwrap();
    let path_dir = dir.path().join("plugins");
    let work_dir = dir.path().join("work");
    fs::create_dir_all(&path_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let suffix = std::env::consts::EXE_SUFFIX;
    let plugin = path_dir.join(format!("dit-pathtest{suffix}"));
    copy_bin(&plugin);

    let path_env = std::env::join_paths([&path_dir]).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dit"))
        .current_dir(&work_dir)
        .env("PATH", &path_env)
        .env("DIT_HOME", &work_dir)
        .env("DIT_CONFIG_DIR", work_dir.join("dit"))
        .args([
            "--json",
            "pathtest",
            "backfill",
            "--in",
            work_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "expected forwarded --json output, got {:?}: {e}",
            out.stdout
        )
    });
    assert_eq!(parsed, serde_json::json!([]));
}

#[test]
fn unknown_external_subcommand_and_traversal_exit_nonzero_with_error() {
    let dir = tempfile::tempdir().unwrap();

    let missing = Command::new(env!("CARGO_BIN_EXE_dit"))
        .current_dir(dir.path())
        .env("PATH", "")
        .env("DIT_HOME", dir.path())
        .env("DIT_CONFIG_DIR", dir.path().join("dit"))
        .args(["definitely-not-a-command"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("'definitely-not-a-command' is not a dit command"),
        "stderr: {stderr}"
    );

    let traversal = Command::new(env!("CARGO_BIN_EXE_dit"))
        .current_dir(dir.path())
        .env("PATH", "")
        .env("DIT_HOME", dir.path())
        .env("DIT_CONFIG_DIR", dir.path().join("dit"))
        .args(["../escape"])
        .output()
        .unwrap();
    assert_eq!(traversal.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&traversal.stderr).contains("is not a dit command"),
        "stderr: {}",
        String::from_utf8_lossy(&traversal.stderr)
    );
}
