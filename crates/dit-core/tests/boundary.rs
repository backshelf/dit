//! Boundary guard: verifies `dit-core/src/` (non-test production code) contains zero
//! Projammr-specific routes, concepts, or product branding.

use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &[
    "/projects",
    "/tracks",
    "/collections",
    "/sessions",
    "/me/projects",
    "/images",
    "/covers",
    "/comments",
    "/renders",
    "/machines",
    "projammr",
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "tests.rs" || name.ends_with("_tests.rs") || name == "test_support.rs" {
                continue;
            }
            out.push(path);
        }
    }
}

/// Returns only the production portion of a Rust source file, skipping `#[cfg(test)]` items.
fn production_lines(content: &str) -> Vec<(usize, &str)> {
    let mut kept = Vec::new();
    let mut in_cfg_test = false;
    let mut brace_depth: usize = 0;
    let mut saw_open_brace = false;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if !in_cfg_test && trimmed.starts_with("#[cfg(test)]") {
            in_cfg_test = true;
            brace_depth = 0;
            saw_open_brace = false;
            continue;
        }
        if in_cfg_test {
            if !saw_open_brace && trimmed.ends_with(';') && !trimmed.contains('{') {
                // Single-line `#[cfg(test)] mod foo;` declaration.
                in_cfg_test = false;
                continue;
            }
            for ch in trimmed.chars() {
                match ch {
                    '{' => {
                        brace_depth += 1;
                        saw_open_brace = true;
                    }
                    '}' => {
                        brace_depth = brace_depth.saturating_sub(1);
                    }
                    _ => {}
                }
            }
            if saw_open_brace && brace_depth == 0 {
                in_cfg_test = false;
            }
            continue;
        }
        kept.push((idx + 1, line));
    }
    kept
}

#[test]
fn dit_core_contains_no_projammr_routes_or_terms() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust files in {}",
        src_dir.display()
    );

    let mut violations = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path).expect("read source file");
        let rel = path.strip_prefix(&src_dir).unwrap_or(&path);
        for (line_no, line) in production_lines(&content) {
            let lower = line.to_ascii_lowercase();
            for needle in FORBIDDEN {
                if lower.contains(needle) {
                    violations.push(format!(
                        "src/{}:{line_no}: matched `{needle}` in `{}`",
                        rel.display(),
                        line.trim()
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "dit-core production code must stay generic (found Projammr references):\n{}",
        violations.join("\n")
    );
}
