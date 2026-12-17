use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{AppError, AppResult};
use crate::fsattr;
use crate::messages;
use crate::proc::{run_git, run_git_ok, run_git_stdin};

#[derive(Debug, Serialize, Clone)]
pub struct RepoInfo {
    pub repo_path: String,
    pub repo_slug: String,
    pub branch: String,
    pub lockable_ok: bool,
    /// Whether .gitignore keeps SolidWorks temp files and OS litter out.
    pub ignore_ok: bool,
}

#[derive(Debug, Serialize)]
pub struct AppState {
    pub repo: Option<RepoInfo>,
    pub signed_in: bool,
    pub username: Option<String>,
    pub git_ok: bool,
    pub lfs_ok: bool,
    pub lfs_version: Option<String>,
}

pub fn parse_slug_from_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.split("github.com/").nth(1))?;
    let slug = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = slug.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

const PROBE_TIMEOUT_SECS: u64 = 30;
const PROBE_ATTEMPTS: usize = 3;
const PROBE_BACKOFF_MS: u64 = 400;

async fn probe_version(cwd: &Path, args: &[&str]) -> Option<String> {
    for attempt in 0..PROBE_ATTEMPTS {
        match run_git(cwd, args, PROBE_TIMEOUT_SECS).await {
            Ok(out) if out.ok() => return Some(out.stdout.trim().to_string()),
            Ok(_) => return None,
            Err(_) if attempt + 1 < PROBE_ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(PROBE_BACKOFF_MS)).await;
            }
            Err(_) => return None,
        }
    }
    None
}

// pub async fn preflight(cwd: &Path) -> (bool, bool, Option<String>) {
//     let git_ok = run_git(cwd, &["--version"], 10)
//         .await
//         .map(|o| o.ok())
//         .unwrap_or(false);
//     let lfs = run_git(cwd, &["lfs", "version"], 10).await;
//     match lfs {
//         Ok(o) if o.ok() => {
//             ensure_lfs_filters(cwd).await;
//             (git_ok, true, Some(o.stdout.trim().to_string()))
//         }
//         _ => (git_ok, false, None),
//     }
// }
pub async fn preflight(cwd: &Path) -> (bool, bool, Option<String>) {
    let git_ok = probe_version(cwd, &["--version"]).await.is_some();
    match probe_version(cwd, &["lfs", "version"]).await {
        Some(version) => {
            // Having the git-lfs binary is not enough: without the global
            // filters, clones produce 130 byte pointer files instead of CAD
            // data. Idempotent, so it is safe on every launch.
            ensure_lfs_filters(cwd).await;
            (git_ok, true, Some(version))
        }
        None => (git_ok, false, None),
    }
}

pub async fn ensure_lfs_filters(cwd: &Path) {
    let configured = run_git(cwd, &["config", "--get", "filter.lfs.process"], 10)
        .await
        .map(|o| o.ok() && !o.stdout.trim().is_empty())
        .unwrap_or(false);
    if !configured {
        let _ = run_git(cwd, &["lfs", "install", "--skip-repo"], 30).await;
    }
}

/// Ask git-lfs to keep lockable files read-only until they are locked
async fn set_lockable_readonly(root: &Path) {
    for attempt in 0..3 {
        let out = match run_git(
            root,
            &["config", "--local", "lfs.setlockablereadonly", "true"],
            15,
        )
        .await
        {
            Ok(out) => out,
            Err(_) => return,
        };
        if out.ok() {
            return;
        }
        // another git holds config.lock; it's usually gone in a moment
        let contended = out.stderr.contains("could not lock config file");
        if contended && attempt < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            continue;
        }
        crate::logger::warn(format!(
            "could not turn on lfs.setlockablereadonly: {}{}",
            out.stderr.trim(),
            if contended {
                format!(
                    ". Files may not go read-only until this is set. If no git is running, {} is left over from one that was stopped and can be deleted.",
                    root.join(".git/config.lock").display()
                )
            } else {
                String::new()
            }
        ));
        return;
    }
}

pub async fn validate_repo(path: &str) -> AppResult<RepoInfo> {
    let p = PathBuf::from(path);
    if !p.is_dir() {
        return Err(AppError::new("REPO", messages::folder_not_found(path)));
    }

    let toplevel = match run_git(&p, &["rev-parse", "--show-toplevel"], 15).await {
        Ok(out) => out,
        Err(_) => run_git(&p, &["rev-parse", "--show-toplevel"], 45).await?,
    };
    if !toplevel.ok() {
        return Err(AppError::new("REPO", messages::NOT_A_REPO));
    }
    let root = PathBuf::from(toplevel.stdout.trim());

    // `lockable` may be missing on branches created before the LFS locking
    // setup. That's a warning for the UI, not a reason to reject the repo.
    let attrs = root.join(".gitattributes");
    let lockable_ok = std::fs::read_to_string(&attrs)
        .map(|s| s.contains("lockable"))
        .unwrap_or(false);

    // Same deal for branches set up before .gitignore came along: the UI
    // offers the one-click setup, which appends what is missing.
    let ignore = std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    let ignore_ok = missing_ignore_entries(&ignore).is_empty();

    let remote = run_git(&root, &["remote", "get-url", "origin"], 15).await?;
    if !remote.ok() {
        return Err(AppError::new("REPO", messages::NO_ORIGIN_REMOTE));
    }
    let remote_url = remote.stdout.trim().to_string();
    let slug = parse_slug_from_remote(&remote_url).ok_or_else(|| {
        AppError::new("REPO", messages::not_a_github_remote(&remote_url))
    })?;

    // read first: it's set once, so most starts have nothing to write
    let already_set = run_git(
        &root,
        &["config", "--local", "--get", "lfs.setlockablereadonly"],
        15,
    )
    .await
    .map(|out| out.ok() && out.stdout.trim() == "true")
    .unwrap_or(false);
    if !already_set {
        set_lockable_readonly(&root).await;
    }

    // A repo cloned before the filters existed holds pointer files; checkout
    // rebuilds them from the local cache without touching the network.
    ensure_lfs_filters(&root).await;
    let _ = run_git(&root, &["lfs", "checkout"], 120).await;

    // Best effort. A repo without origin/<branch> just stays untracked until
    // its first push (push_now uses `push -u`).
    let _ = heal_upstream(&root).await;

    let branch = run_git(&root, &["branch", "--show-current"], 15).await?;
    let branch = branch.stdout.trim().to_string();
    let branch = if branch.is_empty() {
        "(detached)".to_string()
    } else {
        branch
    };

    Ok(RepoInfo {
        repo_path: root.to_string_lossy().into_owned(),
        repo_slug: slug,
        branch,
        lockable_ok,
        ignore_ok,
    })
}

#[derive(Debug, Serialize, Clone)]
pub struct RepoStatus {
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    /// Tracked files with uncommitted modifications.
    pub dirty: Vec<String>,
    /// New files git doesn't know about yet. Never block switching/pulling.
    pub untracked: Vec<String>,
    pub conflicted: Vec<String>,
}

/// SolidWorks writes `~$Foo.SLDPRT` companion files while a document is open.
/// They are transient junk, never to be treated as work worth saving or guarding
/// on. (Some got committed by hand before SolidLocker; they still show as dirty
/// until removed from the branch, but must not block switching or syncing.)
pub fn is_sw_temp(path: &str) -> bool {
    path.rsplit('/').next().unwrap_or(path).starts_with("~$")
}

pub fn parse_status_v2(stdout: &str) -> RepoStatus {
    let mut status = RepoStatus {
        branch: String::new(),
        upstream: None,
        ahead: 0,
        behind: 0,
        dirty: Vec::new(),
        untracked: Vec::new(),
        conflicted: Vec::new(),
    };

    let mut fields = stdout.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = fields.next() {
        if let Some(rest) = entry.strip_prefix("# branch.head ") {
            status.branch = rest.to_string();
        } else if let Some(rest) = entry.strip_prefix("# branch.upstream ") {
            status.upstream = Some(rest.to_string());
        } else if let Some(rest) = entry.strip_prefix("# branch.ab ") {
            for part in rest.split(' ') {
                if let Some(n) = part.strip_prefix('+') {
                    status.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = part.strip_prefix('-') {
                    status.behind = n.parse().unwrap_or(0);
                }
            }
        } else if entry.starts_with("1 ") {
            if let Some(path) = entry.splitn(9, ' ').nth(8) {
                status.dirty.push(path.to_string());
            }
        } else if entry.starts_with("2 ") {
            if let Some(path) = entry.splitn(10, ' ').nth(9) {
                status.dirty.push(path.to_string());
            }
            fields.next();
        } else if entry.starts_with("u ") {
            if let Some(path) = entry.splitn(11, ' ').nth(10) {
                status.conflicted.push(path.to_string());
            }
        } else if let Some(path) = entry.strip_prefix("? ") {
            status.untracked.push(path.to_string());
        }
    }
    status
}

const STATUS_ARGS: &[&str] = &[
    "status",
    "--porcelain=v2",
    "--branch",
    "-z",
    "--untracked-files=all",
];

fn worktree_only_changes(stdout: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for entry in stdout.split('\0').filter(|s| !s.is_empty()) {
        let Some(rest) = entry.strip_prefix("1 ") else {
            continue;
        };
        // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
        let cols: Vec<&str> = rest.splitn(8, ' ').collect();
        if cols.len() < 8 || cols[0] != ".M" {
            continue;
        }
        found.push((cols[7].to_string(), cols[5].to_string()));
    }
    found
}

/// A CAD file the locking rules cover is a ~130 byte pointer in history.
/// Anything bigger than this went in whole.
const POINTER_MAX_BYTES: u64 = 1024;

/// Files git swears are modified whose bytes on disk are already exactly the
/// bytes in the last commit.
///
/// It happens when a CAD file was committed before the locking rules covered
/// it: history holds the whole file, while today's rules say that same file
/// should be stored as a small pointer. The two can never agree, so the file
/// reads as edited forever, discarding rewrites the same bytes and changes
/// nothing, and switching branches stays blocked. Nobody touched the file, so
/// we treat these as clean.
async fn only_look_changed(root: &Path, candidates: &[(String, String)]) -> Vec<String> {
    if candidates.is_empty() {
        return Vec::new();
    }

    // Sizes narrow the field with one cheap call
    let mut args = vec!["ls-tree", "-l", "-z", "HEAD", "--"];
    args.extend(candidates.iter().map(|(path, _)| path.as_str()));
    let Ok(listing) = run_git(root, &args, 30).await else {
        return Vec::new();
    };
    if !listing.ok() {
        return Vec::new();
    }

    let mut suspects: Vec<&(String, String)> = Vec::new();
    for record in listing.stdout.split('\0').filter(|s| !s.is_empty()) {
        // <mode> <type> <object> <size>\t<path>
        let Some((meta, path)) = record.split_once('\t') else {
            continue;
        };
        let mut cols = meta.split_whitespace();
        let object = cols.nth(2).unwrap_or_default();
        let size: u64 = cols.next().unwrap_or_default().parse().unwrap_or(0);
        if size <= POINTER_MAX_BYTES {
            continue;
        }
        if let Some(hit) = candidates
            .iter()
            .find(|(p, head)| p == path && head == object)
        {
            suspects.push(hit);
        }
    }
    if suspects.is_empty() {
        return Vec::new();
    }

    // Hash the file on disk the way it was committed
    let mut args = vec!["hash-object", "--no-filters"];
    args.extend(suspects.iter().map(|(path, _)| path.as_str()));
    let Ok(hashed) = run_git(root, &args, 300).await else {
        return Vec::new();
    };
    if !hashed.ok() {
        return Vec::new();
    }
    hashed
        .stdout
        .lines()
        .zip(suspects.iter())
        .filter(|(line, (_, head))| line.trim() == head)
        .map(|(_, (path, _))| path.clone())
        .collect()
}

pub fn push_args(status: &RepoStatus) -> Vec<&'static str> {
    let its_own = format!("origin/{}", status.branch);
    match status.upstream.as_deref() {
        Some(up) if up == its_own => vec!["push"],
        _ => vec!["push", "-u", "origin", "HEAD"],
    }
}

