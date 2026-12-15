//! Thin wrappers around the `git` CLI plus pure parsers for its machine-readable output.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Hash of the empty tree; used as diff base in repositories without commits.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Raw diff output beyond this many bytes is truncated.
const MAX_DIFF_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Repo {
    pub toplevel: PathBuf,
    pub common_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: Option<String>,
    /// Short branch name (without `refs/heads/`).
    pub branch: Option<String>,
    pub bare: bool,
    pub prunable: bool,
}

impl Worktree {
    pub fn label(&self) -> String {
        match (&self.branch, &self.head) {
            (Some(b), _) => b.clone(),
            (None, Some(h)) => format!("({})", &h[..h.len().min(7)]),
            (None, None) => self
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    Untracked,
    Conflicted,
}

impl FileStatus {
    pub fn letter(self) -> char {
        match self {
            FileStatus::Modified => 'M',
            FileStatus::Added => 'A',
            FileStatus::Deleted => 'D',
            FileStatus::Renamed => 'R',
            FileStatus::Copied => 'C',
            FileStatus::Untracked => '?',
            FileStatus::Conflicted => 'U',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    pub short: String,
    pub author: String,
    pub date: String,
    pub refs: String,
    pub parents: Vec<String>,
    pub subject: String,
}

impl Commit {
    /// Diff base for this commit: its first parent, or the empty tree for root commits.
    fn base(&self) -> &str {
        self.parents
            .first()
            .map(String::as_str)
            .unwrap_or(EMPTY_TREE)
    }
}

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=off", "-c", "color.ui=false"])
        // Never take index.lock: our own refreshes would otherwise trigger fs events in a loop.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C");
    cmd
}

/// Runs git and returns stdout. Exit codes listed in `ok_codes` count as success.
fn run(dir: &Path, args: &[&str], ok_codes: &[i32]) -> Result<Vec<u8>> {
    let out = command(dir)
        .args(args)
        .output()
        .context("failed to run git (is it installed?)")?;
    let code = out.status.code().unwrap_or(-1);
    if !ok_codes.contains(&code) {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("git {}: {}", args.first().unwrap_or(&""), err.trim());
    }
    Ok(out.stdout)
}

fn run_ok(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run(dir, args, &[0])
}

pub fn discover(cwd: &Path) -> Result<Repo> {
    let out = run_ok(
        cwd,
        &[
            "rev-parse",
            "--show-toplevel",
            "--path-format=absolute",
            "--git-common-dir",
        ],
    )
    .context("not inside a git repository")?;
    let s = String::from_utf8_lossy(&out);
    let mut lines = s.lines();
    let toplevel = lines.next().context("unexpected rev-parse output")?;
    let common = lines.next().context("unexpected rev-parse output")?;
    if toplevel.is_empty() {
        bail!("not inside a git work tree");
    }
    Ok(Repo {
        toplevel: PathBuf::from(toplevel),
        common_dir: PathBuf::from(common),
    })
}

pub fn list_worktrees(repo_dir: &Path) -> Result<Vec<Worktree>> {
    let out = run_ok(repo_dir, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktrees(&String::from_utf8_lossy(&out)))
}

/// Like [`list_worktrees`] for the git common dir `repo`, ignoring the repository environment
/// (`GIT_DIR` etc., e.g. inherited from a hook) that would otherwise override it.
pub fn list_worktrees_of(repo: &Path) -> Result<Vec<Worktree>> {
    let mut cmd = command(repo);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(var);
    }
    let out = cmd
        .args(["worktree", "list", "--porcelain"])
        .output()
        .context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "git worktree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_worktrees(&String::from_utf8_lossy(&out.stdout)))
}

pub fn parse_worktrees(s: &str) -> Vec<Worktree> {
    let mut result = Vec::new();
    let mut cur: Option<Worktree> = None;
    for line in s.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Some(wt) = cur.take()
                && !wt.bare
            {
                result.push(wt);
            }
            continue;
        }
        let (key, val) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                cur = Some(Worktree {
                    path: PathBuf::from(val),
                    head: None,
                    branch: None,
                    bare: false,
                    prunable: false,
                })
            }
            _ => {
                let Some(wt) = cur.as_mut() else { continue };
                match key {
                    "HEAD" => wt.head = Some(val.to_string()),
                    "branch" => {
                        wt.branch = Some(val.strip_prefix("refs/heads/").unwrap_or(val).to_string())
                    }
                    "bare" => wt.bare = true,
                    "prunable" => wt.prunable = true,
                    _ => {}
                }
            }
        }
    }
    result
}

