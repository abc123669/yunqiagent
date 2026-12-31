//! Verification is a continuation of an attempt, not new workdir authority.
//! The same local worktree naming routine is used by execution and verification.
//! This is a path boundary, not an OS sandbox for an allowlisted program.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use uuid::Uuid;
use yq_distributed::WorkspaceBoundary;

pub(crate) fn attempt_worktree_path(
    state_directory: &Path,
    task_id: Uuid,
    attempt_id: Uuid,
) -> PathBuf {
    state_directory
        .join("worktrees")
        .join(format!("{task_id}-{attempt_id}"))
}

/// Only this module can construct the proof that a path belongs to an attempt.
pub(crate) struct VerificationWorkdir(PathBuf);

impl VerificationWorkdir {
    pub(crate) fn as_path(&self) -> &Path {
        &self.0
    }
}

pub(crate) fn resolve_verification_workdir(
    state_directory: &Path,
    task_id: Uuid,
    attempt_id: Uuid,
    advertised: &str,
    local_workdir: Option<&Path>,
) -> Result<VerificationWorkdir> {
    let state = WorkspaceBoundary::open(state_directory)?;
    let expected = attempt_worktree_path(state.root(), task_id, attempt_id);
    let attempt = WorkspaceBoundary::open(&expected)?;
    // Do not accept a replacement symlink to another attempt (or repository).
    if attempt.root() != expected {
        bail!("attempt worktree does not resolve to its expected local path");
    }

    let requested = if advertised.is_empty() {
        local_workdir.context("missing verification workdir")?
    } else {
        Path::new(advertised)
    };
    if !requested.is_absolute() {
        bail!("verification workdir must be absolute");
    }
    let requested = WorkspaceBoundary::open(requested)?;
    if !requested.root().starts_with(attempt.root()) {
        bail!("verification workdir leaves its local attempt worktree");
    }
    if let Some(local) = local_workdir {
        let local = WorkspaceBoundary::open(local)?;
        if local.root() != requested.root() {
            bail!("verification workdir differs from the active executor workdir");
        }
    }
    Ok(VerificationWorkdir(requested.root().to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn create() -> Self {
            let root = std::env::temp_dir().join(format!("yq-verify-scope-{}", Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn verification_uses_only_the_matching_local_attempt_worktree() {
        let dir = TestDir::create();
        let task = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let worktree = attempt_worktree_path(&dir.0, task, attempt);
        let workdir = worktree.join("nested");
        let sibling = attempt_worktree_path(&dir.0, task, Uuid::new_v4());
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let trusted = WorkspaceBoundary::open(&workdir)
            .unwrap()
            .root()
            .to_path_buf();

        let resolve = |advertised: &Path, local: Option<&Path>| {
            resolve_verification_workdir(&dir.0, task, attempt, advertised.to_str().unwrap(), local)
        };
        // Normal execution and a reconnect with no live executor are both valid.
        assert_eq!(
            resolve(&workdir, Some(&workdir)).unwrap().as_path(),
            trusted.as_path()
        );
        assert_eq!(
            resolve(&workdir, None).unwrap().as_path(),
            trusted.as_path()
        );
        assert_eq!(
            resolve(Path::new(""), Some(&workdir)).unwrap().as_path(),
            trusted.as_path()
        );
        assert!(resolve(Path::new(""), None).is_err());
        assert!(resolve(Path::new("nested"), Some(&workdir)).is_err());
        assert!(resolve(&worktree, Some(&workdir)).is_err());
        assert!(resolve(&sibling, None).is_err());
        assert!(resolve(&dir.0, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn replacement_or_escaping_symlink_is_not_attempt_authority() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::create();
        let task = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let worktree = attempt_worktree_path(&dir.0, task, attempt);
        let sibling = attempt_worktree_path(&dir.0, task, Uuid::new_v4());
        std::fs::create_dir_all(&sibling).unwrap();

        symlink(&sibling, &worktree).unwrap();
        assert!(
            resolve_verification_workdir(&dir.0, task, attempt, worktree.to_str().unwrap(), None)
                .is_err()
        );
        std::fs::remove_file(&worktree).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        let escaped = worktree.join("escaped");
        symlink(&sibling, &escaped).unwrap();
        assert!(
            resolve_verification_workdir(&dir.0, task, attempt, escaped.to_str().unwrap(), None)
                .is_err()
        );
    }
}