pub async fn get_repo_status(root: &Path) -> AppResult<RepoStatus> {
    let out = run_git_ok(root, STATUS_ARGS, 30).await?;
    let mut status = parse_status_v2(&out.stdout);
    let illusions = only_look_changed(root, &worktree_only_changes(&out.stdout)).await;
    if !illusions.is_empty() {
        status.dirty.retain(|path| !illusions.contains(path));
    }
    Ok(status)
}

async fn blocked_only_by_illusions(root: &Path, stderr: &str) -> bool {
    // Untracked files are work that exists nowhere else. If they are what git
    // is guarding, forcing would delete them, so never do it.
    if stderr.contains("untracked working tree files") {
        return false;
    }
    let Ok(out) = run_git_ok(root, STATUS_ARGS, 30).await else {
        return false;
    };
    let status = parse_status_v2(&out.stdout);
    if !status.conflicted.is_empty() {
        return false;
    }
    let illusions = only_look_changed(root, &worktree_only_changes(&out.stdout)).await;
    if illusions.is_empty() {
        return false;
    }
    status
        .dirty
        .iter()
        .all(|path| illusions.contains(path) || is_sw_temp(path))
}

/// Take files that only look changed off disk so a merge can land, and say
/// which ones went. Nothing is lost: their bytes are already in the last
/// commit, and they are put back the moment the merge is done either way.
async fn clear_illusions(root: &Path) -> Vec<String> {
    let Ok(out) = run_git_ok(root, STATUS_ARGS, 30).await else {
        return Vec::new();
    };
    let mut cleared = Vec::new();
    for path in only_look_changed(root, &worktree_only_changes(&out.stdout)).await {
        let on_disk = root.join(&path);
        // Locked CAD files sit read-only, which would refuse the removal.
        let _ = fsattr::set_readonly(&on_disk, false);
        if std::fs::remove_file(&on_disk).is_ok() {
            cleared.push(path);
        }
    }
    cleared
}

/// Put back what `clear_illusions` took, one at a time so a file the merge
/// legitimately deleted can't stop the others from coming back.
async fn put_back_illusions(root: &Path, paths: &[String]) {
    for path in paths {
        let _ = run_git(root, &["checkout", "--", path.as_str()], 120).await;
    }
}

pub fn files_held_open(stderrs: &[&str]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for text in stderrs {
        for tail in text.split("unable to unlink old ").skip(1) {
            let Some(path) = tail
                .strip_prefix('\'')
                .and_then(|rest| rest.split('\'').next())
            else {
                continue;
            };
            if !path.is_empty() && !found.iter().any(|f| f == path) {
                found.push(path.to_string());
            }
        }
    }
    found
}

/// Run a merge, and when the only thing in its way is files that merely look
/// changed, move those aside and try once more. Whatever the merge decides,
/// the files come back: the version it wrote, or the one they had before.
pub async fn merge_past_illusions(
    root: &Path,
    args: &[&str],
    timeout_secs: u64,
) -> AppResult<crate::proc::GitOutput> {
    let first = run_git(root, args, timeout_secs).await?;
    if first.ok() || !first.stderr.contains("would be overwritten by merge") {
        return Ok(first);
    }
    let cleared = clear_illusions(root).await;
    if cleared.is_empty() {
        return Ok(first);
    }
    crate::logger::info(format!(
        "merge blocked by {} file(s) that only look changed; their bytes already match the commit, going through",
        cleared.len()
    ));
    let second = run_git(root, args, timeout_secs).await;
    put_back_illusions(root, &cleared).await;
    second
}

