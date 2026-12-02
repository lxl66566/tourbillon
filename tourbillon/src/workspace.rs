//! The workspace-root discovery scoping the history cache, and the
//! best-effort git checkout annotation of a run.

use crate::history;

/// Best-effort git checkout annotation of the workspace root `root`
/// (DESIGN section 6.3): the branch and commit of `.git/HEAD` and the
/// ref it names, through the `gitdir:` pointer of a linked worktree.
/// Informational only, never part of any key. The caller passes the
/// same root it opened the history with, so the root is discovered
/// (and any warning printed) once per run.
pub(crate) fn git_annotation(root: &std::path::Path) -> Option<history::GitFacts> {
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

/// Workspace root, scoping the machine-local history cache: the
/// nearest ancestor of the cwd whose `Cargo.toml` declares a
/// `[workspace]` table; when no ancestor does, the nearest ancestor
/// with any `Cargo.toml` (the crate root — cargo's implicit-workspace
/// semantics, stable from any launch directory and one store per
/// project, so single-crate projects need no `[workspace]` stanza);
/// the start directory itself, with a warning, when no manifest exists
/// at all — a bare invocation has no stable scoping directory closer
/// than where the user launched it.
pub(crate) fn workspace_root() -> std::path::PathBuf {
    let dir = std::env::current_dir().unwrap_or_else(|err| {
        eprintln!("warning: cannot resolve the cwd, using `.`: {err}");
        std::path::PathBuf::from(".")
    });
    workspace_root_at(dir)
}

/// [`workspace_root`] walking from an explicit start directory; test
/// seam.
fn workspace_root_at(start: std::path::PathBuf) -> std::path::PathBuf {
    let mut dir = start.clone();
    // First manifest found while walking up is the nearest one.
    let mut crate_root: Option<std::path::PathBuf> = None;
    loop {
        if let Ok(manifest) = std::fs::read_to_string(dir.join("Cargo.toml"))
            && manifest
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace]"))
        {
            return dir;
        }
        if dir.join("Cargo.toml").is_file() {
            crate_root.get_or_insert_with(|| dir.clone());
        }
        if !dir.pop() {
            return crate_root.unwrap_or_else(|| {
                eprintln!(
                    "warning: no Cargo.toml ancestor found; the cwd (`{}`) scopes the history \
                     cache — launch from a stable directory or cached results drift to a new key",
                    start.display()
                );
                start
            });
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
        let facts = git_annotation(&root).expect("plain checkout annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // A packed ref resolves when the loose file is gone.
        std::fs::remove_file(git.join("refs/heads/feature")).expect("remove loose ref");
        assert_eq!(
            git_annotation(&root).map(|facts| facts.branch),
            None,
            "a packed-only ref has no branch name to resolve without the common dir"
        );
        std::fs::write(
            git.join("packed-refs"),
            "0123456789abcdef0123456789abcdef01234567 refs/heads/feature\n",
        )
        .expect("packed refs");
        let facts = git_annotation(&root).expect("packed ref annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // A detached HEAD carries the commit id and no branch.
        std::fs::write(
            git.join("HEAD"),
            "fedcba0987654321fedcba0987654321fedcba09\n",
        )
        .expect("detached HEAD");
        let facts = git_annotation(&root).expect("detached HEAD annotated");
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
        let facts = git_annotation(&worktree).expect("linked worktree annotated");
        assert_eq!(facts.branch.as_deref(), Some("feature"));
        assert_eq!(facts.commit, "0123456789abcdef0123456789abcdef01234567");
        // No checkout at all: no annotation, never an error.
        let bare = root.join("bare");
        std::fs::create_dir_all(&bare).expect("bare dir");
        assert_eq!(git_annotation(&bare), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_root_picks_workspace_then_crate_root_then_start() {
        let root = std::env::temp_dir().join(format!("tourbillon-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // A workspace member: the `[workspace]` root wins over nearer
        // member manifests.
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("member/sub")).expect("create member");
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\n").expect("workspace manifest");
        std::fs::write(ws.join("member/Cargo.toml"), "[package]\n").expect("member manifest");
        assert_eq!(workspace_root_at(ws.join("member/sub")), ws);
        assert_eq!(workspace_root_at(ws.join("member")), ws);
        // A single crate: no `[workspace]` anywhere, the crate root (the
        // nearest manifest, not an outer one) scopes the cache.
        let crate_dir = root.join("crate");
        std::fs::create_dir_all(crate_dir.join("sub")).expect("create crate");
        std::fs::write(crate_dir.join("Cargo.toml"), "[package]\n").expect("crate manifest");
        assert_eq!(workspace_root_at(crate_dir.join("sub")), crate_dir);
        std::fs::create_dir_all(crate_dir.join("nested")).expect("create nested crate");
        std::fs::write(crate_dir.join("nested/Cargo.toml"), "[package]\n")
            .expect("nested manifest");
        assert_eq!(
            workspace_root_at(crate_dir.join("nested")),
            crate_dir.join("nested")
        );
        // No manifest anywhere up the tree: the start directory itself.
        let bare = root.join("bare");
        std::fs::create_dir_all(bare.join("sub")).expect("create bare");
        assert_eq!(workspace_root_at(bare.join("sub")), bare.join("sub"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
