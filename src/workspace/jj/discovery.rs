use std::path::{Path, PathBuf};

/// Identity of a jj workspace, analogous to [`super::super::git::GitSpaceMetadata`]
/// for git worktrees. Detection is pure file reads against jj's on-disk layout:
/// a workspace's `.jj/repo` is a real directory when it owns the shared store
/// (the "default"/primary workspace), or a text file pointing back at the
/// owning workspace's `.jj/repo` directory when it's a secondary workspace
/// added via `jj workspace add`. That pointer-file-vs-directory distinction is
/// the same shape git's linked-worktree `.git` gitdir-file uses, so no `jj`
/// subprocess call is needed to detect it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JjSpaceMetadata {
    pub key: String,
    pub checkout_key: String,
    pub repo_name: String,
    pub repo_root: PathBuf,
    pub is_linked_worktree: bool,
}

pub fn jj_space_metadata(cwd: &Path) -> Option<JjSpaceMetadata> {
    let workspace_root = jj_workspace_root(cwd)?;
    let repo_pointer = workspace_root.join(".jj").join("repo");

    let (store_dir, is_linked_worktree, repo_root) = if repo_pointer.is_dir() {
        (
            canonicalize_best_effort(&repo_pointer),
            false,
            canonicalize_best_effort(&workspace_root),
        )
    } else {
        let contents = std::fs::read_to_string(&repo_pointer).ok()?;
        let jj_dir = workspace_root.join(".jj");
        let target = resolve_jj_repo_pointer(&jj_dir, contents.trim());
        let store_dir = canonicalize_best_effort(&target);
        let repo_root = store_dir.parent()?.parent()?.to_path_buf();
        (store_dir, true, repo_root)
    };

    let repo_name = repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo")
        .to_string();

    Some(JjSpaceMetadata {
        key: store_dir.display().to_string(),
        checkout_key: canonicalize_best_effort(&workspace_root)
            .display()
            .to_string(),
        repo_name,
        repo_root,
        is_linked_worktree,
    })
}

fn jj_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut current = if start.is_dir() {
        start.to_path_buf()
    } else {
        start.parent()?.to_path_buf()
    };

    loop {
        if current.join(".jj").join("repo").exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn resolve_jj_repo_pointer(jj_dir: &Path, pointer: &str) -> PathBuf {
    let target = Path::new(pointer);
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        jj_dir.join(target)
    }
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "herdr-jj-discovery-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    /// Hand-builds the on-disk shape jj leaves behind, rather than shelling out
    /// to a real `jj` binary: `.jj/repo` is a directory for the primary
    /// workspace, and a plain text pointer file (relative to the `.jj` dir,
    /// mirroring git's `gitdir:` convention) for secondary workspaces. This
    /// keeps the test hermetic since `jj` isn't assumed to be installed in CI,
    /// unlike `git`.
    fn create_primary_jj_workspace(root: &Path) {
        std::fs::create_dir_all(root.join(".jj").join("repo")).expect("create primary .jj/repo");
    }

    fn create_secondary_jj_workspace(root: &Path, primary_root: &Path) {
        let jj_dir = root.join(".jj");
        std::fs::create_dir_all(&jj_dir).expect("create secondary .jj dir");
        let relative = pathdiff(&primary_root.join(".jj").join("repo"), &jj_dir);
        std::fs::write(jj_dir.join("repo"), relative.display().to_string())
            .expect("write repo pointer file");
    }

    /// Minimal relative-path diff sufficient for these tests' sibling temp
    /// directories (`root.parent() == primary_root.parent()`).
    fn pathdiff(target: &Path, from: &Path) -> PathBuf {
        let mut up = PathBuf::new();
        let mut from_components = from.components().count();
        let common = from
            .components()
            .zip(target.components())
            .take_while(|(a, b)| a == b)
            .count();
        while from_components > common {
            up.push("..");
            from_components -= 1;
        }
        for component in target.components().skip(common) {
            up.push(component);
        }
        up
    }

    #[test]
    fn primary_workspace_is_not_linked() {
        let root = unique_temp_path("primary");
        create_primary_jj_workspace(&root);

        let space = jj_space_metadata(&root).expect("primary workspace detected");

        assert!(!space.is_linked_worktree);
        assert_eq!(
            space.key,
            std::fs::canonicalize(root.join(".jj").join("repo"))
                .unwrap()
                .display()
                .to_string()
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn secondary_workspace_shares_primarys_key() {
        let parent = unique_temp_path("secondary-parent");
        let primary_root = parent.join("main");
        let secondary_root = parent.join("child");
        std::fs::create_dir_all(&primary_root).expect("create primary root");
        std::fs::create_dir_all(&secondary_root).expect("create secondary root");
        create_primary_jj_workspace(&primary_root);
        create_secondary_jj_workspace(&secondary_root, &primary_root);

        let primary_space = jj_space_metadata(&primary_root).expect("primary detected");
        let secondary_space = jj_space_metadata(&secondary_root).expect("secondary detected");

        assert!(!primary_space.is_linked_worktree);
        assert!(secondary_space.is_linked_worktree);
        assert_eq!(primary_space.key, secondary_space.key);
        assert_eq!(primary_space.repo_root, secondary_space.repo_root);
        assert_ne!(primary_space.checkout_key, secondary_space.checkout_key);

        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn nested_cwd_resolves_to_workspace_root() {
        let root = unique_temp_path("nested");
        let nested = root.join("src").join("deep");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        create_primary_jj_workspace(&root);

        let space = jj_space_metadata(&nested).expect("workspace detected from nested cwd");

        assert_eq!(
            space.checkout_key,
            std::fs::canonicalize(&root).unwrap().display().to_string()
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn directory_without_jj_returns_none() {
        let root = unique_temp_path("no-jj");
        std::fs::create_dir_all(&root).expect("create dir");

        assert_eq!(jj_space_metadata(&root), None);

        std::fs::remove_dir_all(&root).ok();
    }
}