/// Heal a branch created without tracking info: if origin has a branch of the
/// same name, adopt it as upstream so the release guard and auto-sync can
/// reason about what's on GitHub. Runs at targeted moments (repo select,
/// branch switch) rather than on the status poll, because it writes repo config and
/// polling it spawned a doomed extra git process forever on local-only
/// branches. The branch is named explicitly so a racing switch can never
/// attach the upstream to the wrong branch.
pub async fn heal_upstream(root: &Path) -> AppResult<()> {
    let out = run_git_ok(
        root,
        &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=no"],
        30,
    )
    .await?;
    let status = parse_status_v2(&out.stdout);
    if status.upstream.is_some() || status.branch.is_empty() || status.branch == "(detached)" {
        return Ok(());
    }
    let remote_ref = format!("origin/{}", status.branch);
    let exists = run_git(root, &["rev-parse", "--verify", "--quiet", &remote_ref], 15).await?;
    if exists.ok() {
        let _ = run_git(
            root,
            &[
                "branch",
                &format!("--set-upstream-to={remote_ref}"),
                &status.branch,
            ],
            15,
        )
        .await?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct CommitFileChange {
    pub status: String,
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct CommitInfo {
    pub sha: String,
    pub author_name: String,
    pub author_email: String,
    pub date: String,
    pub message: String,
    pub body: String,
    pub files: Vec<CommitFileChange>,
}

pub fn parse_activity_log(stdout: &str) -> Vec<CommitInfo> {
    let mut commits = Vec::new();
    for record in stdout.split('\u{1e}') {
        let record = record.trim_matches(['\n', '\r']);
        if record.is_empty() {
            continue;
        }
        // Format: sha \x1f author \x1f email \x1f date \x1f full-message \x1f
        // followed by --name-status lines. The full message may span lines.
        let fields: Vec<&str> = record.splitn(6, '\u{1f}').collect();
        let [sha, author_name, author_email, date, full_message, rest] = fields[..] else {
            continue;
        };
        let full_message = full_message.trim();
        let (message, body) = match full_message.split_once('\n') {
            Some((subject, body)) => (subject.trim(), body.trim()),
            None => (full_message, ""),
        };

        let mut files = Vec::new();
        for line in rest.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            let Some((status, rest)) = line.split_once('\t') else {
                continue;
            };
            // Renames/copies list "old<TAB>new". Show the new name.
            let path = if status.starts_with('R') || status.starts_with('C') {
                rest.rsplit('\t').next().unwrap_or(rest)
            } else {
                rest
            };
            files.push(CommitFileChange {
                status: status.chars().next().unwrap_or('M').to_string(),
                path: path.to_string(),
            });
        }

        commits.push(CommitInfo {
            sha: sha.to_string(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            date: date.to_string(),
            message: message.to_string(),
            body: body.to_string(),
            files,
        });
    }
    commits
}

#[derive(Debug, Serialize)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

/// every branch, not just the checked-out one
pub async fn list_commit_identities(root: &Path) -> AppResult<Vec<CommitIdentity>> {
    let out = run_git(
        root,
        &["log", "--exclude=refs/remotes/origin/cutpilot-data", "--exclude=refs/heads/cutpilot-data", "--all", "-n", "2000", "--format=%an\u{1f}%ae"],
        30,
    )
    .await?;
    if !out.ok() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut identities = Vec::new();
    for line in out.stdout.lines() {
        let Some((name, email)) = line.split_once('\u{1f}') else {
            continue;
        };
        if seen.insert((name.to_string(), email.to_string())) {
            identities.push(CommitIdentity {
                name: name.to_string(),
                email: email.to_string(),
            });
        }
    }
    Ok(identities)
}

#[derive(Debug, Serialize)]
pub struct FileCommit {
    pub sha: String,
    pub message: String,
    pub author_name: String,
    pub author_email: String,
    pub date: String,
}

/// Newest first.
pub async fn file_history(root: &Path, rel: &str) -> AppResult<Vec<FileCommit>> {
    let out = run_git(
        root,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-n",
            "50",
            "--pretty=format:%H\u{1f}%s\u{1f}%an\u{1f}%ae\u{1f}%aI",
            "--",
            rel,
        ],
        30,
    )
    .await?;
    if !out.ok() {
        return Ok(Vec::new());
    }
    let mut commits = Vec::new();
    for line in out.stdout.lines() {
        let mut parts = line.splitn(5, '\u{1f}');
        let (Some(sha), Some(message), Some(author_name), Some(author_email), Some(date)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        commits.push(FileCommit {
            sha: sha.to_string(),
            message: message.to_string(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            date: date.to_string(),
        });
    }
    Ok(commits)
}

#[derive(Debug, Serialize)]
pub struct CommitStat {
    pub date: String,
    pub author_name: String,
    pub author_email: String,
    pub file_count: usize,
}

/// Lightweight commit history for charts: when, who, how many files. Covers
/// far more commits than the Activity list without carrying every path.
pub async fn commit_stats(root: &Path, limit: u32) -> AppResult<Vec<CommitStat>> {
    let count = format!("-n{limit}");
    let out = run_git(
        root,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            // Progress is about the whole project, not just the branch you
            // happen to have checked out.
            "--exclude=refs/remotes/origin/cutpilot-data",
            "--exclude=refs/heads/cutpilot-data",
            "--all",
            &count,
            "--pretty=format:\u{1e}%aI\u{1f}%an\u{1f}%ae",
            "--name-only",
        ],
        30,
    )
    .await?;
    if !out.ok() {
        return Ok(Vec::new());
    }
    let mut stats = Vec::new();
    for record in out.stdout.split('\u{1e}') {
        let record = record.trim_matches(['\n', '\r']);
        if record.is_empty() {
            continue;
        }
        let mut lines = record.lines();
        let Some(header) = lines.next() else { continue };
        let mut fields = header.splitn(3, '\u{1f}');
        let (Some(date), Some(author_name), Some(author_email)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let file_count = lines.filter(|l| !l.trim().is_empty()).count();
        stats.push(CommitStat {
            date: date.to_string(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            file_count,
        });
    }
    Ok(stats)
}

/// `all_branches` widens the log past the checked-out branch. The Activity
/// panel wants this branch's story; the Progress page wants the project's.
pub async fn get_activity(
    root: &Path,
    limit: u32,
    all_branches: bool,
) -> AppResult<Vec<CommitInfo>> {
    let count = format!("-n{limit}");
    let mut args = vec!["log"];
    if all_branches {
        args.extend(["--exclude=refs/remotes/origin/cutpilot-data", "--exclude=refs/heads/cutpilot-data", "--all"]);
    }
    args.extend([
        count.as_str(),
        "--pretty=format:\u{1e}%H\u{1f}%an\u{1f}%ae\u{1f}%aI\u{1f}%B\u{1f}",
        "--name-status",
    ]);
    let out = run_git(root, &args, 30).await?;
    if !out.ok() {
        // Empty repo or unborn branch. Just show nothing.
        return Ok(Vec::new());
    }
    Ok(parse_activity_log(&out.stdout))
}

/// Only what git currently calls untracked gets moved. Returns the folder.
pub async fn set_aside_untracked(root: &Path, files: Vec<String>) -> AppResult<String> {
    let status = get_repo_status(root).await?;
    let untracked: HashSet<String> = status.untracked.into_iter().collect();

    let repo_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo")
        .to_string();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup_dir = root
        .parent()
        .unwrap_or(root)
        .join(format!("{repo_name}-SetAside"))
        .join(stamp.to_string());

    for rel in &files {
        if !untracked.contains(rel) {
            return Err(AppError::new("INVALID", messages::refusing_to_move(rel)));
        }
    }

    for rel in &files {
        let from = root.join(rel);
        if !from.exists() {
            continue;
        }
        let to = backup_dir.join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&from, &to)?;
    }

    Ok(backup_dir.to_string_lossy().into_owned())
}

/// Clears stuck cross-branch leftovers, once SolidWorks release them
pub async fn extract_version(root: &Path, path: &str, sha: &str) -> AppResult<std::path::PathBuf> {
    let ext = std::path::Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dat".into());
    // `sha` may be a ref like origin/x; the slash would become a folder in the temp path
    let short: String = sha
        .chars()
        .take(12)
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let stem: String = path
        .rsplit('/')
        .next()
        .unwrap_or("file")
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let out_path = std::env::temp_dir().join(format!("solidlocker-{short}-{stem}.{ext}"));

    let bytes = cat_version_bytes(root, path, sha).await?;
    std::fs::write(&out_path, &bytes).map_err(|e| AppError::new("RESTORE", e.to_string()))?;
    Ok(out_path)
}

pub async fn cat_version_bytes(root: &Path, path: &str, sha: &str) -> AppResult<Vec<u8>> {
    let spec = format!("{sha}:{path}");
    let (ok, mut bytes, err) =
        crate::proc::run_git_bytes(root, &["show", &spec], None, 60).await?;
    if !ok {
        return Err(AppError::git(messages::could_not_read_old_version(
            err.trim(),
        )));
    }

    if bytes.starts_with(b"version https://git-lfs.github.com/spec/v1") {
        let (ok, content, err) =
            crate::proc::run_git_bytes(root, &["lfs", "smudge"], Some(&bytes), 300).await?;
        if !ok {
            return Err(AppError::git(messages::could_not_read_old_version(
                err.trim(),
            )));
        }
        bytes = content;
    }
    Ok(bytes)
}

pub async fn files_at_commit(root: &Path, sha: &str) -> AppResult<Vec<String>> {
    let out = run_git_ok(root, &["ls-tree", "-r", "--name-only", "-z", sha], 60).await?;
    Ok(out
        .stdout
        .split('\0')
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let lower = p.to_lowercase();
            lower.ends_with(".sldprt") || lower.ends_with(".sldasm") || lower.ends_with(".slddrw")
        })
        .map(|p| p.to_string())
        .collect())
}


#[allow(dead_code)]
#[derive(Debug, Serialize)]
pub struct UndoPlan {
    /// Changed or deleted by the commit; undoing puts them back.
    pub restore: Vec<String>,
    /// Added by the commit; undoing removes them.
    pub remove: Vec<String>,
    pub parent: String,
}

#[allow(dead_code)]
pub async fn plan_undo(root: &Path, sha: &str) -> AppResult<UndoPlan> {
    let parent = run_git(root, &["rev-parse", &format!("{sha}^")], 15).await?;
    if !parent.ok() {
        return Err(AppError::new("UNDO", messages::UNDO_NO_PARENT));
    }
    let parent = parent.stdout.trim().to_string();

    let out = run_git(
        root,
        &[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            &parent,
            sha,
        ],
        60,
    )
    .await?;
    if !out.ok() {
        return Err(AppError::git(out.stderr.trim().to_string()));
    }

    let mut restore = Vec::new();
    let mut remove = Vec::new();
    let mut fields = out.stdout.split('\0').filter(|f| !f.is_empty());
    while let Some(status) = fields.next() {
        let Some(path) = fields.next() else { break };
        match status.chars().next() {
            Some('A') => remove.push(path.to_string()),
            Some('M') | Some('D') | Some('T') => restore.push(path.to_string()),
            _ => {}
        }
    }
    restore.sort_by_key(|p| p.to_lowercase());
    remove.sort_by_key(|p| p.to_lowercase());
    Ok(UndoPlan {
        restore,
        remove,
        parent,
    })
}

#[allow(dead_code)]
pub async fn undo_change(root: &Path, plan: &UndoPlan) -> AppResult<()> {
    if !plan.restore.is_empty() {
        restore_version_files(root, &plan.restore, &plan.parent).await?;
    }
    for path in &plan.remove {
        let abs = root.join(path);
        if !abs.is_file() {
            continue;
        }
        // lockable files sit read-only; caller already checked the locks
        let _ = fsattr::set_readonly(&abs, false);
        if let Err(e) = std::fs::remove_file(&abs) {
            return Err(AppError::new(
                "UNDO",
                messages::could_not_remove_added(path, &e.to_string()),
            ));
        }
    }
    crate::logger::info(format!(
        "undid a change: {} file(s) put back, {} removed",
        plan.restore.len(),
        plan.remove.len()
    ));
    Ok(())
}

pub async fn restore_version_files(root: &Path, paths: &[String], sha: &str) -> AppResult<()> {
    if paths.is_empty() {
        return Err(AppError::new("INVALID", messages::NO_FILES_SELECTED));
    }
    let mut args: Vec<&str> = vec!["checkout", sha, "--"];
    args.extend(paths.iter().map(String::as_str));
    let out = run_git(root, &args, 600).await?;
    if out.ok() {
        Ok(())
    } else {
        Err(AppError::git(messages::could_not_restore_version(
            out.stderr.trim(),
        )))
    }
}

pub async fn branch_from_commit(root: &Path, name: &str, sha: &str) -> AppResult<SwitchResult> {
    crate::cutpilot::check_branch(name)?;
    let check = run_git(root, &["check-ref-format", "--branch", name], 15).await?;
    if !check.ok() {
        return Err(AppError::new("INVALID", messages::bad_branch_name(name)));
    }

    let status = get_repo_status(root).await?;
    let real_dirty = status.dirty.iter().any(|p| !is_sw_temp(p));
    if !status.conflicted.is_empty() || real_dirty {
        return Err(AppError::new("NEEDS_COMMIT", messages::SWITCH_NEEDS_COMMIT));
    }

    let prev_head = run_git(root, &["rev-parse", "HEAD"], 15)
        .await
        .ok()
        .filter(|out| out.ok())
        .map(|out| out.stdout.trim().to_string());

    // --no-track: inheriting the start point's upstream breaks pushing later (see push_args)
    let mut sw = run_git(root, &["switch", "-c", name, "--no-track", sha], 120).await?;
    if !sw.ok() && blocked_only_by_illusions(root, &sw.stderr).await {
        sw = run_git(root, &["switch", "--force", "-c", name, "--no-track", sha], 120).await?;
    }
    if !sw.ok() {
        return Err(AppError::git(messages::could_not_branch_off(
            name,
            sw.stderr.trim(),
        )));
    }
    crate::logger::info(format!("branched off {name} at {sha}"));

    // share it right away; best effort, offline just means push later
    let up = run_git(root, &["push", "-u", "origin", "HEAD"], 600).await;
    match up {
        Ok(out) if out.ok() => {
            crate::logger::info(format!("shared branch {name} on GitHub"));
        }
        Ok(out) => crate::logger::warn(format!(
            "branch {name} is not on GitHub yet: {}",
            crate::logger::one_line(out.stderr.trim(), 200)
        )),
        Err(e) => crate::logger::warn(format!("branch {name} is not on GitHub yet: {e}")),
    }

    Ok(finish_switch(root, prev_head.as_deref()).await)
}

/// A branch that starts from nothing: empty project, no history carried
/// over, locking rules written and shared right away. For starting a new
/// design line in the same repository.
pub async fn create_fresh_branch(root: &Path, name: &str) -> AppResult<InitLockableResult> {
    crate::cutpilot::check_branch(name)?;
    let check = run_git(root, &["check-ref-format", "--branch", name], 15).await?;
    if !check.ok() {
        return Err(AppError::new("INVALID", messages::bad_branch_name(name)));
    }
    let status = get_repo_status(root).await?;
    let real_dirty = status.dirty.iter().any(|p| !is_sw_temp(p));
    if !status.conflicted.is_empty() || real_dirty {
        return Err(AppError::new("NEEDS_COMMIT", messages::SWITCH_NEEDS_COMMIT));
    }

    // --orphan empties the working tree; every file stays safe on the
    // branches it came from.
    let sw = run_git(root, &["switch", "--orphan", name], 120).await?;
    if !sw.ok() {
        return Err(AppError::git(messages::could_not_branch_off(
            name,
            sw.stderr.trim(),
        )));
    }
    crate::logger::info(format!("created fresh branch {name}"));
    // first commit on the new line: the locking rules
    init_lockable(root).await
}

/// Park the whole working tree on an old commit so someone can look around
/// in SolidWorks. Nothing is committed from here; end_preview goes back.
pub async fn preview_commit(root: &Path, sha: &str) -> AppResult<String> {
    let status = get_repo_status(root).await?;
    let real_dirty = status.dirty.iter().any(|p| !is_sw_temp(p));
    if !status.conflicted.is_empty() || real_dirty {
        return Err(AppError::new("NEEDS_COMMIT", messages::SWITCH_NEEDS_COMMIT));
    }
    let from = status.branch.clone();

    let mut sw = run_git(root, &["switch", "--detach", sha], 300).await?;
    if !sw.ok() && blocked_only_by_illusions(root, &sw.stderr).await {
        sw = run_git(root, &["switch", "--force", "--detach", sha], 300).await?;
    }
    if !sw.ok() {
        return Err(AppError::git(messages::could_not_preview(sw.stderr.trim())));
    }
    // cold LFS cache means pointer files, which SolidWorks can't open
    let _ = run_git(root, &["lfs", "checkout"], 300).await;
    crate::logger::info(format!("previewing commit {sha} (was on {from})"));
    Ok(from)
}

/// Back from a preview to the branch the user was on.
pub async fn end_preview(root: &Path, branch: &str) -> AppResult<()> {
    let mut sw = run_git(root, &["switch", branch], 300).await?;
    // Coming back must never be a trap. A file that only looks changed would
    // otherwise strand the user on the old version with no way out.
    if !sw.ok() && blocked_only_by_illusions(root, &sw.stderr).await {
        crate::logger::info(
            "return blocked by files that only look changed; their bytes already match the commit, going through",
        );
        sw = run_git(root, &["switch", "--force", branch], 300).await?;
    }
    if !sw.ok() {
        return Err(AppError::git(messages::could_not_switch(branch)));
    }
    let _ = run_git(root, &["lfs", "checkout"], 300).await;
    crate::logger::info(format!("preview ended, back on {branch}"));
    Ok(())
}

/// The narrower branch-off: the new branch starts from TODAY's project, and
/// only the given files are set back to how they were at `sha`. The rest of
/// the project stays current.
pub async fn branch_from_commit_files(
    root: &Path,
    name: &str,
    sha: &str,
    paths: &[String],
) -> AppResult<()> {
    crate::cutpilot::check_branch(name)?;
    let check = run_git(root, &["check-ref-format", "--branch", name], 15).await?;
    if !check.ok() {
        return Err(AppError::new("INVALID", messages::bad_branch_name(name)));
    }

    let status = get_repo_status(root).await?;
    let real_dirty = status.dirty.iter().any(|p| !is_sw_temp(p));
    if !status.conflicted.is_empty() || real_dirty {
        return Err(AppError::new("NEEDS_COMMIT", messages::SWITCH_NEEDS_COMMIT));
    }
    let prev_branch = status.branch.clone();

    let sw = run_git(root, &["switch", "-c", name], 60).await?;
    if !sw.ok() {
        return Err(AppError::git(messages::could_not_branch_off(
            name,
            sw.stderr.trim(),
        )));
    }
    crate::logger::info(format!(
        "branched off {name} from the current tip, restoring {} file(s) from {sha}",
        paths.len()
    ));

    if let Err(e) = restore_version_files(root, paths, sha).await {
        // Nothing landed: go back and remove the empty branch so the failed
        // attempt leaves no trace.
        if !prev_branch.is_empty() && prev_branch != "(detached)" {
            let back = run_git(root, &["switch", &prev_branch], 60).await;
            if back.map(|o| o.ok()).unwrap_or(false) {
                let _ = run_git(root, &["branch", "-D", name], 30).await;
            }
        }
        return Err(e);
    }
    Ok(())
}

pub async fn restore_paths(root: &Path, files: Vec<String>) -> AppResult<()> {
    if files.is_empty() {
        return Ok(());
    }

    // The user just chose to throw these changes away. SolidWorks would both
    // block the restore (Windows won't replace a file it holds) and write its
    // open copies straight back afterwards, so close the affected documents
    // there first, without saving. Best effort: whatever stays held makes the
    // restore below fail with its own explanation.
    #[cfg(windows)]
    {
        let held: Vec<String> = crate::swrefs::solidworks_open_documents()
            .await
            .into_iter()
            .filter(|abs| {
                let abs_l = abs.replace('\\', "/").to_lowercase();
                files.iter().any(|rel| {
                    root.join(rel)
                        .to_string_lossy()
                        .replace('\\', "/")
                        .to_lowercase()
                        == abs_l
                })
            })
            .collect();
        if !held.is_empty() {
            crate::logger::info(format!(
                "discard: closing {} open document(s) in SolidWorks first",
                held.len()
            ));
            let _ = crate::swrefs::solidworks_close_documents(&held).await;
        }
    }

    // "Fix now" also clears the previous branch's leftovers, and those are
    // untracked here, so there is nothing to restore them to. They come off
    // disk instead. Their real copy is safe on the branch they belong to.
    let untracked: HashSet<String> = match get_repo_status(root).await {
        Ok(status) => status.untracked.into_iter().collect(),
        Err(_) => HashSet::new(),
    };
    let (leftovers, tracked): (Vec<String>, Vec<String>) =
        files.into_iter().partition(|p| untracked.contains(p));

    let mut held = Vec::new();
    for rel in &leftovers {
        let abs = root.join(rel);
        if !abs.exists() {
            continue;
        }
        let _ = fsattr::set_readonly(&abs, false);
        if std::fs::remove_file(&abs).is_err() {
            held.push(rel.clone());
        }
    }

    if tracked.is_empty() {
        return if held.is_empty() {
            Ok(())
        } else {
            Err(AppError::git(messages::could_not_fix_files(
                &messages::still_open_in_solidworks(&held),
            )))
        };
    }

    let mut args = vec!["restore", "--staged", "--worktree", "--"];
    args.extend(tracked.iter().map(String::as_str));
    let out = run_git(root, &args, 60).await?;
    if out.ok() && held.is_empty() {
        Ok(())
    } else if out.ok() {
        Err(AppError::git(messages::could_not_fix_files(
            &messages::still_open_in_solidworks(&held),
        )))
    } else {
        Err(AppError::git(messages::could_not_fix_files(
            out.stderr.trim(),
        )))
    }
}

pub fn repo_name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let name = trimmed.rsplit(['/', ':']).next()?;
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

pub async fn clone_repo(
    url: &str,
    dest_parent: &Path,
    mut on_progress: impl FnMut(String),
) -> AppResult<PathBuf> {
    let url = url.trim();
    if parse_slug_from_remote(url).is_none() {
        return Err(AppError::new("REPO", messages::NOT_A_GITHUB_URL));
    }
    let name = repo_name_from_url(url)
        .ok_or_else(|| AppError::new("REPO", messages::NO_REPO_NAME_IN_URL))?;
    let dest = dest_parent.join(&name);
    if dest.exists() {
        return Err(AppError::new("REPO", messages::clone_folder_exists(&name)));
    }

    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    // Filters must exist BEFORE cloning, or every CAD file arrives as a
    // pointer file that SolidWorks cannot open.
    ensure_lfs_filters(dest_parent).await;

    let git = crate::proc::resolved_git().await;
    crate::logger::info(format!("cloning {url} into {}", dest.display()));
    let mut cmd = tokio::process::Command::new(git);
    cmd.arg("clone")
        .arg("--progress")
        .arg(url)
        .arg(&dest)
        .current_dir(dest_parent)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AppError::new("REPO", messages::GIT_MISSING_FOR_CLONE)
        } else {
            AppError::new("SPAWN", format!("could not run git: {e}"))
        }
    })?;

    let mut stderr = child.stderr.take().expect("stderr piped");
    let mut buf = [0u8; 4096];
    let mut line = String::new();
    let mut tail: Vec<String> = Vec::new();
    loop {
        let n = stderr.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'\r' || b == b'\n' {
                let msg = line.trim().to_string();
                if !msg.is_empty() {
                    tail.push(msg.clone());
                    if tail.len() > 10 {
                        tail.remove(0);
                    }
                    on_progress(msg);
                }
                line.clear();
            } else {
                line.push(b as char);
            }
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|e| AppError::new("SPAWN", e.to_string()))?;
    if !status.success() {
        return Err(AppError::new(
            "REPO",
            format!("Clone failed: {}", tail.join(" · ")),
        ));
    }

    run_git_ok(
        &dest,
        &["config", "--local", "lfs.setlockablereadonly", "true"],
        15,
    )
    .await?;
    // Insurance: if the filters were installed only moments ago, some files
    // may still be pointers. A no-op when everything already arrived.
    on_progress("Getting the CAD files…".to_string());
    let _ = run_git(&dest, &["lfs", "pull"], 900).await;
    Ok(dest)
}