pub fn status(wt: &Path) -> Result<Vec<FileChange>> {
    let out = run_ok(
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
        ],
    )?;
    Ok(parse_status(&out))
}

pub fn parse_status(out: &[u8]) -> Vec<FileChange> {
    let mut fields = out.split(|&b| b == 0).filter(|f| !f.is_empty());
    let mut result = Vec::new();
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (x, y) = (entry[0] as char, entry[1] as char);
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        let renamed = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        let old_path = if renamed {
            fields
                .next()
                .map(|p| String::from_utf8_lossy(p).into_owned())
        } else {
            None
        };
        let status = match (x, y) {
            ('!', '!') => continue,
            ('?', '?') => FileStatus::Untracked,
            ('D', 'D') | ('A', 'A') | ('U', _) | (_, 'U') => FileStatus::Conflicted,
            _ if x == 'D' || y == 'D' => FileStatus::Deleted,
            _ if x == 'R' || y == 'R' => FileStatus::Renamed,
            _ if x == 'C' || y == 'C' => FileStatus::Copied,
            _ if x == 'A' => FileStatus::Added,
            _ => FileStatus::Modified,
        };
        result.push(FileChange {
            path,
            old_path,
            status,
        });
    }
    result
}

pub fn has_head(wt: &Path) -> bool {
    run_ok(wt, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok()
}

/// The repository's default branch: `origin/HEAD` if set, else a local `main` or `master`.
pub fn default_branch(dir: &Path) -> Option<String> {
    if let Ok(out) = run_ok(
        dir,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    ) {
        let name = String::from_utf8_lossy(&out).trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }
    ["main", "master"]
        .into_iter()
        .find(|b| {
            run_ok(
                dir,
                &["rev-parse", "--verify", "-q", &format!("refs/heads/{b}")],
            )
            .is_ok()
        })
        .map(String::from)
}

/// The default branch together with the commit it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    pub name: String,
    pub sha: String,
}

pub fn resolve_base(dir: &Path) -> Option<Base> {
    let name = default_branch(dir)?;
    let out = run_ok(
        dir,
        &["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")],
    )
    .ok()?;
    let sha = String::from_utf8_lossy(&out).trim().to_string();
    Some(Base { name, sha })
}

/// Base to compare a worktree on `branch` against. `None` when HEAD is detached or the worktree
/// is on the default branch itself.
pub fn base_for<'a>(branch: Option<&str>, base: &'a str) -> Option<&'a str> {
    let current = branch?;
    // `origin/release/v2` tracks the local `release/v2`: strip only the remote name.
    let short_base = base.split_once('/').map_or(base, |(_, b)| b);
    (current != base && current != short_base).then_some(base)
}

/// Reads the git directory of a worktree: `.git` itself, or the `gitdir:` a linked worktree's
/// `.git` file points to. Plain file I/O, no git process.
pub fn gitdir(wt: &Path) -> Option<PathBuf> {
    let dot_git = wt.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let s = std::fs::read_to_string(&dot_git).ok()?;
    let dir = s.lines().next()?.strip_prefix("gitdir:")?.trim();
    Some(wt.join(dir))
}

/// Files that would conflict when merging the worktree's HEAD into its base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub base: String,
    pub files: Vec<String>,
}

