//! `dit active-set`: resolves the set currently open in the DAW and its `.dit` repository metadata
//! (instance URL, hub repo id, dit set id, and bound hub session id) so sandboxed DAW extensions
//! can query `dit` over `dit.sock` without touching arbitrary filesystem paths.

use std::fs;
use std::path::{Path, PathBuf};

use dit_core::Repo;
use dit_core::remote::UserConfig;
use dit_daws::registry;
use serde::{Deserialize, Serialize};

use crate::commands::CliError;
use crate::context::{Context, home_dir};

const MAX_SAMPLE_ANCESTOR_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSetResult {
    pub found: bool,
    pub project_root: Option<String>,
    pub set_path: Option<String>,
    pub set_file: Option<String>,
    pub has_dit: bool,
    pub instance: Option<String>,
    pub hub_repo_id: Option<i64>,
    pub dit_set_id: Option<String>,
    pub session_id: Option<i64>,
    pub signed_in: bool,
}

/// Resolves the currently active DAW set and its `.dit` repository metadata.
///
/// Order of discovery:
/// 1. Live open set reported by the running `dit` app (`cx.open_set_path`).
/// 2. Each registered DAW's own log (`Daw::log_open_set`).
/// 3. Ancestor project-folder search from any `--sample <PATH>` hints supplied by the caller.
pub fn resolve(cx: &Context, sample_paths: &[PathBuf]) -> Result<ActiveSetResult, CliError> {
    resolve_with_home(cx, home_dir().as_deref(), sample_paths)
}

fn resolve_with_home(
    cx: &Context,
    home: Option<&Path>,
    sample_paths: &[PathBuf],
) -> Result<ActiveSetResult, CliError> {
    let reg = registry();
    let signed_in = cx.remote.open().is_ok();
    let user_instance = cx
        .remote
        .config_path()
        .ok()
        .and_then(|path| UserConfig::load(&path).ok())
        .and_then(|cfg| cfg.instance)
        .map(|inst| inst.url().to_string());

    let located = resolve_open_set_location(cx, home, &reg, sample_paths);
    let Some((project_root, set_path)) = located else {
        return Ok(ActiveSetResult {
            found: false,
            project_root: None,
            set_path: None,
            set_file: None,
            has_dit: false,
            instance: user_instance,
            hub_repo_id: None,
            dit_set_id: None,
            session_id: None,
            signed_in,
        });
    };

    let repo = match Repo::open(&project_root, &reg) {
        Ok(repo) => repo,
        Err(dit_core::RepoError::NotARepo(_)) => {
            let set_file = set_path
                .as_deref()
                .and_then(|p| relative_unix(&project_root, p));
            return Ok(ActiveSetResult {
                found: true,
                project_root: Some(project_root.to_string_lossy().into_owned()),
                set_path: set_path.map(|p| p.to_string_lossy().into_owned()),
                set_file,
                has_dit: false,
                instance: user_instance,
                hub_repo_id: None,
                dit_set_id: None,
                session_id: None,
                signed_in,
            });
        }
        Err(_) => {
            let set_file = set_path
                .as_deref()
                .and_then(|p| relative_unix(&project_root, p));
            return Ok(ActiveSetResult {
                found: true,
                project_root: Some(project_root.to_string_lossy().into_owned()),
                set_path: set_path.map(|p| p.to_string_lossy().into_owned()),
                set_file,
                has_dit: true,
                instance: user_instance,
                hub_repo_id: None,
                dit_set_id: None,
                session_id: None,
                signed_in,
            });
        }
    };

    let set_file = set_path
        .as_deref()
        .and_then(|p| relative_unix(repo.root(), p));

    let remote_binding = repo.remote_binding().ok().flatten();
    let instance = remote_binding
        .as_ref()
        .map(|b| b.instance.clone())
        .or(user_instance);
    let hub_repo_id = remote_binding.as_ref().map(|b| b.repo);

    let dit_set_id = resolve_dit_set_id(&repo, set_file.as_deref());
    let session_id = dit_set_id
        .as_deref()
        .and_then(|id| repo.pushed(id).ok().flatten())
        .map(|pushed| pushed.session_id);

    Ok(ActiveSetResult {
        found: true,
        project_root: Some(repo.root().to_string_lossy().into_owned()),
        set_path: set_path.map(|p| p.to_string_lossy().into_owned()),
        set_file,
        has_dit: true,
        instance,
        hub_repo_id,
        dit_set_id,
        session_id,
        signed_in,
    })
}