pub async fn remote_branches(root: &Path) -> AppResult<Vec<String>> {
    let out = run_git_ok(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/remotes/origin",
        ],
        30,
    )
    .await?;
    Ok(out
        .stdout
        .lines()
        .filter_map(|l| l.trim().strip_prefix("origin/"))
        .filter(|b| *b != "HEAD" && *b != crate::cutpilot::BRANCH && !b.is_empty())
        .map(String::from)
        .collect())
}

/// One line per team branch
#[derive(serde::Serialize)]
pub struct BranchSummary {
    pub name: String,
    pub last_commit_at: i64,
    pub author: String,
    pub subject: String,
    pub ahead: u32,
    pub behind: u32,
    pub is_default: bool,
    /// Unix seconds of the commit this branch forked off the default branch
    /// (the merge base). Zero when unknown or on the default itself.
    pub forked_at: i64,
}

pub async fn refresh_default_branch(root: &Path) {
    let out = run_git(root, &["remote", "set-head", "origin", "--auto"], 60).await;
    match out {
        Ok(o) if o.ok() => {
            // git only prints when it changed
            let said = o.stdout.trim();
            if !said.is_empty() {
                crate::logger::info(format!("default branch: {said}"));
            }
        }
        // offline; the last answer stands
        _ => {}
    }
}

pub async fn default_branch(root: &Path) -> String {
    if let Ok(out) = run_git(root, &["symbolic-ref", "refs/remotes/origin/HEAD"], 15).await {
        if out.ok() {
            if let Some(name) = out.stdout.trim().strip_prefix("refs/remotes/origin/") {
                if !name.is_empty() {
                    return name.to_string();
                    
                }
            }
        }
    }
    for candidate in ["main", "master"] {
        let refname = format!("refs/remotes/origin/{candidate}");
        if run_git(root, &["show-ref", "--verify", "--quiet", &refname], 15)
            .await
            .map(|o| o.ok())
            .unwrap_or(false)
        {
            return candidate.to_string();
        }
    }
    "main".to_string()
}