/// Dry-run merge via `git merge-tree` (git >= 2.38; never touches the index or working tree).
/// Merges the commits `base_rev` and `head_rev`; `base` is the branch name for display.
/// `None` when clean; an error when git cannot tell (e.g. too old, or a transient failure).
pub fn conflicts_with_base(
    wt: &Path,
    base: &str,
    base_rev: &str,
    head_rev: &str,
) -> Result<Option<Conflict>> {
    let out = run(
        wt,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            base_rev,
            head_rev,
        ],
        &[0, 1],
    )?;
    let out = String::from_utf8_lossy(&out);
    // Exit code 1 means "conflicts" but also e.g. a bad revision; only the former prints a tree.
    let tree = out.lines().next().unwrap_or_default();
    if tree.is_empty() || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("git merge-tree: no result for {base}");
    }
    let files = parse_merge_tree(&out);
    Ok((!files.is_empty()).then(|| Conflict {
        base: base.to_string(),
        files,
    }))
}

/// Parses `merge-tree --write-tree --name-only` output: tree OID, conflicted paths, blank line, messages.
fn parse_merge_tree(out: &str) -> Vec<String> {
    let mut files: Vec<String> = out
        .lines()
        .skip(1)
        .take_while(|l| !l.is_empty())
        .map(String::from)
        .collect();
    files.dedup();
    files
}

/// Commits on HEAD, limited to those not on `base` when given.
pub fn log(wt: &Path, skip: usize, count: usize, base: Option<&str>) -> Result<Vec<Commit>> {
    let n = format!("-n{count}");
    let skip = format!("--skip={skip}");
    let mut args = vec![
        "log",
        &n,
        &skip,
        "--format=%H%x1f%h%x1f%an%x1f%ar%x1f%D%x1f%P%x1f%s%x1e",
    ];
    let range = base.map(|b| format!("{b}..HEAD"));
    if let Some(r) = &range {
        args.push(r);
    }
    match run_ok(wt, &args) {
        Ok(out) => Ok(parse_log(&String::from_utf8_lossy(&out))),
        // Only probe for an unborn HEAD when log fails, so the common case is one process.
        Err(_) if !has_head(wt) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub fn parse_log(s: &str) -> Vec<Commit> {
    s.split('\x1e')
        .map(|r| r.trim_start_matches('\n'))
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            let f: Vec<&str> = r.split('\x1f').collect();
            if f.len() < 7 {
                return None;
            }
            Some(Commit {
                sha: f[0].to_string(),
                short: f[1].to_string(),
                author: f[2].to_string(),
                date: f[3].to_string(),
                refs: f[4].to_string(),
                parents: f[5].split_whitespace().map(str::to_string).collect(),
                subject: f[6].to_string(),
            })
        })
        .collect()
}

pub fn commit_files(wt: &Path, commit: &Commit) -> Result<Vec<FileChange>> {
    let out = run_ok(
        wt,
        &[
            "diff",
            "--no-ext-diff",
            "-M",
            "--name-status",
            "-z",
            commit.base(),
            &commit.sha,
        ],
    )?;
    Ok(parse_name_status(&out))
}

/// Everything the worktree changes since it forked from `base`, committed or not, and the merge
/// base it is compared with.
pub fn branch_files(wt: &Path, base: &str) -> Result<(String, Vec<FileChange>)> {
    let out = run(wt, &["merge-base", base, "HEAD"], &[0, 1])?;
    let merge_base = String::from_utf8_lossy(&out).trim().to_string();
    if merge_base.is_empty() {
        bail!("no common history with {base}");
    }
    let args = [
        "diff",
        "--no-ext-diff",
        "-M",
        "--name-status",
        "-z",
        &merge_base,
    ];
    // The diff leaves out untracked files and doesn't tell conflicted ones apart.
    let mut files = status(wt)?;
    files.retain(|f| matches!(f.status, FileStatus::Untracked | FileStatus::Conflicted));
    files.extend(parse_name_status(&run_ok(wt, &args)?));
    let mut seen = HashSet::new();
    files.retain(|f| seen.insert(f.path.clone()));
    Ok((merge_base, files))
}

