//! Git-style external subcommand dispatch: `dit <foo> [args...]` resolves `dit-<foo>`
//! (`.exe` on Windows) next to the running `dit` binary or on `PATH`, executes it passing all
//! arguments through, and returns its exit code.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

/// Validates a subcommand name so external lookup cannot traverse directories.
fn is_safe_subcommand(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Returns true when `path` is a regular file that can be executed on the current platform.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Resolves `dit-<subcommand>` (`.exe` on Windows) in `exe_dir` first, then across `path_env`.
pub fn resolve_in(
    subcommand: &str,
    exe_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if !is_safe_subcommand(subcommand) {
        return None;
    }
    let bin_name = format!("dit-{subcommand}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = exe_dir {
        let candidate = dir.join(&bin_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(path_var) = path_env {
        for dir in std::env::split_paths(path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(&bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolves `dit-<subcommand>` next to the currently running `dit` executable or on `PATH`.
pub fn resolve(subcommand: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    resolve_in(subcommand, exe_dir.as_deref(), path_env.as_deref())
}

/// Executes an external subcommand (`args[0]` is `<foo>`, `args[1..]` are its arguments) and
/// returns its exit code. If `global_json` was parsed by `dit` before `<foo>`, `--json` is
/// forwarded unless already present in `args[1..]`.
pub fn exec(args: &[OsString], global_json: bool) -> ExitCode {
    let Some(raw_subcmd) = args.first() else {
        eprintln!("dit: missing command. See 'dit --help'.");
        return ExitCode::from(1);
    };
    let subcmd = raw_subcmd.to_string_lossy();
    let Some(binary) = resolve(&subcmd) else {
        eprintln!("dit: '{subcmd}' is not a dit command. See 'dit --help'.");
        return ExitCode::from(1);
    };
    let rest = &args[1..];
    let mut forwarded: Vec<&OsStr> = Vec::with_capacity(rest.len() + usize::from(global_json));
    if global_json && !rest.iter().any(|arg| arg == "--json") {
        forwarded.push(OsStr::new("--json"));
    }
    forwarded.extend(rest.iter().map(OsString::as_os_str));
    match Command::new(&binary).args(&forwarded).status() {
        Ok(status) => {
            let code = status.code().unwrap_or(1);
            ExitCode::from(u8::try_from(code).unwrap_or(1))
        }
        Err(error) => {
            eprintln!("dit: failed to run '{}': {error}", binary.display());
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn touch_exec(path: &Path) {
        fs::write(path, b"stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn resolves_sibling_before_path_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let sibling_dir = dir.path().join("bin");
        let path_dir = dir.path().join("path");
        fs::create_dir_all(&sibling_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let bin_name = format!("dit-demo{}", std::env::consts::EXE_SUFFIX);
        let sibling_bin = sibling_dir.join(&bin_name);
        let path_bin = path_dir.join(&bin_name);
        touch_exec(&sibling_bin);
        touch_exec(&path_bin);

        let path_env = std::env::join_paths([&path_dir]).unwrap();
        assert_eq!(
            resolve_in("demo", Some(&sibling_dir), Some(&path_env)),
            Some(sibling_bin)
        );
        assert_eq!(resolve_in("demo", None, Some(&path_env)), Some(path_bin));
        assert_eq!(
            resolve_in("missing", Some(&sibling_dir), Some(&path_env)),
            None
        );
        assert_eq!(
            resolve_in("../demo", Some(&sibling_dir), Some(&path_env)),
            None
        );
        assert_eq!(resolve_in("a/b", Some(&sibling_dir), Some(&path_env)), None);
        assert_eq!(resolve_in("", Some(&sibling_dir), Some(&path_env)), None);
    }
}