pub async fn delete_branch(root: &Path, name: &str) -> AppResult<()> {
    crate::cutpilot::check_branch(name)?;
    let default = default_branch(root).await;
    if name == default {
        return Err(AppError::new(
            "BRANCH",
            format!("{name} is the branch everything joins; it stays."),
        ));
    }
    let here = run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"], 15)
        .await
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
    if name == here {
        return Err(AppError::new(
            "BRANCH",
            format!("You are on {name}. Switch to another branch first, then delete it."),
        ));
    }
    let remote = format!("origin/{name}");
    let on_remote = run_git(root, &["rev-parse", "--verify", "--quiet", &remote], 15)
        .await
        .map(|o| o.ok())
        .unwrap_or(false);
    let tip = if on_remote { remote.clone() } else { name.to_string() };
    let target = format!("origin/{default}");
    let merged = run_git(root, &["merge-base", "--is-ancestor", &tip, &target], 30)
        .await
        .map(|o| o.ok())
        .unwrap_or(false);
    if !merged {
        return Err(AppError::new(
            "BRANCH",
            format!("{name} still has work that is not in {default}. Merge it first, or leave it."),
        ));
    }

    if on_remote {
        let out = run_git(root, &["push", "origin", "--delete", name], 120).await?;
        if !out.ok() && !out.stderr.contains("remote ref does not exist") {
            return Err(AppError::git(out.stderr.trim().to_string()));
        }
    }
    // -D: merged against origin/<default> was checked above; -d would compare
    // against the upstream instead
    let local = run_git(root, &["branch", "-D", name], 15).await?;
    if !local.ok() && !local.stderr.contains("not found") {
        return Err(AppError::git(local.stderr.trim().to_string()));
    }
    let _ = run_git(root, &["fetch", "--prune", "origin"], 120).await;
    crate::logger::info(format!("deleted branch {name}: everything on it was already in {default}"));
    Ok(())
}

pub async fn branch_overview(root: &Path) -> AppResult<Vec<BranchSummary>> {
    let default = default_branch(root).await;

    let out = run_git_ok(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(committerdate:unix)\t%(authorname)\t%(subject)",
            "refs/remotes/origin",
        ],
        30,
    )
    .await?;

    let mut branches = Vec::new();
    for line in out.stdout.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(refname), Some(when), Some(author)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let subject = parts.next().unwrap_or("").trim().to_string();
        let Some(name) = refname.trim().strip_prefix("origin/") else {
            continue;
        };
        if name.is_empty() || name == "HEAD" || name == crate::cutpilot::BRANCH {
            continue;
        }

        let is_default = name == default;
        // One rev-list per branch. Teams have a handful, not hundreds.
        let (ahead, behind) = if is_default {
            (0, 0)
        } else {
            let range = format!("origin/{default}...origin/{name}");
            match run_git(root, &["rev-list", "--left-right", "--count", &range], 20).await {
                Ok(counts) if counts.ok() => {
                    let mut it = counts.stdout.split_whitespace();
                    let behind = it.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                    let ahead = it.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                    (ahead, behind)
                }
                _ => (0, 0),                   // No common ancestor
            }
        };

        // When the branch forked: the merge base's commit date.
        let forked_at: i64 = if is_default {
            0
        } else {
            let base = run_git(
                root,
                &[
                    "merge-base",
                    &format!("origin/{default}"),
                    &format!("origin/{name}"),
                ],
                20,
            )
            .await;
            match base {
                Ok(o) if o.ok() => {
                    let sha = o.stdout.trim().to_string();
                    match run_git(root, &["show", "-s", "--format=%ct", &sha], 15).await {
                        Ok(d) if d.ok() => d.stdout.trim().parse().unwrap_or(0),
                        _ => 0,
                    }
                }
                _ => 0,
            }
        };

        branches.push(BranchSummary {
            name: name.to_string(),
            last_commit_at: when.trim().parse().unwrap_or(0),
            author: author.trim().to_string(),
            subject,
            forked_at,
            ahead,
            behind,
            is_default,
        });
    }

    branches.sort_by_key(|b| std::cmp::Reverse(b.last_commit_at));
    Ok(branches)
}

/// Reads already-fetched refs, so it is only as accurate as the last fetch.
pub async fn locate_paths_in_branches(
    root: &Path,
    paths: Vec<String>,
) -> AppResult<std::collections::HashMap<String, Vec<String>>> {
    let wanted: Vec<(String, String)> = paths
        .iter()
        .map(|p| (p.clone(), p.to_lowercase()))
        .collect();
    let mut result: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    for branch in remote_branches(root).await? {
        let tree = run_git(
            root,
            &[
                "ls-tree",
                "-r",
                "--name-only",
                "-z",
                &format!("origin/{branch}"),
            ],
            60,
        )
        .await?;
        if !tree.ok() {
            continue;
        }
        let files: std::collections::HashSet<String> = tree
            .stdout
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        for (original, lower) in &wanted {
            if files.contains(lower) {
                result.entry(original.clone()).or_default().push(branch.clone());
            }
        }
    }
    Ok(result)
}

#[derive(Debug, Default, Serialize)]
pub struct SwitchResult {
    /// Files still carrying the previous branch's content because a program
    /// (usually SolidWorks) had them open while git tried to swap them.
    /// Safe to restore: that content is committed on the branch we left.
    pub stuck_files: Vec<String>,
    /// Files that were written while the switch was running. Unsaved work,
    /// left exactly as it is. Never restore these.
    pub kept_files: Vec<String>,
}

/// Is the file on disk identical to the version in `commit`?
///
/// Compared with `git diff` rather than hashing the file, because the
/// committed blob of a CAD file is an LFS pointer: hashing the working copy
/// would compare megabytes of geometry against 130 bytes of pointer and
/// never match. `git diff` runs the clean filter and compares like for like.
async fn matches_commit(root: &Path, commit: &str, path: &str) -> bool {
    run_git(root, &["diff", "--quiet", commit, "--", path], 60)
        .await
        .map(|out| out.status == 0)
        .unwrap_or(false)
}

/// Whether a commit carries this path at all.
async fn path_in_commit(root: &Path, commit: &str, path: &str) -> bool {
    let spec = format!("{commit}:{path}");
    run_git(root, &["cat-file", "-e", &spec], 30)
        .await
        .map(|out| out.status == 0)
        .unwrap_or(false)
}

async fn sweep_leftovers(root: &Path, prev_head: &str) -> Vec<String> {
    let Ok(status) = get_repo_status(root).await else {
        return Vec::new();
    };
    let mut swept = 0;
    let mut stayed = Vec::new();
    for path in status.untracked {
        if is_sw_temp(&path) {
            continue;
        }
        if !path_in_commit(root, prev_head, &path).await {
            continue;
        }
        if !matches_commit(root, prev_head, &path).await {
            continue;
        }
        let abs = root.join(&path);
        // the read-only flag is what blocked git's removal
        let _ = fsattr::set_readonly(&abs, false);
        if std::fs::remove_file(&abs).is_ok() {
            swept += 1;
        } else {
            stayed.push(path);
        }
    }
    if swept > 0 {
        crate::logger::info(format!(
            "switch: cleared {swept} file(s) the previous branch left behind"
        ));
    }
    if !stayed.is_empty() {
        crate::logger::info(format!(
            "switch: {} file(s) the previous branch left behind are still held open",
            stayed.len()
        ));
    }
    stayed
}

pub async fn sweep_foreign_files(root: &Path) -> AppResult<Vec<String>> {
    let status = get_repo_status(root).await?;
    let loose: Vec<String> = status
        .untracked
        .into_iter()
        .filter(|p| !is_sw_temp(p))
        .collect();
    if loose.is_empty() {
        return Ok(Vec::new());
    }

    let refs = run_git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes/origin",
        ],
        60,
    )
    .await?;
    if !refs.ok() {
        return Ok(Vec::new());
    }
    let branches: Vec<&str> = refs.stdout.lines().map(str::trim).filter(|r| !r.is_empty() && *r != "refs/remotes/origin/cutpilot-data" && *r != "refs/heads/cutpilot-data").collect();
    if branches.is_empty() {
        return Ok(Vec::new());
    }

    let mut query = String::new();
    for path in &loose {
        for branch in &branches {
            query.push_str(branch);
            query.push(':');
            query.push_str(path);
            query.push('\n');
        }
    }
    let known = crate::proc::run_git_stdin(
        root,
        &["cat-file", "--batch-check=%(objectname)"],
        query.as_bytes(),
        120,
    )
    .await?;
    if !known.ok() {
        return Ok(Vec::new());
    }
    // one line per query, same order
    let answers: Vec<&str> = known.stdout.lines().map(str::trim).collect();

    let mut args = vec!["hash-object", "--"];
    args.extend(loose.iter().map(String::as_str));
    let on_disk = run_git(root, &args, 300).await?;
    if !on_disk.ok() {
        return Ok(Vec::new());
    }
    let disk: Vec<&str> = on_disk.stdout.lines().map(str::trim).collect();
    if disk.len() != loose.len() {
        return Ok(Vec::new());
    }

    let mut swept = Vec::new();
    for (i, path) in loose.iter().enumerate() {
        let mine = disk[i];
        let start = i * branches.len();
        let seen_in_a_branch = (start..start + branches.len())
            .filter_map(|k| answers.get(k))
            .any(|line| *line == mine);
        if !seen_in_a_branch {
            continue;
        }
        let abs = root.join(path);
        let _ = fsattr::set_readonly(&abs, false);
        if std::fs::remove_file(&abs).is_ok() {
            swept.push(path.clone());
        }
    }
    if !swept.is_empty() {
        crate::logger::info(format!(
            "tidy: cleared {} file(s) another branch had left in the folder",
            swept.len()
        ));
    }
    Ok(swept)
}

/// The switch guard requires a clean tree, so a dirty file right after a
/// successful switch is one of two things, and they must not be confused:
///
/// - A swap Windows blocked because SolidWorks held the file open. It still
///   holds the previous branch's committed bytes, so restoring it costs
///   nothing and puts the branch right.
/// - A file something wrote *during* the switch. That is unsaved work, and
///   restoring it would delete work with no undo and no warning.
///
/// Comparing against the commit we just left tells them apart. Anything that
/// is not a verbatim copy of the old branch is left alone and reported.
async fn finish_switch(root: &Path, prev_head: Option<&str>) -> SwitchResult {
    let _ = heal_upstream(root).await;
    let left_behind = match prev_head {
        Some(head) => sweep_leftovers(root, head).await,
        None => Vec::new(),
    };
    let real_dirty = |s: RepoStatus| -> Vec<String> {
        s.dirty.into_iter().filter(|p| !is_sw_temp(p)).collect()
    };
    let dirty = match get_repo_status(root).await {
        Ok(s) => real_dirty(s),
        Err(_) => Vec::new(),
    };
    if dirty.is_empty() {
        return SwitchResult {
            stuck_files: left_behind,
            kept_files: Vec::new(),
        };
    }

    //     if !files.is_empty() {
    //         let mut args = vec!["restore", "--staged", "--worktree", "--"];
    //         args.extend(files.iter().map(String::as_str));
    //         let _ = run_git(root, &args, 60).await;
    //         files = match get_repo_status(root).await {
    //             Ok(s) => stuck(s),
    //             Err(_) => files,
    //         };
    //     }



    // TODO: one git diff per bad file one after another. Too slow if there are a bunch stuck, worth batching if anyone hits it
    let mut blocked = Vec::new();
    let mut kept = Vec::new();
    for path in dirty {
        // No commit to compare against means no way to prove the file is disposable, so keep it.
        match prev_head {
            Some(head) if matches_commit(root, head, &path).await => blocked.push(path),
            _ => kept.push(path),
        }
    }

    if !blocked.is_empty() {
        let mut args = vec!["restore", "--staged", "--worktree", "--"];
        args.extend(blocked.iter().map(String::as_str));
        let _ = run_git(root, &args, 60).await;
        // Whatever is still dirty is genuinely stuck: SolidWorks has not let
        // go of it yet, and the user has to close it before we can retry.
        if let Ok(s) = get_repo_status(root).await {
            let still = real_dirty(s);
            blocked.retain(|p| still.contains(p));
        }
    }

    // Both kinds are the same thing to the user: files that still say the
    // previous branch and want putting right.
    blocked.extend(left_behind);
    SwitchResult {
        stuck_files: blocked,
        kept_files: kept,
    }
}