pub fn parse_name_status(out: &[u8]) -> Vec<FileChange> {
    let mut fields = out
        .split(|&b| b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| String::from_utf8_lossy(f).into_owned());
    let mut result = Vec::new();
    while let Some(code) = fields.next() {
        let Some(first) = fields.next() else { break };
        let status = match code.chars().next() {
            Some('A') => FileStatus::Added,
            Some('D') => FileStatus::Deleted,
            Some('R') => FileStatus::Renamed,
            Some('C') => FileStatus::Copied,
            Some('U') => FileStatus::Conflicted,
            _ => FileStatus::Modified,
        };
        if matches!(status, FileStatus::Renamed | FileStatus::Copied) {
            let Some(new) = fields.next() else { break };
            result.push(FileChange {
                path: new,
                old_path: Some(first),
                status,
            });
        } else {
            result.push(FileChange {
                path: first,
                old_path: None,
                status,
            });
        }
    }
    result
}

fn pathspec(file: &FileChange) -> Vec<&str> {
    let mut v = vec!["--", file.path.as_str()];
    if let Some(old) = &file.old_path {
        v.push(old);
    }
    v
}

/// Commits searched for the lines of a committed working tree comment.
const MAX_HISTORY: usize = 50;

fn cap(mut out: Vec<u8>) -> String {
    let truncated = out.len() > MAX_DIFF_BYTES;
    out.truncate(MAX_DIFF_BYTES);
    let mut s = String::from_utf8_lossy(&out).into_owned();
    if truncated {
        s.push_str("\n\\ [diff truncated]\n");
    }
    s
}

/// Diff of one file from `rev` to the working tree; `HEAD` gives its uncommitted changes
/// (staged + unstaged).
pub fn working_diff(wt: &Path, rev: &str, file: &FileChange) -> Result<String> {
    if file.status == FileStatus::Untracked {
        let out = run(
            wt,
            &[
                "diff",
                "--no-ext-diff",
                "--no-index",
                "--",
                "/dev/null",
                &file.path,
            ],
            &[0, 1],
        )?;
        return Ok(cap(out));
    }
    let diff = |base| {
        let mut args = vec!["diff", "--no-ext-diff", "-M", base];
        args.extend(pathspec(file));
        run_ok(wt, &args)
    };
    match diff(rev) {
        Ok(out) => Ok(cap(out)),
        Err(_) if !has_head(wt) => Ok(cap(diff(EMPTY_TREE)?)),
        Err(e) => Err(e),
    }
}

pub fn commit_diff(wt: &Path, commit: &Commit, file: &FileChange) -> Result<String> {
    let mut args = vec!["diff", "--no-ext-diff", "-M", commit.base(), &commit.sha];
    args.extend(pathspec(file));
    Ok(cap(run_ok(wt, &args)?))
}

/// The first `MAX_HISTORY` commits in `since..HEAD` (and not on `exclude`) touching `file`,
/// oldest first, each with its patch for `file` (capped like other diffs).
pub fn file_history(
    wt: &Path,
    since: &str,
    exclude: Option<&str>,
    file: &str,
) -> Result<Vec<(String, String)>> {
    let range = format!("{since}..HEAD");
    let not = exclude.map(|e| format!("^{e}"));
    let mut args = vec!["rev-list", "--reverse", &range];
    args.extend(not.as_deref());
    args.extend(["--", file]);
    let out = run_ok(wt, &args)?;
    let out = String::from_utf8_lossy(&out);
    let shas: Vec<&str> = out.split_whitespace().take(MAX_HISTORY).collect();
    if shas.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "log",
        "--no-walk=unsorted",
        "--no-ext-diff",
        "-p",
        "--format=%x1e%H",
    ];
    args.extend(&shas);
    args.extend(["--", file]);
    Ok(parse_history(&cap(run_ok(wt, &args)?)))
}

