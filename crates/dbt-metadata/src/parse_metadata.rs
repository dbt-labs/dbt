//! Writes the parse metadata of a project: what the index, the information schema and the
//! parse-time checks read about a parsed project.
//!
//! The files are under `target/private/metadata/parse/`. Nothing reads them back to skip a
//! parse: partial parse was removed.

use dbt_common::{ErrorCode, FsResult, fs_err, io_args::IoArgs};
use dbt_schemas::state::{DbtState, ResolverState};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

fn current_dbt_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

// ── git state ─────────────────────────────────────────────────────────────────

#[derive(Default, Clone)]
pub struct GitInfo {
    pub sha: String,
    pub branch: String,
    pub is_dirty: bool,
}

pub fn read_git_info(project_root: &Path) -> Option<GitInfo> {
    let (repo_path, _) = gix_discover::upwards(project_root).ok()?;
    read_repo_git_info(repo_path.as_ref())
}

/// [`read_git_info`], computed once per repository for the life of the process.
///
/// One invocation asks twice (the invocation record and the parse state), and each ask spawns
/// `git status`, which costs more the bigger the repository. A process is one invocation, so
/// the answer cannot go stale; code that changes the tree and asks again uses
/// [`read_git_info`].
pub fn read_git_info_cached(project_root: &Path) -> Option<GitInfo> {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<GitInfo>>>> = OnceLock::new();

    let (repo_path, _) = gix_discover::upwards(project_root).ok()?;
    let repo_path: &Path = repo_path.as_ref();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().ok()?.get(repo_path) {
        return hit.clone();
    }
    let info = read_repo_git_info(repo_path);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(repo_path.to_path_buf(), info.clone());
    }
    info
}

fn read_repo_git_info(repo_path: &Path) -> Option<GitInfo> {
    let repo = gix::open(repo_path).ok()?;
    let sha = repo
        .rev_parse_single("HEAD")
        .ok()
        .map(|id| id.to_string())
        .unwrap_or_default();
    // Read HEAD file directly to get branch name for symbolic refs.
    let branch = std::fs::read_to_string(repo.path().join("HEAD"))
        .ok()
        .and_then(|s| {
            s.trim()
                .strip_prefix("ref: refs/heads/")
                .map(|b| b.to_string())
        })
        .unwrap_or_default();
    let is_dirty = repo.workdir().is_some_and(has_uncommitted_changes);
    Some(GitInfo {
        sha,
        branch,
        is_dirty,
    })
}

/// How long `git status` may take before the tree is reported clean rather than holding up
/// the command that asked.
const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether tracked files in `workdir` differ from `HEAD` or the index.
///
/// Asks `git` rather than reading the tree itself, which `gix` in this build cannot do. Untracked
/// files do not count, so `target/` and editor files do not make every run dirty. Takes no
/// index lock, so it cannot race the user's own git commands. A missing `git`, a failure or a
/// timeout reads as clean: this is a label on the record, not a decision anything makes.
fn has_uncommitted_changes(workdir: &Path) -> bool {
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .current_dir(workdir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    // Drain stdout on its own thread: a tree with many changes fills the pipe, and git blocks
    // on the write until it is read, which would otherwise look like a timeout. The thread
    // ends when git closes its end, so waiting for its answer is waiting for git, with no
    // polling.
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(!out.iter().all(u8::is_ascii_whitespace));
    });
    match rx.recv_timeout(GIT_STATUS_TIMEOUT) {
        Ok(dirty) => {
            let _ = reader.join();
            child.wait().is_ok_and(|status| status.success()) && dirty
        }
        Err(_) => {
            // Killing git closes the pipe, which ends the reader; join it so none outlives us.
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            false
        }
    }
}