/// Whether HEAD names this branch now. True after a checkout that moved HEAD
/// and then failed partway, false when git refused before touching anything.
async fn landed_on(root: &Path, name: &str) -> bool {
    run_git(root, &["rev-parse", "--abbrev-ref", "HEAD"], 15)
        .await
        .ok()
        .filter(|out| out.ok())
        .map(|out| out.stdout.trim() == name)
        .unwrap_or(false)
}

pub async fn switch_branch(root: &Path, name: &str) -> AppResult<SwitchResult> {
    crate::cutpilot::check_branch(name)?;
    let status = get_repo_status(root).await?;
    let real_dirty = status.dirty.iter().any(|p| !is_sw_temp(p));
    if !status.conflicted.is_empty() || real_dirty {
        return Err(AppError::new("NEEDS_COMMIT", messages::SWITCH_NEEDS_COMMIT));
    }

    // Tracked ~$ SolidWorks temp files (committed by hand before SolidLocker) go
    // dirty whenever SolidWorks opens/closes a document and would make git
    // refuse the switch. They are junk, so discard their local state up front.
    // Best effort: if SolidWorks holds one open the restore fails and the
    // switch error below explains itself.
    let junk_dirty: Vec<&str> = status
        .dirty
        .iter()
        .filter(|p| is_sw_temp(p))
        .map(String::as_str)
        .collect();
    if !junk_dirty.is_empty() {
        let mut args = vec!["restore", "--staged", "--worktree", "--"];
        args.extend(&junk_dirty);
        let _ = run_git(root, &args, 30).await;
    }

    // Refresh remote refs so new branches are switchable; tolerate offline.
    let _ = run_git(root, &["fetch", "origin"], 120).await;

    // Where we are standing right now. After the switch this is the only way
    // to tell a file git could not swap (still the old branch's bytes) from
    // one that was written while the switch ran (unsaved work).
    let prev_head = run_git(root, &["rev-parse", "HEAD"], 15)
        .await
        .ok()
        .filter(|out| out.ok())
        .map(|out| out.stdout.trim().to_string());

    let mut last_err = String::new();
    // Retry briefly: a background poll may hold the index lock for a moment.
    for _ in 0..3 {
        let sw = run_git(root, &["switch", name], 60).await?;
        if sw.ok() {
            return Ok(finish_switch(root, prev_head.as_deref()).await);
        }
        last_err = sw.stderr.trim().to_string();
        if last_err.contains("index.lock") {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            continue;
        }
        // Nothing to lose: everything in the way already matches the commit.
        if blocked_only_by_illusions(root, &last_err).await {
            crate::logger::info(
                "switch blocked by files that only look changed; their bytes already match the commit, going through",
            );
            let forced = run_git(root, &["switch", "--force", name], 60).await?;
            if forced.ok() {
                return Ok(finish_switch(root, prev_head.as_deref()).await);
            }
            last_err = forced.stderr.trim().to_string();
        }
        break;
    }

    // Git does not undo a checkout it could not finish. When Windows refuses
    // to replace a file SolidWorks holds open, git reports the error but HEAD
    // has already moved, leaving the folder a mix of two branches. Tidy that
    // up rather than hand back a raw git error and walk away from it.
    if landed_on(root, name).await {
        crate::logger::info(format!(
            "switch to {name} reported an error but HEAD moved; putting right what it left behind"
        ));
        return Ok(finish_switch(root, prev_head.as_deref()).await);
    }

    // Translate git's refusal into something a non-git user can act on.
    if last_err.contains("would be overwritten by checkout")
        || last_err.contains("would be overwritten by merge")
    {
        let files: Vec<String> = last_err
            .lines()
            .filter(|l| l.starts_with('\t') || l.starts_with("        "))
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        // Only untracked files can be set aside; a tracked file in this list
        // (e.g. a ~$ temp SolidWorks still holds open) needs different advice.
        let untracked: HashSet<&str> = status.untracked.iter().map(String::as_str).collect();
        let all_untracked = !files.is_empty() && files.iter().all(|f| untracked.contains(f.as_str()));
        if all_untracked {
            return Err(AppError::with_detail(
                "UNTRACKED_COLLISION",
                messages::untracked_collision(name),
                serde_json::json!({ "files": files, "branch": name }),
            ));
        }
        return Err(AppError::with_detail(
            "GIT",
            messages::files_block_switch(name, &files.join(", ")),
            serde_json::json!({ "files": files, "branch": name }),
        ));
    }

    // Fall back to explicit tracking only when the local branch doesn't exist
    // yet. Never for other failures, whose real error we must not mask.
    let branch_missing = last_err.contains("invalid reference")
        || last_err.contains("did not match any");
    if branch_missing {
        let remote_ref = format!("origin/{name}");
        let exists =
            run_git(root, &["rev-parse", "--verify", "--quiet", &remote_ref], 15).await?;
        if exists.ok() {
            let mut tracked = run_git(root, &["switch", "--track", &remote_ref], 60).await?;
            if !tracked.ok() && blocked_only_by_illusions(root, &tracked.stderr).await {
                tracked =
                    run_git(root, &["switch", "--force", "--track", &remote_ref], 60).await?;
            }
            if tracked.ok() {
                return Ok(finish_switch(root, prev_head.as_deref()).await);
            }
            if !tracked.stderr.trim().is_empty() {
                last_err = tracked.stderr.trim().to_string();
            }
        }
    }

    Err(AppError::git(if last_err.is_empty() {
        messages::could_not_switch(name)
    } else {
        last_err
    }))
}

#[derive(Debug, Serialize, Clone)]
pub struct FileEntry {
    pub rel_path: String,
    pub name: String,
    pub dir: String,
    pub size: u64,
    /// Newest commit touching the file, unix milliseconds; 0 when unknown.
    pub modified: u64,
    /// When the file was added to the project, unix milliseconds; 0 unknown.
    pub added: u64,
    pub writable: bool,
    /// False for a file that exists locally but has never been shared.
    pub tracked: bool,
    /// Deleted from disk, but the deletion has not been shared yet.
    pub deleted: bool,
    /// The locking rules cover this file, so it can be claimed.
    pub lockable: bool,
}

pub async fn list_lockable_files(root: &Path) -> AppResult<Vec<FileEntry>> {
    // Tracked files, plus new ones that are not shared yet (respecting
    // .gitignore) so a part someone just created still shows up.
    let ls = run_git_ok(
        root,
        &["ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        30,
    )
    .await?;
    let all_paths: Vec<&str> = ls
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .collect();
    if all_paths.is_empty() {
        return Ok(Vec::new());
    }

    let cached = run_git_ok(root, &["ls-files", "-z", "--cached"], 30).await?;
    let tracked_paths: HashSet<&str> = cached
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .collect();

    let stdin_data = all_paths.join("\0").into_bytes();
    let attr = run_git_stdin(
        root,
        &["check-attr", "--stdin", "-z", "lockable"],
        &stdin_data,
        30,
    )
    .await?;
    if attr.status != 0 {
        return Err(AppError::git(format!(
            "git check-attr failed: {}",
            attr.stderr.trim()
        )));
    }

    // "Last changed" = the newest commit touching the file. Filesystem mtimes
    // lie: every checkout, clone, or merge rewrites files and restamps them.
    let mut commit_times: HashMap<String, u64> = HashMap::new();
    let log = run_git(
        root,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-n",
            "1000",
            "--pretty=format:>%ct",
            "--name-only",
        ],
        30,
    )
    .await;
    if let Ok(out) = log {
        if out.ok() {
            let mut current: u64 = 0;
            for line in out.stdout.lines() {
                if let Some(ts) = line.strip_prefix('>') {
                    current = ts.trim().parse().unwrap_or(0);
                } else {
                    let p = line.trim();
                    if !p.is_empty() {
                        // Newest-first log: first sighting wins.
                        commit_times.entry(p.to_lowercase()).or_insert(current);
                    }
                }
            }
        }
    }

    // When was each file ADDED (newest add wins, for delete-and-re-add).
    let mut added_times: HashMap<String, u64> = HashMap::new();
    let log_added = run_git(
        root,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-n",
            "1000",
            "--diff-filter=A",
            "--pretty=format:>%ct",
            "--name-only",
        ],
        30,
    )
    .await;
    if let Ok(out) = log_added {
        if out.ok() {
            let mut current: u64 = 0;
            for line in out.stdout.lines() {
                if let Some(ts) = line.strip_prefix('>') {
                    current = ts.trim().parse().unwrap_or(0);
                } else {
                    let p = line.trim();
                    if !p.is_empty() {
                        added_times.entry(p.to_lowercase()).or_insert(current);
                    }
                }
            }
        }
    }

    let fields: Vec<&str> = attr.stdout.split('\0').collect();
    // Which paths the locking rules cover. Everything else in the folder is
    // listed too, marked as something nobody can hold. People keep exports and
    // spreadsheets beside their models and expect to see them.
    let mut lockable_paths: HashSet<&str> = HashSet::new();
    for chunk in fields.chunks(3) {
        let [path, attr_name, value] = chunk else {
            continue;
        };
        if *attr_name == "lockable" && *value == "set" {
            lockable_paths.insert(path);
        }
    }

    let mut files = Vec::new();
    for path in &all_paths {
        // Git's own plumbing is nobody's design work.
        if path.starts_with('.') || path.contains("/.") {
            continue;
        }
        let lockable = lockable_paths.contains(path);
        let rel_path = path.to_string();
        let name = rel_path
            .rsplit('/')
            .next()
            .unwrap_or(&rel_path)
            .to_string();
        if is_sw_temp(&name) {
            continue;
        }
        let dir = match rel_path.rfind('/') {
            Some(i) => rel_path[..i].to_string(),
            None => String::new(),
        };
        let abs = root.join(&rel_path);
        // A tracked file missing from disk was deleted but not shared yet.
        // Keep it listed and marked, so the deletion is visible rather than
        // just making the row disappear.
        let deleted = !abs.is_file();
        let size = std::fs::metadata(&abs).map(|m| m.len()).unwrap_or(0);
        let modified = commit_times
            .get(&rel_path.to_lowercase())
            .map(|t| t * 1000)
            .unwrap_or(0);
        let added = added_times
            .get(&rel_path.to_lowercase())
            .map(|t| t * 1000)
            .unwrap_or(0);
        let writable = fsattr::is_writable(&abs);
        let tracked = tracked_paths.contains(rel_path.as_str());
        files.push(FileEntry {
            rel_path,
            name,
            dir,
            size,
            modified,
            added,
            writable,
            tracked,
            deleted,
            lockable,
        });
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(files)
}