/// Whether `commit` is reachable from HEAD; `None` when it doesn't exist (any more).
pub fn in_history(wt: &Path, commit: &str) -> Result<Option<bool>> {
    let obj = format!("{commit}^{{commit}}");
    if run(wt, &["rev-parse", "--verify", "--quiet", &obj], &[0, 1])?.is_empty() {
        return Ok(None);
    }
    let out = command(wt)
        .args(["merge-base", "--is-ancestor", commit, "HEAD"])
        .output()
        .context("failed to run git (is it installed?)")?;
    match out.status.code() {
        Some(0) => Ok(Some(true)),
        Some(1) => Ok(Some(false)),
        _ => bail!(
            "git merge-base: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Most recent entries of the checked-out branch's reflog that `in_branch_reflog` reads.
const MAX_REFLOG: usize = 200;

/// Whether `commit` was on the checked-out branch at some point: reachable from one of the
/// (recent) entries of its reflog, as after a rebase, amend or reset of the branch. False on a
/// detached HEAD (a bisect, a checkout of a commit, a rebase in progress) and for commits of
/// other branches.
pub fn in_branch_reflog(wt: &Path, commit: &str) -> Result<bool> {
    let out = run(wt, &["symbolic-ref", "-q", "HEAD"], &[0, 1])?;
    let branch = String::from_utf8_lossy(&out).trim().to_string();
    if branch.is_empty() {
        return Ok(false);
    }
    let max = MAX_REFLOG.to_string();
    let out = run_ok(wt, &["log", "-g", "-n", &max, "--format=%H", &branch])?;
    let out = String::from_utf8_lossy(&out);
    let mut seen = std::collections::HashSet::new();
    let entries: Vec<String> = out
        .split_whitespace()
        .filter(|sha| seen.insert(*sha))
        .map(|sha| format!("^{sha}"))
        .collect();
    if entries.is_empty() {
        return Ok(false);
    }
    // Nothing left of `commit` once the entries' histories are excluded: one contains it.
    let mut args = vec!["rev-list", "-n1", commit];
    args.extend(entries.iter().map(String::as_str));
    Ok(run_ok(wt, &args)?.trim_ascii().is_empty())
}

/// Best common ancestor of `commit` and HEAD; `None` when they share no history.
pub fn merge_base(wt: &Path, commit: &str) -> Result<Option<String>> {
    let out = run(wt, &["merge-base", commit, "HEAD"], &[0, 1])?;
    let sha = String::from_utf8_lossy(&out).trim().to_string();
    Ok((!sha.is_empty()).then_some(sha))
}

/// The patch of `commit` for `file` (capped like other diffs); root commits against the
/// empty tree.
pub fn file_patch(wt: &Path, commit: &str, file: &str) -> Result<String> {
    let args = [
        "diff-tree",
        "-p",
        "--root",
        "--no-commit-id",
        "--no-ext-diff",
        commit,
        "--",
        file,
    ];
    Ok(cap(run_ok(wt, &args)?))
}

fn parse_history(s: &str) -> Vec<(String, String)> {
    s.split('\x1e')
        .filter_map(|r| {
            let (sha, patch) = r.split_once('\n').unwrap_or((r, ""));
            let sha = sha.trim();
            (!sha.is_empty()).then(|| (sha.to_string(), patch.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_history() {
        let h = parse_history("\x1eaaa\n\ndiff --git a/f b/f\n+x\n\x1ebbb\n");
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].0, "aaa");
        assert!(h[0].1.contains("+x"));
        assert_eq!(h[1], ("bbb".to_string(), String::new()));
    }

    #[test]
    fn parses_worktree_porcelain() {
        let s = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\n\
                 worktree /repo/wt\nHEAD def1234567\ndetached\n\n\
                 worktree /bare\nbare\n\n\
                 worktree /gone\nHEAD 123\nbranch refs/heads/feat/x\nprunable gitdir file points to non-existent location\n";
        let wts = parse_worktrees(s);
        assert_eq!(wts.len(), 3);
        assert_eq!(wts[0].label(), "main");
        assert_eq!(wts[1].label(), "(def1234)");
        assert_eq!(wts[2].branch.as_deref(), Some("feat/x"));
        assert!(wts[2].prunable);
    }

    #[test]
    fn parses_status_z() {
        let out = b" M src/a.rs\0R  new name.rs\0old name.rs\0?? \xc3\xa4.txt\0D  gone\0UU conflict\0!! ignored\0";
        let s = parse_status(out);
        assert_eq!(s.len(), 5);
        assert_eq!(s[0].status, FileStatus::Modified);
        assert_eq!(s[1].path, "new name.rs");
        assert_eq!(s[1].old_path.as_deref(), Some("old name.rs"));
        assert_eq!(s[1].status, FileStatus::Renamed);
        assert_eq!(s[2].path, "ä.txt");
        assert_eq!(s[2].status, FileStatus::Untracked);
        assert_eq!(s[3].status, FileStatus::Deleted);
        assert_eq!(s[4].status, FileStatus::Conflicted);
    }

    #[test]
    fn parses_name_status_z() {
        let out = b"M\0a.rs\0R087\0old.rs\0new.rs\0A\0b c.rs\0";
        let s = parse_name_status(out);
        assert_eq!(s.len(), 3);
        assert_eq!(s[1].path, "new.rs");
        assert_eq!(s[1].old_path.as_deref(), Some("old.rs"));
        assert_eq!(s[2].path, "b c.rs");
        assert_eq!(s[2].status, FileStatus::Added);
    }

    fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    #[test]
    fn parses_merge_tree() {
        assert!(parse_merge_tree("abc123\n").is_empty());
        assert_eq!(
            parse_merge_tree(
                "abc123\na.txt\nb/c.txt\nb/c.txt\n\nAuto-merging a.txt\nCONFLICT (content)\n"
            ),
            vec!["a.txt", "b/c.txt"]
        );
    }

    #[test]
    fn detects_conflicts_with_default_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        sh(&main, &["init", "-q", "-b", "master"]);
        std::fs::write(main.join("a.txt"), "one\n").unwrap();
        std::fs::write(main.join("b.txt"), "b\n").unwrap();
        sh(&main, &["add", "."]);
        sh(&main, &["commit", "-q", "-m", "first"]);
        let wt = tmp.path().join("wt");
        sh(
            &main,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        );

        let base = resolve_base(&main).unwrap();
        assert_eq!(base.name, "master");
        assert_eq!(base.sha.len(), 40);

        std::fs::write(wt.join("a.txt"), "feat\n").unwrap();
        sh(&wt, &["commit", "-q", "-am", "feat change"]);
        let check = |rev: &str| conflicts_with_base(&wt, "master", rev, "HEAD");
        assert_eq!(check(&base.sha).unwrap(), None);
        assert!(check("no-such-branch").is_err());

        std::fs::write(main.join("a.txt"), "master\n").unwrap();
        sh(&main, &["commit", "-q", "-am", "master change"]);
        let moved = resolve_base(&main).unwrap();
        assert_ne!(moved.sha, base.sha);
        // The exact commits are merged, not whatever the branch points at now.
        assert_eq!(check(&base.sha).unwrap(), None);
        let c = check(&moved.sha).unwrap().unwrap();
        assert_eq!(c.base, "master");
        assert_eq!(c.files, vec!["a.txt"]);

        let gd = gitdir(&wt).unwrap();
        assert!(gd.ends_with("worktrees/wt"), "{gd:?}");
        assert!(gitdir(&main).unwrap().ends_with(".git"));
    }

    #[test]
    fn lists_all_changes_since_base() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        sh(&main, &["init", "-q", "-b", "main"]);
        let write = |dir: &Path, f: &str, s: &str| std::fs::write(dir.join(f), s).unwrap();
        for f in ["both", "committed", "conflict", "edited", "main-only"] {
            write(&main, f, &format!("{f}\n"));
        }
        write(&main, "old", "rename me\nplease\nlots of content\n");
        sh(&main, &["add", "."]);
        sh(&main, &["commit", "-q", "-m", "first"]);
        let fork = resolve_base(&main).unwrap().sha;
        let wt = tmp.path().join("wt");
        let wt_arg = wt.to_str().unwrap();
        sh(&main, &["worktree", "add", "-q", "-b", "feat", wt_arg]);
        write(&main, "main-only", "moved on\n");
        write(&main, "conflict", "main\n");
        sh(&main, &["commit", "-q", "-am", "main moves on"]);

        write(&wt, "both", "both\none\n");
        write(&wt, "committed", "changed\n");
        sh(&wt, &["mv", "old", "new"]);
        sh(&wt, &["commit", "-q", "-am", "feat"]);
        write(&wt, "both", "both\none\ntwo\n");
        write(&wt, "edited", "changed\n");
        write(&wt, "untracked", "hello\n");

        let list = || {
            let (merge_base, mut files) = branch_files(&wt, "main").unwrap();
            assert_eq!(merge_base, fork);
            files.sort_by(|a, b| a.path.cmp(&b.path));
            files
        };
        let files = list();
        let got: Vec<(&str, char)> = files
            .iter()
            .map(|f| (f.path.as_str(), f.status.letter()))
            .collect();
        let expected = [
            ("both", 'M'),
            ("committed", 'M'),
            ("edited", 'M'),
            ("new", 'R'),
            ("untracked", '?'),
        ];
        assert_eq!(got, expected);
        // Committed and uncommitted changes in one diff.
        let diff = working_diff(&wt, &fork, &files[0]).unwrap();
        assert!(diff.contains("+one\n+two"), "{diff}");
        assert!(
            working_diff(&wt, &fork, &files[4])
                .unwrap()
                .contains("+hello")
        );

        // Conflicted files are listed once.
        write(&wt, "conflict", "feat\n");
        sh(&wt, &["add", "conflict"]);
        sh(&wt, &["commit", "-q", "-m", "conflicting", "conflict"]);
        sh(&main, &["checkout", "-q", "-b", "other", &fork]);
        write(&main, "conflict", "other\n");
        sh(&main, &["commit", "-q", "-am", "other"]);
        let merge = command(&wt)
            .args(["-c", "user.name=T", "-c", "user.email=t@t"])
            .args(["merge", "-q", "other"])
            .output()
            .unwrap();
        assert!(!merge.status.success());
        let files = list();
        let conflict: Vec<_> = files.iter().filter(|f| f.path == "conflict").collect();
        assert_eq!(conflict.len(), 1);
        assert_eq!(conflict[0].status, FileStatus::Conflicted);

        assert!(branch_files(&wt, "no-such-branch").is_err());
    }

    #[test]
    fn picks_base_for_branch() {
        assert_eq!(base_for(Some("feat"), "main"), Some("main"));
        assert_eq!(base_for(Some("main"), "main"), None);
        assert_eq!(base_for(Some("main"), "origin/main"), None);
        assert_eq!(base_for(Some("feat"), "origin/main"), Some("origin/main"));
        assert_eq!(base_for(Some("release/v2"), "origin/release/v2"), None);
        assert_eq!(
            base_for(Some("v2"), "origin/release/v2"),
            Some("origin/release/v2")
        );
        assert_eq!(base_for(None, "main"), None);
    }

    #[test]
    fn against_real_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        sh(&main, &["init", "-q", "-b", "main"]);

        // Repo without commits: worktree diff falls back to the empty tree.
        std::fs::write(main.join("a.txt"), "one\ntwo\n").unwrap();
        sh(&main, &["add", "a.txt"]);
        assert!(log(&main, 0, 10, None).unwrap().is_empty());
        let st = status(&main).unwrap();
        assert_eq!(st[0].status, FileStatus::Added);
        assert!(
            working_diff(&main, "HEAD", &st[0])
                .unwrap()
                .contains("+one")
        );

        std::fs::write(main.join("gone.txt"), "x\n").unwrap();
        std::fs::write(main.join("old.txt"), "rename me\nplease\nlots of content\n").unwrap();
        sh(&main, &["add", "."]);
        sh(&main, &["commit", "-q", "-m", "first"]);
        let wt2 = tmp.path().join("wt 2");
        sh(
            &main,
            &["worktree", "add", "-q", "-b", "feat", wt2.to_str().unwrap()],
        );

        std::fs::write(main.join("a.txt"), "one\nTWO\n").unwrap();
        std::fs::write(main.join("new file.txt"), "hello\n").unwrap();
        std::fs::remove_file(main.join("gone.txt")).unwrap();
        sh(&main, &["mv", "old.txt", "renamed.txt"]);

        let repo = discover(&main).unwrap();
        let wts = list_worktrees(&repo.toplevel).unwrap();
        assert_eq!(wts.len(), 2);
        assert_eq!(wts[1].branch.as_deref(), Some("feat"));
        assert!(wts[1].path.ends_with("wt 2"));

        let mut st = status(&main).unwrap();
        st.sort_by(|a, b| a.path.cmp(&b.path));
        let summary: Vec<_> = st.iter().map(|c| (c.path.as_str(), c.status)).collect();
        assert_eq!(
            summary,
            vec![
                ("a.txt", FileStatus::Modified),
                ("gone.txt", FileStatus::Deleted),
                ("new file.txt", FileStatus::Untracked),
                ("renamed.txt", FileStatus::Renamed),
            ]
        );
        let d = working_diff(&main, "HEAD", &st[0]).unwrap();
        assert!(d.contains("-two") && d.contains("+TWO"));
        assert!(
            working_diff(&main, "HEAD", &st[2])
                .unwrap()
                .contains("+hello")
        );
        assert!(
            working_diff(&main, "HEAD", &st[3])
                .unwrap()
                .contains("rename from old.txt")
        );
        assert!(status(&wt2).unwrap().is_empty());

        sh(&main, &["commit", "-q", "-am", "second"]);
        let commits = log(&main, 0, 10, None).unwrap();
        assert_eq!(
            commits
                .iter()
                .map(|c| c.subject.as_str())
                .collect::<Vec<_>>(),
            vec!["second", "first"]
        );
        let files = commit_files(&main, &commits[0]).unwrap();
        assert!(
            files.iter().any(
                |f| f.status == FileStatus::Renamed && f.old_path.as_deref() == Some("old.txt")
            )
        );
        let a = files.iter().find(|f| f.path == "a.txt").unwrap();
        assert!(commit_diff(&main, &commits[0], a).unwrap().contains("+TWO"));
        // Root commit diffs against the empty tree.
        let root_files = commit_files(&main, &commits[1]).unwrap();
        assert_eq!(root_files.len(), 3);
        assert_eq!(log(&main, 1, 10, None).unwrap().len(), 1);
    }

    #[test]
    fn log_is_scoped_to_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        sh(&main, &["init", "-q", "-b", "main"]);
        for m in ["one", "two"] {
            sh(&main, &["commit", "-q", "--allow-empty", "-m", m]);
        }
        assert_eq!(default_branch(&main).as_deref(), Some("main"));
        let feat = tmp.path().join("feat");
        sh(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                feat.to_str().unwrap(),
            ],
        );
        assert!(log(&feat, 0, 10, Some("main")).unwrap().is_empty());
        sh(&feat, &["commit", "-q", "--allow-empty", "-m", "on feat"]);

        let feat_log = log(&feat, 0, 10, Some("main")).unwrap();
        assert_eq!(feat_log.len(), 1);
        assert_eq!(feat_log[0].subject, "on feat");
        assert_eq!(log(&main, 0, 10, None).unwrap().len(), 2);
    }

    #[test]
    fn parses_log() {
        let s = "aaa\x1fa\x1fAlice\x1f2 hours ago\x1fHEAD -> main\x1fppp qqq\x1fMerge it\x1e\n\
                 bbb\x1fb\x1fBob\x1f3 days ago\x1f\x1f\x1froot\x1e\n";
        let c = parse_log(s);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].parents, vec!["ppp", "qqq"]);
        assert_eq!(c[0].base(), "ppp");
        assert_eq!(c[1].base(), EMPTY_TREE);
        assert_eq!(c[1].subject, "root");
    }
}
