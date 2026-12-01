//! The workspace-root discovery scoping the history cache, and the
//! best-effort git checkout annotation of a run.

use crate::history;

/// Best-effort git checkout annotation of the workspace root (DESIGN
/// section 6.3): the branch and commit of `.git/HEAD` and the ref it
/// names, through the `gitdir:` pointer of a linked worktree.
/// Informational only, never part of any key.
pub(crate) fn git_annotation() -> Option<history::GitFacts> {
    git_annotation_at(&workspace_root())
}

/// [`git_annotation`] against an explicit root; test seam.
fn git_annotation_at(root: &std::path::Path) -> Option<history::GitFacts> {
    let dotgit = root.join(".git");
    let gitdir = if dotgit.is_dir() {
        dotgit
    } else {
        let pointer = std::fs::read_to_string(&dotgit).ok()?;
        let gitdir = pointer.trim().strip_prefix("gitdir:")?.trim();
        let gitdir = std::path::PathBuf::from(gitdir);
        if gitdir.is_absolute() { gitdir } else { root.join(gitdir) }
    };
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    let head = head.trim();
    let (branch, commit) = if let Some(reference) = head.strip_prefix("ref: ") {
        let branch = reference.strip_prefix("refs/heads/").map(str::to_owned);
        let commit = read_git_ref(&gitdir, reference)?;
        (branch, commit)
    } else {
        // Detached HEAD: the id itself.
        (None, head.to_owned())
    };
    (!commit.is_empty()).then_some(history::GitFacts { branch, commit })
}

/// The commit id a `.git/HEAD` ref names: the loose ref file first, then
/// `packed-refs`. Linked worktrees keep most refs in the main
/// repository, so the common dir (two levels above the worktree
/// gitdir) is the second lookup.
fn read_git_ref(gitdir: &std::path::Path, reference: &str) -> Option<String> {
    let common = gitdir
        .ancestors()
        .nth(2)
        .map_or_else(|| gitdir.to_path_buf(), std::path::Path::to_path_buf);
    for base in [gitdir, common.as_path()] {
        if let Ok(commit) = std::fs::read_to_string(base.join(reference)) {
            return Some(commit.trim().to_owned());
        }
        if let Ok(packed) = std::fs::read_to_string(base.join("packed-refs"))
            && let Some(commit) = packed.lines().find_map(|line| {
                let (commit, name) = line.split_once(' ')?;
                (name.trim() == reference).then(|| commit.trim().to_owned())
            })
        {
            return Some(commit);
        }
    }
    None
}

/// Workspace root: the nearest ancestor directory of the cwd whose
/// `Cargo.toml` declares a `[workspace]` table; the cwd itself when none
/// does. Used to scope the machine-local history cache.
pub(crate) fn workspace_root() -> std::path::PathBuf {
    let mut dir = std::env::current_dir().unwrap_or_else(|err| {
        eprintln!("warning: cannot resolve the cwd, using `.`: {err}");
        std::path::PathBuf::from(".")
    });
    loop {
        if let Ok(manifest) = std::fs::read_to_string(dir.join("Cargo.toml"))
            && manifest
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace]"))
        {
            return dir;
        }
        if !dir.pop() {
            eprintln!(
                "warning: no `[workspace]` ancestor found; the cwd (`{}`) scopes the history \
                 cache — launch from a stable directory or cached results drift to a new key",
                dir.display()
            );
            return dir;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_annotation_reads_branch_commit_worktrees_and_detached_heads() {
        let root = std::env::temp_dir().join(format!("tourbillon-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // A plain checkout: HEAD names a loose branch ref.
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).expect("create git dir");
        std::fs::write(git.join("HEAD"), "ref: refs/heads/feature\n").expect("HEAD");
        std::fs::write(
            git.join("refs/heads/feature"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("ref");
        let facts = git_annotation_at(&root).expect("plain checkout annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // A packed ref resolves when the loose file is gone.
        std::fs::remove_file(git.join("refs/heads/feature")).expect("remove loose ref");
        assert_eq!(
            git_annotation_at(&root).map(|facts| facts.branch),
            None,
            "a packed-only ref has no branch name to resolve without the common dir"
        );
        std::fs::write(
            git.join("packed-refs"),
            "0123456789abcdef0123456789abcdef01234567 refs/heads/feature\n",
        )
        .expect("packed refs");
        let facts = git_annotation_at(&root).expect("packed ref annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // A detached HEAD carries the commit id and no branch.
        std::fs::write(
            git.join("HEAD"),
            "fedcba0987654321fedcba0987654321fedcba09\n",
        )
        .expect("detached HEAD");
        let facts = git_annotation_at(&root).expect("detached HEAD annotated");
        assert_eq!(facts.branch, None);
        assert_eq!(facts.commit, "fedcba0987654321fedcba0987654321fedcba09");
        // A linked worktree: `.git` is a `gitdir:` pointer, and the loose
        // ref lives in the main repository's common dir.
        let main_root = root.join("main");
        let main_git = main_root.join(".git");
        let worktree = root.join("wt");
        std::fs::create_dir_all(main_git.join("refs/heads")).expect("main git dir");
        std::fs::create_dir_all(&worktree).expect("worktree dir");
        let wt_git = main_git.join("worktrees").join("feature-wt");
        std::fs::create_dir_all(&wt_git).expect("worktree git dir");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .expect("worktree pointer");
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/feature\n").expect("HEAD");
        std::fs::write(
            main_git.join("refs/heads/feature"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("main ref");
        let facts = git_annotation_at(&worktree).expect("linked worktree annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // No checkout at all: no annotation, never an error.
        let bare = root.join("bare");
        std::fs::create_dir_all(&bare).expect("bare dir");
        assert_eq!(git_annotation_at(&bare), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