/// Writes the parse metadata to `target/private/metadata/parse/`.
///
/// `changed_nodes` controls which node rows are written:
/// - `None`       — cold start: write every node.
/// - `Some(set)`  — incremental: only nodes in `set`; deleted nodes are removed.
pub fn save_parse_metadata(
    io: &IoArgs,
    dbt_state: &DbtState,
    resolved_state: &ResolverState,
    env_vars: HashMap<String, String>,
    changed_nodes: Option<&HashSet<String>>,
) -> FsResult<()> {
    let root_pkg = dbt_state.packages.first();
    let project_file_path = root_pkg
        .map(|p| p.package_root_path.join("dbt_project.yml"))
        .unwrap_or_default();

    let vars_json = serde_json::to_string(&dbt_state.vars)
        .map_err(|e| fs_err!(ErrorCode::Generic, "Failed to serialise vars: {e}"))?;
    let env_vars_json = serde_json::to_string(&env_vars)
        .map_err(|e| fs_err!(ErrorCode::Generic, "Failed to serialise env_vars: {e}"))?;
    // The operations are not stored as they are: their rows go with the nodes'.
    let operations_json = serde_json::to_string(&resolved_state.operations)
        .map_err(|e| fs_err!(ErrorCode::Generic, "Failed to serialise operations: {e}"))?;

    let git_info = read_git_info_cached(project_file_path.parent().unwrap_or(&project_file_path))
        .unwrap_or_default();
    let lock_file_path = project_file_path
        .parent()
        .map(|p| p.join("package-lock.yml"))
        .unwrap_or_default();
    let pkg_lock_json = crate::parse_state::pkg_lock_json(&lock_file_path);
    let pkg_kinds_json = crate::parse_state::pkg_kinds_json(&dbt_state.packages);
    let quoting_json =
        serde_json::to_string(&resolved_state.root_project_quoting).unwrap_or_default();

    crate::parse_state::save(&crate::parse_state::SaveArgs {
        out_dir: &io.out_dir,
        dbt_version: &current_dbt_version(),
        project_name: root_pkg.map_or("", |p| p.dbt_project.name.as_str()),
        adapter_type: dbt_state
            .dbt_profile
            .default_db_config()
            .adapter_type()
            .into(),
        vars_json: &vars_json,
        env_vars_json: &env_vars_json,
        operations_json: &operations_json,
        pkg_kinds_json: &pkg_kinds_json,
        pkg_lock_json: &pkg_lock_json,
        quoting_json: &quoting_json,
        nodes: &resolved_state.nodes,
        disabled_nodes: &resolved_state.disabled_nodes,
        macros: &resolved_state.macros,
        changed_nodes,
        ingested_at: dbt_state.run_started_at.timestamp_micros(),
        git_sha: &git_info.sha,
        git_branch: &git_info.branch,
        git_is_dirty: git_info.is_dirty,
    })
    .map_err(|e| fs_err!(ErrorCode::IoError, "Failed to save the parse metadata: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `git`, run in `dir` with a fixed identity; `None` when it cannot be run at all.
    fn git(dir: &Path, args: &[&str]) -> Option<bool> {
        std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .ok()
            .map(|o| o.status.success())
    }

    #[test]
    fn read_git_info_reports_tracked_changes_as_dirty_and_ignores_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if git(root, &["init", "-q"]) != Some(true) {
            eprintln!("skipping: git unavailable");
            return;
        }
        std::fs::write(root.join("a.txt"), "one").unwrap();
        assert_eq!(git(root, &["add", "a.txt"]), Some(true));
        assert_eq!(git(root, &["commit", "-q", "-m", "init"]), Some(true));

        assert!(!read_git_info(root).unwrap().is_dirty, "clean tree");

        std::fs::write(root.join("untracked.txt"), "x").unwrap();
        assert!(
            !read_git_info(root).unwrap().is_dirty,
            "an untracked file is not an uncommitted change"
        );

        std::fs::write(root.join("a.txt"), "two").unwrap();
        assert!(
            read_git_info(root).unwrap().is_dirty,
            "a modified tracked file"
        );
    }

    #[test]
    fn read_git_info_cached_asks_git_once_per_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if git(root, &["init", "-q"]) != Some(true) {
            eprintln!("skipping: git unavailable");
            return;
        }
        std::fs::write(root.join("a.txt"), "one").unwrap();
        assert_eq!(git(root, &["add", "a.txt"]), Some(true));
        assert_eq!(git(root, &["commit", "-q", "-m", "init"]), Some(true));
        std::fs::create_dir(root.join("sub")).unwrap();

        assert!(!read_git_info_cached(root).unwrap().is_dirty);

        // The tree changes, but the answer for this process is already known, from the
        // repository root or from a directory inside it.
        std::fs::write(root.join("a.txt"), "two").unwrap();
        assert!(!read_git_info_cached(root).unwrap().is_dirty, "cached");
        assert!(
            !read_git_info_cached(&root.join("sub")).unwrap().is_dirty,
            "same repository, same answer"
        );
        assert!(read_git_info(root).unwrap().is_dirty, "uncached still asks");
    }
}