fn resolve_open_set_location(
    cx: &Context,
    home: Option<&Path>,
    reg: &dit_core::Registry,
    sample_paths: &[PathBuf],
) -> Option<(PathBuf, Option<PathBuf>)> {
    if let Some(get_open) = cx.open_set_path
        && let Some(path) = get_open()
        && path.is_file()
        && let Some(parent) = path.parent()
    {
        return Some((parent.to_path_buf(), Some(path)));
    }

    if let Some(home) = home {
        for daw in reg.all() {
            if let Ok(state) = daw.log_open_set(home)
                && state.running
                && let Some(set) = state.set
                && set.is_file()
                && let Some(parent) = set.parent()
            {
                return Some((parent.to_path_buf(), Some(set)));
            }
        }
    }

    for sample in sample_paths {
        if let Some(root) = find_project_root_from_sample(sample, reg) {
            return Some((root, None));
        }
    }

    None
}

fn find_project_root_from_sample(sample: &Path, reg: &dit_core::Registry) -> Option<PathBuf> {
    let mut dir = sample.parent()?;
    for _ in 0..MAX_SAMPLE_ANCESTOR_DEPTH {
        if dir.join(".dit").is_dir() || reg.for_project_folder(dir).is_some() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
    None
}

fn relative_unix(root: &Path, file: &Path) -> Option<String> {
    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canonical_file = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let rel = canonical_file
        .strip_prefix(&canonical_root)
        .or_else(|_| file.strip_prefix(root))
        .ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn resolve_dit_set_id(repo: &Repo, set_file: Option<&str>) -> Option<String> {
    let sets = repo.sets().ok()?;
    if let Some(target) = set_file {
        for (set_id, main_file) in &sets {
            if main_file == target {
                return Some(set_id.clone());
            }
            if let Ok(branches) = repo.branch_files(set_id)
                && branches.values().any(|branch_file| branch_file == target)
            {
                return Some(set_id.clone());
            }
        }
    }
    if sets.len() == 1 {
        return sets.into_keys().next();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use dit_core::Daw;
    use dit_core::remote::{Instance, RemoteError, Token, TokenStore};
    use dit_daw_ableton::Ableton;

    use crate::context::{Env, RemoteSource};

    struct EmptyTokens;

    impl TokenStore for EmptyTokens {
        fn get(&self, _instance: &Instance) -> Result<Option<Token>, RemoteError> {
            Ok(None)
        }
        fn set(&self, _instance: &Instance, _token: &Token) -> Result<(), RemoteError> {
            Ok(())
        }
        fn delete(&self, _instance: &Instance) -> Result<(), RemoteError> {
            Ok(())
        }
    }

    struct TestRemote {
        config: PathBuf,
    }

    impl RemoteSource for TestRemote {
        fn config_path(&self) -> Result<PathBuf, RemoteError> {
            Ok(self.config.clone())
        }

        fn tokens(&self) -> Result<Box<dyn TokenStore>, RemoteError> {
            Ok(Box::new(EmptyTokens))
        }
    }

    fn minimal_als_bytes() -> Vec<u8> {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<Ableton MajorVersion="5" MinorVersion="12.0_12120" Creator="Ableton Live 12.1">
  <LiveSet><Tracks /></LiveSet>
</Ableton>"#;
        Ableton.encode(xml).unwrap()
    }

    #[test]
    fn resolves_live_open_set_and_dit_metadata_from_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("Demo Project");
        fs::create_dir_all(project.join("Ableton Project Info")).unwrap();
        let set_path = project.join("Demo.als");
        fs::write(&set_path, minimal_als_bytes()).unwrap();

        let repo = Repo::init(&project, &Ableton).unwrap();
        repo.record_save(&set_path).unwrap();
        let set_id = repo.sets().unwrap().into_keys().next().unwrap();

        let remote = TestRemote {
            config: tmp.path().join("config.toml"),
        };
        let mut sink = std::io::sink();
        let open_fn = || Some(set_path.clone());
        let mut cx = Context::new(Env::default(), &mut sink, &remote);
        cx.open_set_path = Some(&open_fn);

        let result = resolve(&cx, &[]).unwrap();
        assert!(result.found);
        assert!(result.has_dit);
        assert_eq!(result.set_file.as_deref(), Some("Demo.als"));
        assert_eq!(result.dit_set_id.as_deref(), Some(set_id.as_str()));
        assert_eq!(result.session_id, None);
        assert!(!result.signed_in);
    }

    #[test]
    fn falls_back_to_sample_ancestors_when_no_open_set_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("Sampled Project");
        let sample_dir = project.join("Samples").join("Imported");
        fs::create_dir_all(&sample_dir).unwrap();
        fs::create_dir_all(project.join("Ableton Project Info")).unwrap();
        let sample = sample_dir.join("kick.wav");
        fs::write(&sample, b"RIFF").unwrap();

        let remote = TestRemote {
            config: tmp.path().join("config.toml"),
        };
        let mut sink = std::io::sink();
        let no_open = || None;
        let mut cx = Context::new(Env::default(), &mut sink, &remote);
        cx.open_set_path = Some(&no_open);

        let result = resolve_with_home(&cx, Some(tmp.path()), &[sample]).unwrap();
        assert!(result.found);
        assert!(!result.has_dit);
        assert_eq!(
            result.project_root.as_deref(),
            Some(project.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn discovers_ancestor_dit_root_for_nested_set_and_ignores_closed_log_set() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("Nested Project");
        let nested_dir = project.join("Subfolder");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::create_dir_all(project.join("Ableton Project Info")).unwrap();
        let nested_set = nested_dir.join("Nested.als");
        fs::write(&nested_set, minimal_als_bytes()).unwrap();

        let _repo = Repo::init(&project, &Ableton).unwrap();

        let remote = TestRemote {
            config: tmp.path().join("config.toml"),
        };
        let mut sink = std::io::sink();
        let open_fn = || Some(nested_set.clone());
        let mut cx = Context::new(Env::default(), &mut sink, &remote);
        cx.open_set_path = Some(&open_fn);

        let result = resolve_with_home(&cx, Some(tmp.path()), &[]).unwrap();
        assert!(result.found);
        assert!(
            result.has_dit,
            "nested set under a tracked .dit root must report has_dit = true"
        );
        assert_eq!(result.set_file.as_deref(), Some("Subfolder/Nested.als"));

        // Verify `resolve_open_set_location` ignores a DAW log reporting `running: false`
        // and falls back to `--sample` hints instead.
        struct ClosedLogDaw(PathBuf);
        impl dit_core::Daw for ClosedLogDaw {
            fn id(&self) -> &'static str {
                "closed-log"
            }
            fn display_name(&self) -> &'static str {
                "ClosedLog"
            }
            fn set_extensions(&self) -> &'static [&'static str] {
                Ableton.set_extensions()
            }
            fn managed_subfolders(&self) -> &'static [&'static str] {
                Ableton.managed_subfolders()
            }
            fn is_project_folder(&self, dir: &Path) -> bool {
                Ableton.is_project_folder(dir)
            }
            fn find_sets(&self, project: &Path) -> std::io::Result<Vec<PathBuf>> {
                Ableton.find_sets(project)
            }
            fn decode(&self, bytes: &[u8]) -> Result<Vec<u8>, dit_core::DawError> {
                Ableton.decode(bytes)
            }
            fn encode(&self, doc: &[u8]) -> Result<Vec<u8>, dit_core::DawError> {
                Ableton.encode(doc)
            }
            fn split(&self, doc: &[u8]) -> Result<dit_core::Tree, dit_core::DawError> {
                Ableton.split(doc)
            }
            fn mask(&self, text: &[u8], side: &mut Vec<String>) -> Vec<u8> {
                Ableton.mask(text, side)
            }
            fn unmask(
                &self,
                text: &[u8],
                side: &[String],
            ) -> Result<(Vec<u8>, usize), dit_core::DawError> {
                Ableton.unmask(text, side)
            }
            fn parse(&self, doc: &[u8]) -> Result<dit_core::SetMeta, dit_core::DawError> {
                Ableton.parse(doc)
            }
            fn list_backups(&self, set: &Path) -> std::io::Result<Vec<dit_core::Backup>> {
                Ableton.list_backups(set)
            }
            fn log_open_set(&self, _home: &Path) -> std::io::Result<dit_core::LogState> {
                Ok(dit_core::LogState {
                    running: false,
                    set: Some(self.0.clone()),
                })
            }
        }

        let stale_set = project.join("Stale.als");
        fs::write(&stale_set, minimal_als_bytes()).unwrap();
        let leaked: &'static ClosedLogDaw = Box::leak(Box::new(ClosedLogDaw(stale_set)));
        let custom_reg =
            dit_core::Registry::new(vec![leaked as &'static dyn dit_core::Daw]).unwrap();

        let sample_proj = tmp.path().join("SampleFallback Project");
        let sample_dir = sample_proj.join("Samples");
        fs::create_dir_all(&sample_dir).unwrap();
        fs::create_dir_all(sample_proj.join("Ableton Project Info")).unwrap();
        let sample = sample_dir.join("snare.wav");
        fs::write(&sample, b"RIFF").unwrap();

        let mut sink2 = std::io::sink();
        let cx2 = Context::new(Env::default(), &mut sink2, &remote);
        let located = resolve_open_set_location(&cx2, Some(tmp.path()), &custom_reg, &[sample]);
        assert_eq!(located, Some((sample_proj, None)));
    }
}