// ---- Commit graph  ----

#[derive(Debug, Serialize)]
pub struct GraphCommit {
    pub sha: String,
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    pub date: String,
    pub subject: String,
    /// Branch names pointing at this commit ("main", "origin/motor-mount").
    pub refs: Vec<String>,
    /// The rest of the message after the first line, when there is one.
    pub body: String,
    pub is_head: bool,
}

pub fn parse_graph_log(stdout: &str) -> Vec<GraphCommit> {
    let mut commits = Vec::new();
    for record in stdout.split('\u{1e}') {
        let record = record.trim_matches(['\n', '\r']);
        if record.is_empty() {
            continue;
        }
        let fields: Vec<&str> = record.splitn(8, '\u{1f}').collect();
        let [sha, parents, author_name, author_email, date, decorations, subject, body] =
            fields[..]
        else {
            continue;
        };
        let mut is_head = false;
        let mut refs = Vec::new();
        for d in decorations.split(", ").filter(|d| !d.is_empty()) {
            let d = d.trim();
            if let Some(target) = d.strip_prefix("HEAD -> ") {
                is_head = true;
                refs.push(target.to_string());
            } else if d == "HEAD" {
                is_head = true;
            } else if let Some(tag) = d.strip_prefix("tag: ") {
                refs.push(format!("🏷 {tag}"));
            } else if d != "origin/HEAD" {
                refs.push(d.to_string());
            }
        }
        commits.push(GraphCommit {
            sha: sha.to_string(),
            parents: parents.split_whitespace().map(str::to_string).collect(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            date: date.to_string(),
            subject: subject.trim().to_string(),
            body: body.trim().to_string(),
            refs,
            is_head,
        });
    }
    commits
}

/// Every branch's commits in topological order, newest first, for the
/// History page. Reads already-fetched refs.
pub async fn commit_graph(root: &Path, limit: usize) -> AppResult<Vec<GraphCommit>> {
    let n = limit.to_string();
    let out = run_git_ok(
        root,
        &[
            "log",
            "--exclude=cutpilot-data",
            "--branches",
            "--exclude=origin/cutpilot-data",
            "--remotes",
            "--topo-order",
            "-n",
            &n,
            "--format=%H\u{1f}%P\u{1f}%an\u{1f}%ae\u{1f}%aI\u{1f}%D\u{1f}%s\u{1f}%b\u{1e}",
        ],
        60,
    )
    .await?;
    Ok(parse_graph_log(&out.stdout))
}

/// What a single commit changed, fetched lazily when a commit is opened.
pub async fn commit_files(root: &Path, sha: &str) -> AppResult<Vec<CommitFileChange>> {
    let out = run_git_ok(
        root,
        &[
            "-c",
            "core.quotepath=false",
            "show",
            "--name-status",
            "--format=",
            sha,
        ],
        60,
    )
    .await?;
    let mut files = Vec::new();
    for line in out.stdout.lines() {
        let line = line.trim_end();
        let Some((status, rest)) = line.split_once('\t') else {
            continue;
        };
        let path = if status.starts_with('R') || status.starts_with('C') {
            rest.rsplit('\t').next().unwrap_or(rest)
        } else {
            rest
        };
        files.push(CommitFileChange {
            status: status.chars().next().unwrap_or('M').to_string(),
            path: path.to_string(),
        });
    }
    Ok(files)
}

// ---- Locking setup (.gitattributes) ----

const LOCKABLE_EXTENSIONS: [&str; 5] = ["sldprt", "sldasm", "slddrw", "stl", "3mf"];

/// SolidWorks ~$ temp files and the usual OS litter, none of which belong in
/// the project history.
const IGNORE_ENTRIES: [&str; 4] = ["~$*", ".DS_Store", "Thumbs.db", "desktop.ini"];

fn missing_ignore_entries(existing: &str) -> Vec<&'static str> {
    IGNORE_ENTRIES
        .iter()
        .filter(|e| !existing.lines().any(|l| l.trim() == **e))
        .copied()
        .collect()
}

#[derive(Debug, Serialize)]
pub struct InitLockableResult {
    /// Attribute patterns that were newly added (empty if all were present).
    pub added: Vec<String>,
    pub committed: bool,
    pub pushed: bool,
}

/// Makes the current branch lockable: SolidWorks files go through Git LFS and
/// carry the `lockable` attribute, which is what the whole locking model
/// hangs on. Idempotent, existing rules are left alone.
pub async fn init_lockable(root: &Path) -> AppResult<InitLockableResult> {
    let attrs_path = root.join(".gitattributes");
    let existing = std::fs::read_to_string(&attrs_path).unwrap_or_default();

    // Attribute patterns match case-sensitively, and SolidWorks saves both
    // spellings into the wild, so cover lower case and upper case.
    let mut added = Vec::new();
    let mut content = existing.clone();

    // Two branches that each ran this setup both edited .gitattributes and
    // .gitignore, and a later merge would collide on them. Union-merging
    // these files is safe (rules are one-per-line and duplicates are
    // harmless), so declare that and the collision never happens again.
    for file in [".gitattributes", ".gitignore"] {
        let union_ok = existing.lines().any(|l| {
            let mut parts = l.split_whitespace();
            parts.next() == Some(file) && l.contains("merge=union")
        });
        if !union_ok {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&format!("{file} merge=union\n"));
            added.push(file.to_string());
        }
    }

    for ext in LOCKABLE_EXTENSIONS {
        for pattern in [format!("*.{ext}"), format!("*.{}", ext.to_uppercase())] {
            let already = existing.lines().any(|l| {
                let mut parts = l.split_whitespace();
                parts.next() == Some(pattern.as_str()) && l.contains("lockable")
            });
            if !already {
                if !content.is_empty() && !content.ends_with('\n') {
                    content.push('\n');
                }
                content.push_str(&format!(
                    "{pattern} filter=lfs diff=lfs merge=lfs -text lockable\n"
                ));
                added.push(pattern);
            }
        }
    }

    // Keep SolidWorks temp files and OS litter out of the project history.
    // Whatever is already in .gitignore stays as it is; missing entries are
    // appended.
    let ignore_path = root.join(".gitignore");
    let ignore_existing = std::fs::read_to_string(&ignore_path).unwrap_or_default();
    let mut ignore_content = ignore_existing.clone();
    let ignore_added = missing_ignore_entries(&ignore_existing);
    for entry in &ignore_added {
        if !ignore_content.is_empty() && !ignore_content.ends_with('\n') {
            ignore_content.push('\n');
        }
        ignore_content.push_str(entry);
        ignore_content.push('\n');
    }

    if added.is_empty() && ignore_added.is_empty() {
        return Ok(InitLockableResult {
            added,
            committed: false,
            pushed: false,
        });
    }

    crate::logger::info(format!(
        "init_lockable: added {} attribute rule(s) and {} ignore entries",
        added.len(),
        ignore_added.len()
    ));

    let mut staged = Vec::new();
    if !added.is_empty() {
        std::fs::write(&attrs_path, &content).map_err(AppError::from)?;
        staged.push(".gitattributes");
    }
    if !ignore_added.is_empty() {
        std::fs::write(&ignore_path, &ignore_content).map_err(AppError::from)?;
        staged.push(".gitignore");
        if !added.iter().any(|a| a == ".gitignore") {
            added.push(".gitignore".to_string());
        }
    }

    let mut add_args = vec!["add", "--"];
    add_args.extend(&staged);
    run_git_ok(root, &add_args, 30).await?;
    let commit = run_git(
        root,
        &["commit", "-m", "Set up Git LFS locking and ignore rules (via SolidLocker)"],
        60,
    )
    .await?;
    let committed = commit.ok();

    // Locking rules only protect the team once they are on GitHub, but being
    // offline should not undo the local setup. Push is best effort.
    let pushed = if committed {
        let status = get_repo_status(root).await?;
        let args = push_args(&status);
        run_git(root, &args, 300)
            .await
            .map(|o| o.ok())
            .unwrap_or(false)
    } else {
        false
    };

    Ok(InitLockableResult {
        added,
        committed,
        pushed,
    })
}

#[cfg(test)]
mod tests {
    use super::files_held_open;
    use super::get_repo_status;
    use super::parse_activity_log;
    use super::parse_slug_from_remote;
    use super::merge_past_illusions;
    use super::sweep_foreign_files;
    use super::worktree_only_changes;

    fn git_in(root: &std::path::Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap()
    }

    #[test]
    fn names_the_file_solidworks_is_holding() {
        let held = "error: unable to unlink old 'Wings/Rib One.SLDPRT': Invalid argument
Filtering content: 100% (1/1), 200.00 KiB | 400.00 KiB/s, done.";
        let dirty = "error: Your local changes to the following files would be overwritten by merge:
	Wings/Rib Two.SLDPRT
Aborting";
        assert_eq!(
            files_held_open(&[held, dirty]),
            vec!["Wings/Rib One.SLDPRT".to_string()]
        );
        // The same file named twice is still one file to close.
        assert_eq!(files_held_open(&[held, held]).len(), 1);
        assert!(files_held_open(&[dirty]).is_empty());
    }

    /// Builds the situation that stranded a user: a CAD file committed whole,
    /// before the locking rules covered its extension. From then on git reads
    /// it as edited every time even though nobody opened it. None when this
    /// machine has no LFS, which is what makes the two copies disagree.
    fn repo_with_a_file_committed_before_the_rules(tag: &str) -> Option<std::path::PathBuf> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("solidlocker-{tag}-{stamp}"));
        std::fs::create_dir_all(&root).ok()?;
        git_in(&root, &["init", "-q", "-b", "main", "."]);
        git_in(&root, &["config", "user.email", "test@example.com"]);
        git_in(&root, &["config", "user.name", "Test"]);
        if !git_in(&root, &["lfs", "install", "--local"]).status.success() {
            let _ = std::fs::remove_dir_all(&root);
            return None;
        }

        let part = root.join("Wings/Rib One.SLDPRT");
        std::fs::create_dir_all(part.parent().unwrap()).ok()?;
        std::fs::write(&part, vec![7u8; 200_000]).ok()?;
        git_in(&root, &["add", "-A"]);
        git_in(&root, &["commit", "-qm", "part committed whole"]);
        // The rules arrive afterwards, as they did for the real repository.
        std::fs::write(
            root.join(".gitattributes"),
            "*.SLDPRT filter=lfs diff=lfs merge=lfs -text lockable\n",
        )
        .ok()?;
        git_in(&root, &["add", ".gitattributes"]);
        git_in(&root, &["commit", "-qm", "locking rules"]);
        Some(root)
    }

    #[tokio::test]
    async fn a_file_committed_before_the_rules_is_not_a_change() {
        let Some(root) = repo_with_a_file_committed_before_the_rules("clean") else {
            return;
        };
        let part = root.join("Wings/Rib One.SLDPRT");
        let git = |args: &[&str]| git_in(&root, args);

        let seen = String::from_utf8_lossy(&git(&["status", "--porcelain=v1"]).stdout).to_string();
        let status = get_repo_status(&root).await.unwrap();
        assert!(
            !status.dirty.iter().any(|p| p.contains("Rib One")),
            "reported a change nobody made (git said {seen:?}): {:?}",
            status.dirty
        );

        // An actual edit still has to come through as one.
        let _ = crate::fsattr::set_readonly(&part, false);
        let mut edited = vec![7u8; 200_000];
        edited.push(9);
        std::fs::write(&part, edited).unwrap();
        let status = get_repo_status(&root).await.unwrap();
        assert!(
            status.dirty.iter().any(|p| p.contains("Rib One")),
            "missed a real edit: {:?}",
            status.dirty
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Get Latest and Merge both go through a merge, and git refuses those
    /// over the same file. The teammate's version still has to land.
    #[tokio::test]
    async fn a_merge_lands_over_a_file_that_only_looks_changed() {
        let Some(root) = repo_with_a_file_committed_before_the_rules("merge") else {
            return;
        };
        let part = root.join("Wings/Rib One.SLDPRT");

        // A teammate reworks the same part on their branch, stored the way
        // today's rules say it should be.
        let theirs = vec![3u8; 180_000];
        git_in(&root, &["switch", "-q", "-c", "mate"]);
        let _ = crate::fsattr::set_readonly(&part, false);
        std::fs::write(&part, &theirs).unwrap();
        git_in(&root, &["add", "-A"]);
        git_in(&root, &["commit", "-qm", "mate reworks the rib"]);
        git_in(&root, &["switch", "-q", "main"]);
        git_in(&root, &["lfs", "checkout"]);

        // Plain git will not do it.
        let refused = git_in(&root, &["merge", "--no-edit", "mate"]);
        assert!(
            !refused.status.success(),
            "expected git to refuse this merge"
        );

        let landed = merge_past_illusions(&root, &["merge", "--no-edit", "mate"], 300)
            .await
            .unwrap();
        assert!(landed.ok(), "merge still blocked: {}", landed.stderr);
        git_in(&root, &["lfs", "checkout"]);
        assert_eq!(
            std::fs::read(&part).unwrap(),
            theirs,
            "the teammate's version did not land"
        );
        let status = get_repo_status(&root).await.unwrap();
        assert!(status.dirty.is_empty(), "left dirty: {:?}", status.dirty);

        let _ = std::fs::remove_dir_all(&root);
    }

    // a switch leaves another branch's files behind and they look like new work
    #[tokio::test]
    async fn clears_what_another_branch_left_but_never_real_work() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("solidlocker-sweep-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| git_in(&root, args);
        git(&["init", "-q", "-b", "main", "."]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);

        // space in the name on purpose; that's where path handling usually breaks
        let folder = root.join("Full Assembly");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("rib.SLDPRT"), b"rib bytes").unwrap();
        std::fs::write(root.join("base.txt"), b"base").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "with the assembly"]);
        git(&["switch", "-q", "-c", "other"]);
        git(&["rm", "-q", "-r", "--cached", "Full Assembly"]);
        git(&["commit", "-qm", "without it"]);

        // leftover from the switch, plus a file the user really made here
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("rib.SLDPRT"), b"rib bytes").unwrap();
        std::fs::write(folder.join("mine.SLDPRT"), b"my own new part").unwrap();

        let swept = sweep_foreign_files(&root).await.unwrap();

        assert_eq!(swept, vec!["Full Assembly/rib.SLDPRT".to_string()]);
        assert!(
            !folder.join("rib.SLDPRT").exists(),
            "the other branch's file should be gone"
        );
        assert!(
            folder.join("mine.SLDPRT").exists(),
            "a file nobody else has must never be swept"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_branch_started_from_another_pushes_to_its_own_name() {
        use super::{push_args, RepoStatus};
        let make = |branch: &str, upstream: Option<&str>| RepoStatus {
            branch: branch.to_string(),
            upstream: upstream.map(str::to_string),
            ahead: 0,
            behind: 0,
            dirty: Vec::new(),
            untracked: Vec::new(),
            conflicted: Vec::new(),
        };

        assert_eq!(
            push_args(&make("full-assembly", Some("origin/full-assembly"))),
            vec!["push"]
        );
        assert_eq!(
            push_args(&make("brand-new", None)),
            vec!["push", "-u", "origin", "HEAD"]
        );
        // branched off full-assembly, so it inherited that upstream
        assert_eq!(
            push_args(&make("mission-integration", Some("origin/full-assembly"))),
            vec!["push", "-u", "origin", "HEAD"]
        );
        assert_eq!(
            push_args(&make("wing/ribs", Some("origin/wing/ribs"))),
            vec!["push"]
        );
    }

    #[test]
    fn picks_out_files_changed_on_disk_only() {
        // Real `git status --porcelain=v2 -z` output: one file changed on
        // disk alone (the candidate), one staged change, one untracked file.
        let status = concat!(
            "# branch.head main\0",
            "1 .M N... 100644 100644 100644 aaa111 aaa111 Wings/My Part.SLDPRT\0",
            "1 M. N... 100644 100644 100644 bbb222 ccc333 staged.SLDPRT\0",
            "? new.SLDPRT\0",
        );
        let candidates = worktree_only_changes(status);
        assert_eq!(candidates.len(), 1);
        // The path keeps its spaces, and arrives paired with the copy in the
        // last commit, which is what the bytes on disk get compared against.
        assert_eq!(candidates[0].0, "Wings/My Part.SLDPRT");
        assert_eq!(candidates[0].1, "aaa111");
    }

    #[test]
    fn parses_activity_records() {
        let log = "\u{1e}abc123\u{1f}Alice\u{1f}1+alice@users.noreply.github.com\u{1f}2026-08-13T10:00:00-04:00\u{1f}Thicken spar\n\nNeeded for the new motor mount.\nAlso rechecked mates.\n\u{1f}\nM\t01-Wing/spar.sldprt\nA\t01-Wing/Ribs/rib-03.sldprt\n\n\u{1e}def456\u{1f}Bob\u{1f}bob@example.com\u{1f}2026-08-12T09:00:00-04:00\u{1f}Rename panel\n\u{1f}\nR100\told name.sldprt\tnew name.sldprt\n";
        let commits = parse_activity_log(log);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].message, "Thicken spar");
        assert_eq!(
            commits[0].body,
            "Needed for the new motor mount.\nAlso rechecked mates."
        );
        assert_eq!(commits[0].files.len(), 2);
        assert_eq!(commits[0].files[1].status, "A");
        assert_eq!(commits[1].message, "Rename panel");
        assert_eq!(commits[1].body, "");
        assert_eq!(commits[1].files[0].path, "new name.sldprt");
        assert_eq!(commits[1].files[0].status, "R");
    }

    #[test]
    fn parses_https_and_ssh_remotes() {
        assert_eq!(
            parse_slug_from_remote("https://github.com/scavenx/solidworks-collab-test.git"),
            Some("scavenx/solidworks-collab-test".into())
        );
        assert_eq!(
            parse_slug_from_remote("git@github.com:org/repo.git"),
            Some("org/repo".into())
        );
        assert_eq!(
            parse_slug_from_remote("https://user:token@github.com/org/repo"),
            Some("org/repo".into())
        );
        assert_eq!(parse_slug_from_remote("https://gitlab.com/org/repo"), None);
    }
}

#[derive(Debug, Serialize)]
pub struct RepoChoice {
    pub slug: String,
    pub name: String,
    pub owner: String,
    pub owner_avatar: String,
    pub clone_url: String,
    pub private: bool,
    pub description: String,
    pub updated_at: String,
    pub default_branch: String,
}

pub async fn my_repos() -> AppResult<Vec<RepoChoice>> {
    let token = crate::people::github_token_anywhere()
        .await
        .ok_or_else(|| AppError::new("AUTH", crate::messages::NO_GITHUB_SIGN_IN))?;
    let client = reqwest::Client::builder()
        .user_agent("SolidLocker")
        .build()
        .map_err(|e| AppError::new("NET", e.to_string()))?;

    let mut out: Vec<RepoChoice> = Vec::new();
    // 100 is GitHub's ceiling per call.
    for page in 1..=5u32 {
        let url = format!(
            "https://api.github.com/user/repos?per_page=100&page={page}\
             &sort=updated&affiliation=owner,collaborator,organization_member"
        );
        let resp = client
            .get(&url)
            .bearer_auth(&token)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| AppError::offline(e.to_string()))?;
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            return Err(AppError::new(
                "GITHUB",
                crate::messages::repos_refused(code),
            ));
        }
        let items: Vec<serde_json::Value> = resp
            .json()
            .await
            .map_err(|e| AppError::new("GITHUB", e.to_string()))?;
        let full = items.len() == 100;
        for r in items {
            let text = |k: &str| {
                r.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            let flag = |k: &str| r.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
            if flag("archived") {
                continue;
            }
            // Locking and sharing both need write access.
            let can_push = r
                .get("permissions")
                .and_then(|p| p.get("push"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !can_push {
                continue;
            }
            let owner = r.get("owner");
            out.push(RepoChoice {
                slug: text("full_name"),
                name: text("name"),
                owner: owner
                    .and_then(|o| o.get("login"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                owner_avatar: owner
                    .and_then(|o| o.get("avatar_url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                clone_url: text("clone_url"),
                private: flag("private"),
                description: text("description"),
                updated_at: text("updated_at"),
                default_branch: text("default_branch"),
            });
        }
        if !full {
            break;
        }
    }
    Ok(out)
}
