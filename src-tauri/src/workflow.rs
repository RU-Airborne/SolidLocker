use std::collections::HashSet;
use std::path::Path;

use serde::Serialize;

use std::collections::{HashMap, VecDeque};

use crate::error::{AppError, AppResult};
use crate::fsattr;
use crate::messages;
use crate::lfs;
use crate::proc::{run_git, run_git_ok, run_git_stdin, GitOutput};
use crate::repo;
use crate::swrefs;

#[derive(Debug, Serialize)]
pub struct ClaimResult {
    pub claimed: Vec<String>,
    pub failed: Vec<FailedClaim>,
    pub rolled_back: bool,
    pub still_held: Vec<String>,
    pub cancelled: bool,
}

#[derive(Debug, Serialize)]
pub struct FailedClaim {
    pub path: String,
    pub owner: Option<String>,
    pub locked_at: Option<String>,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ReleaseOutcome {
    pub path: String,
    pub ok: bool,
    pub code: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct SyncResult {
    pub made_writable: Vec<String>,
    pub made_readonly: Vec<String>,
    pub anomalies: Vec<Anomaly>,
}

#[derive(Debug, Serialize)]
pub struct Anomaly {
    pub path: String,
    pub reason: String,
}

pub fn parse_porcelain_z(stdout: &str) -> HashSet<String> {
    let mut paths = HashSet::new();
    let mut fields = stdout.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = entry.split_at(3);
        paths.insert(path.to_string());
        // Renames/copies carry the original path as an extra NUL field.
        if xy.starts_with('R') || xy.starts_with('C') {
            fields.next();
        }
    }
    paths
}

/// Staged renames as (old, new).
///
/// Verified against git: a rename entry is `XY <new>` followed by `<old>` in
/// the next NUL field, which is the opposite way round from how it reads in
/// the non-z output.
pub fn parse_renames_z(stdout: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut fields = stdout.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, new_path) = entry.split_at(3);
        if xy.starts_with('R') || xy.starts_with('C') {
            if let Some(old_path) = fields.next() {
                if xy.starts_with('R') {
                    pairs.push((old_path.to_string(), new_path.to_string()));
                }
            }
        }
    }
    pairs
}

/// Which of these paths the project marks lockable.
async fn lockable_of(root: &Path, paths: &[String]) -> HashSet<String> {
    if paths.is_empty() {
        return HashSet::new();
    }
    let stdin_data = paths.join("\0").into_bytes();
    let Ok(out) = run_git_stdin(
        root,
        &["check-attr", "--stdin", "-z", "lockable"],
        &stdin_data,
        30,
    )
    .await
    else {
        return HashSet::new();
    };
    let mut fields = out.stdout.split('\0').filter(|s| !s.is_empty());
    let mut set = HashSet::new();
    while let (Some(path), Some(_attr), Some(value)) =
        (fields.next(), fields.next(), fields.next())
    {
        if value == "set" {
            set.insert(path.to_string());
        }
    }
    set
}

/// An LFS lock is a path on the server, and the API has no way to move one, so
/// a rename leaves the lock behind on a name that no longer exists. This is the
/// only point where we know both halves of the rename and that the lock is ours
/// to move. The new path is locked before the old one is released, so a failure
/// leaves the work held rather than open to everyone.
async fn move_locks_over_renames(
    root: &Path,
    renames: &[(String, String)],
) -> Vec<LockMove> {
    if renames.is_empty() {
        return Vec::new();
    }
    let Ok(locks) = lfs::get_locks(root, None).await else {
        return Vec::new();
    };
    if !locks.fresh {
        return Vec::new();
    }
    let new_paths: Vec<String> = renames.iter().map(|(_, n)| n.clone()).collect();
    let lockable = lockable_of(root, &new_paths).await;

    let mut moved = Vec::new();
    for (old, new) in renames {
        if !lockable.contains(new) {
            continue;
        }
        if !locks
            .ours
            .iter()
            .any(|l| l.path.eq_ignore_ascii_case(old))
        {
            continue;
        }
        if let Err(e) = lfs::lock_file(root, new).await {
            crate::logger::info(format!("rename: could not lock {new}: {e:?}"));
            continue;
        }
        if let Err(e) = lfs::unlock_file(root, old, false).await {
            crate::logger::info(format!("rename: locked {new} but {old} stayed: {e:?}"));
        }
        crate::logger::info(format!("rename: lock moved from {old} to {new}"));
        moved.push(LockMove {
            from: old.clone(),
            to: new.clone(),
        });
    }
    moved
}

async fn dirty_paths(root: &Path) -> AppResult<HashSet<String>> {
    let out = run_git(root, &["status", "--porcelain", "-z"], 30).await?;
    if !out.ok() {
        return Err(AppError::git(out.stderr.trim().to_string()));
    }
    Ok(parse_porcelain_z(&out.stdout))
}

async fn has_upstream(root: &Path) -> AppResult<bool> {
    let out = run_git(root, &["rev-parse", "--abbrev-ref", "@{u}"], 15).await?;
    Ok(out.ok())
}

async fn unpushed_paths(root: &Path) -> AppResult<HashSet<String>> {
    let out = run_git(
        root,
        &["log", "@{u}..HEAD", "--no-renames", "--name-only", "--format=", "-z"],
        30,
    )
    .await?;
    if !out.ok() {
        return Err(AppError::git(out.stderr.trim().to_string()));
    }
    Ok(out
        .stdout
        .split_terminator('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}

const UNLOCK_LANES: usize = 10;

async fn roll_back_claims(root: &Path, claimed: &[String]) -> Vec<String> {
    let mut still_held = Vec::new();
    for chunk in claimed.chunks(UNLOCK_LANES) {
        let mut handles = Vec::with_capacity(chunk.len());
        for path in chunk {
            let root = root.to_path_buf();
            let path = path.clone();
            handles.push(tokio::spawn(async move {
                lfs::unlock_file(&root, &path, false).await
            }));
        }
        for (path, handle) in chunk.iter().zip(handles) {
            match handle.await {
                Ok(Ok(())) => {
                    let _ = fsattr::set_readonly(&root.join(path), true);
                }
                Ok(Err(e)) => {
                    crate::logger::error(format!(
                        "claim rollback: could not release {path}: {}",
                        e.message
                    ));
                    still_held.push(path.clone());
                }
                // if the task itself died, assume the worst: still ours
                Err(e) => {
                    crate::logger::error(format!(
                        "claim rollback: could not release {path}: {e}"
                    ));
                    still_held.push(path.clone());
                }
            }
        }
    }
    still_held
}

/// Set by Cancel mid-run; checked between files, never during one.
#[derive(Default)]
pub struct CancelFlag(pub std::sync::atomic::AtomicBool);

impl CancelFlag {
    /// Reset at the start of a run so a stale press can't kill the next one.
    pub fn arm(&self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn request(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn wanted(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Per-file progress for a long lock or unlock.
#[derive(Debug, Clone, Serialize)]
pub struct LockProgress {
    /// "working" | "done" | "failed" | "undone"
    pub state: String,
    pub path: String,
    pub total: usize,
}

impl LockProgress {
    fn new(state: &str, path: &str, total: usize) -> Self {
        LockProgress {
            state: state.to_string(),
            path: path.to_string(),
            total,
        }
    }
}

/// All or nothing. Locking an assembly means locking every file it needs
pub async fn claim_files(
    root: &Path,
    paths: Vec<String>,
    progress: &(dyn Fn(LockProgress) + Send + Sync),
    cancel: &CancelFlag,
) -> AppResult<ClaimResult> {
    let mut paths = paths;
    paths.sort_by_key(|p| p.to_lowercase());
    paths.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let total = paths.len();
    const LANES: usize = 5;

    let mut claimed: Vec<String> = Vec::new();

    for lane in paths.chunks(LANES) {
        if cancel.wanted() {
            let still_held = roll_back_claims(root, &claimed).await;
            for taken in &claimed {
                let state = if still_held.contains(taken) { "done" } else { "undone" };
                progress(LockProgress::new(state, taken, total));
            }
            crate::logger::info(format!(
                "claim cancelled after {} file(s); {} given back",
                claimed.len(),
                claimed.len() - still_held.len()
            ));
            return Ok(ClaimResult {
                claimed: Vec::new(),
                failed: Vec::new(),
                rolled_back: !claimed.is_empty(),
                still_held,
                cancelled: true,
            });
        }

        for path in lane {
            progress(LockProgress::new("working", path, total));
        }
        let mut handles = Vec::with_capacity(lane.len());
        for path in lane {
            let root = root.to_path_buf();
            let path = path.clone();
            handles.push(tokio::spawn(async move {
                let taken = lfs::lock_file(&root, &path).await;
                (path, taken)
            }));
        }
        let mut misses: Vec<(String, AppError)> = Vec::new();
        for handle in handles {
            let (path, taken) = handle
                .await
                .map_err(|e| AppError::new("LOCK", e.to_string()))?;
            match taken {
                Ok(()) => {
                    let _ = fsattr::set_readonly(&root.join(&path), false);
                    progress(LockProgress::new("done", &path, total));
                    claimed.push(path);
                }
                Err(e) => misses.push((path, e)),
            }
        }
        if misses.is_empty() {
            continue;
        }

        if misses
            .iter()
            .any(|(_, e)| crate::error::looks_offline(&e.message))
        {
            let still_held = roll_back_claims(root, &claimed).await;
            if still_held.is_empty() {
                return Err(AppError::offline(messages::CLAIM_OFFLINE));
            }
            return Err(AppError::offline(messages::claim_offline_still_held(
                &still_held.join(", "),
            )));
        }

        let locks = lfs::get_locks(root, None).await.ok();
        let server = locks.as_ref().filter(|l| l.fresh);
        let mut failed: Vec<FailedClaim> = Vec::new();
        for (path, err) in misses {
            if let Some(l) = server {
                if l.ours.iter().any(|k| k.path.eq_ignore_ascii_case(&path)) {
                    let _ = fsattr::set_readonly(&root.join(&path), false);
                    progress(LockProgress::new("done", &path, total));
                    claimed.push(path);
                    continue;
                }
            }
            let holder = server.and_then(|l| {
                l.theirs
                    .iter()
                    .find(|lock| lock.path.eq_ignore_ascii_case(&path))
            });
            progress(LockProgress::new("failed", &path, total));
            failed.push(FailedClaim {
                owner: holder.and_then(|l| l.owner.as_ref().map(|o| o.name.clone())),
                locked_at: holder.and_then(|l| l.locked_at.clone()),
                path,
                message: err.message,
            });
        }
        if failed.is_empty() {
            continue;
        }

        let rolled_back = !claimed.is_empty();
        let mut still_held: Vec<String> = Vec::new();
        if rolled_back {
            crate::logger::warn(format!(
                "claim of {} files lost {} to {}; releasing the {} already taken",
                paths.len(),
                failed[0].path,
                failed[0].owner.as_deref().unwrap_or("another member"),
                claimed.len()
            ));
            still_held = roll_back_claims(root, &claimed).await;
            // a file the rollback couldn't release is still locked: report it as done
            for taken in &claimed {
                let state = if still_held.contains(taken) {
                    "done"
                } else {
                    "undone"
                };
                progress(LockProgress::new(state, taken, total));
            }
        }
        return Ok(ClaimResult {
            claimed: Vec::new(),
            failed,
            rolled_back,
            still_held,
            cancelled: false,
        });
    }

    Ok(ClaimResult {
        claimed,
        failed: Vec::new(),
        rolled_back: false,
        still_held: Vec::new(),
        cancelled: false,
    })
}

/// Re-lock what a cancelled unlock had already released.
async fn re_lock(root: &Path, paths: &[String]) -> usize {
    let mut back = 0;
    for path in paths {
        if lfs::lock_file(root, path).await.is_ok() {
            let _ = fsattr::set_readonly(&root.join(path), false);
            back += 1;
        } else {
            crate::logger::error(format!(
                "unlock cancelled, but {path} could not be locked again"
            ));
        }
    }
    back
}

pub async fn release_files(
    root: &Path,
    paths: Vec<String>,
    progress: &(dyn Fn(LockProgress) + Send + Sync),
    cancel: &CancelFlag,
) -> AppResult<Vec<ReleaseOutcome>> {
    let total = paths.len();
    let status = repo::get_repo_status(root).await?;
    let dirty: HashSet<String> = status.dirty.iter().cloned().collect();
    let untracked: HashSet<String> = status.untracked.iter().cloned().collect();
    let upstream = has_upstream(root).await?;
    let unpushed = if upstream {
        unpushed_paths(root).await?
    } else {
        HashSet::new()
    };

    let mut outcomes = Vec::new();
    let mut to_unlock = Vec::new();
    for path in paths {
        // A file that has never been shared is a different problem from one
        // with unsaved edits, and deserves its own explanation.
        if untracked.contains(&path) {
            outcomes.push(ReleaseOutcome {
                path,
                ok: false,
                code: Some("NEEDS_COMMIT".into()),
                message: Some(messages::RELEASE_NEVER_SHARED.into()),
            });
            continue;
        }
        if dirty.contains(&path) {
            outcomes.push(ReleaseOutcome {
                path,
                ok: false,
                code: Some("NEEDS_COMMIT".into()),
                message: Some(messages::RELEASE_NEEDS_COMMIT.into()),
            });
            continue;
        }
        if !upstream {
            outcomes.push(ReleaseOutcome {
                path,
                ok: false,
                code: Some("NEEDS_PUSH".into()),
                message: Some(messages::RELEASE_BRANCH_NEVER_SHARED.into()),
            });
            continue;
        }
        if unpushed.contains(&path) {
            outcomes.push(ReleaseOutcome {
                path,
                ok: false,
                code: Some("NEEDS_PUSH".into()),
                message: Some(messages::RELEASE_NEEDS_PUSH.into()),
            });
            continue;
        }
        to_unlock.push(path);
    }

    // We used to refuse to unlock a file while it was open in SolidWorks.
    // That turned out to be more hassle than protection: everything reaching
    // this point is already committed and pushed, and the read-only flag set
    // right after unlocking stops SolidWorks from writing its in-memory copy
    // back. The open copy just goes stale, which is the user's call to make.
    // #[cfg(windows)]
    // if !to_unlock.is_empty() {
    //     let open_docs: HashSet<String> = swrefs::solidworks_open_documents()
    //         .await
    //         .into_iter()
    //         .map(|p| p.replace('\\', "/").to_lowercase())
    //         .collect();
    //     if !open_docs.is_empty() {
    //         let mut still_ok = Vec::new();
    //         for path in to_unlock {
    //             let abs = root
    //                 .join(&path)
    //                 .to_string_lossy()
    //                 .replace('\\', "/")
    //                 .to_lowercase();
    //             if open_docs.contains(&abs) {
    //                 outcomes.push(ReleaseOutcome {
    //                     path,
    //                     ok: false,
    //                     code: Some("OPEN_IN_SW".into()),
    //                     message: Some(messages::RELEASE_OPEN_IN_SW.into()),
    //                 });
    //             } else {
    //                 still_ok.push(path);
    //             }
    //         }
    //         to_unlock = still_ok;
    //     }
    // }

    // A file that is merely open is safe: it matches GitHub, and the
    // read-only flag set after unlocking keeps SolidWorks from writing its
    // copy back. Unsaved edits are different: they live only in SolidWorks
    // memory, and unlocking would strand them. Those get turned away here,
    // and the UI offers to discard them in SolidWorks after a confirmation.
    #[cfg(windows)]
    if !to_unlock.is_empty() {
        let unsaved: HashSet<String> = swrefs::solidworks_unsaved_documents()
            .await
            .into_iter()
            .map(|p| p.replace('\\', "/").to_lowercase())
            .collect();
        if !unsaved.is_empty() {
            let mut still_ok = Vec::new();
            for path in to_unlock {
                let abs = root
                    .join(&path)
                    .to_string_lossy()
                    .replace('\\', "/")
                    .to_lowercase();
                if unsaved.contains(&abs) {
                    outcomes.push(ReleaseOutcome {
                        path,
                        ok: false,
                        code: Some("UNSAVED_IN_SW".into()),
                        message: Some(messages::RELEASE_UNSAVED_IN_SW.into()),
                    });
                } else {
                    still_ok.push(path);
                }
            }
            to_unlock = still_ok;
        }
    }

    // Everything turned away above never reaches GitHub, so say so now
    // rather than leaving those rows spinning until the end.
    for outcome in &outcomes {
        progress(LockProgress::new("failed", &outcome.path, total));
    }

    let mut failed_raw: Vec<(String, AppError)> = Vec::new();
    let mut released: Vec<String> = Vec::new();
    for chunk in to_unlock.chunks(UNLOCK_LANES) {
        // checked between batches; anything already released is taken back
        if cancel.wanted() {
            let back = re_lock(root, &released).await;
            crate::logger::info(format!(
                "unlock cancelled after {} file(s); {back} locked again",
                released.len()
            ));
            for path in &released {
                progress(LockProgress::new("undone", path, total));
            }
            outcomes.retain(|o| !o.ok);
            return Ok(outcomes);
        }
        let mut handles = Vec::new();
        for path in chunk {
            progress(LockProgress::new("working", path, total));
            let root = root.to_path_buf();
            let path = path.clone();
            handles.push(tokio::spawn(async move {
                let result = lfs::unlock_file(&root, &path, false).await;
                (path, result)
            }));
        }
        for handle in handles {
            let (path, result) = handle
                .await
                .map_err(|e| AppError::new("INTERNAL", e.to_string()))?;
            match result {
                Ok(()) => {
                    let _ = fsattr::set_readonly(&root.join(&path), true);
                    progress(LockProgress::new("done", &path, total));
                    released.push(path.clone());
                    outcomes.push(ReleaseOutcome {
                        path,
                        ok: true,
                        code: None,
                        message: None,
                    });
                }
                Err(e) => {
                    // Not a verdict yet: the unlock may have reached GitHub
                    // before the command failed. The recovery pass below
                    // decides, and the row stays "working…" until it does.
                    failed_raw.push((path, e))
                }
            }
        }
    }

    if failed_raw
        .iter()
        .any(|(_, e)| crate::error::looks_offline(&e.message))
    {
        for (path, _) in &failed_raw {
            progress(LockProgress::new("failed", path, total));
        }
        return Err(AppError::offline(messages::RELEASE_OFFLINE));
    }

    if !failed_raw.is_empty() {
        let server = lfs::get_locks(root, None).await.ok().filter(|l| l.fresh);
        for (path, _first_err) in failed_raw {
            let still_locked = match &server {
                Some(l) => l
                    .ours
                    .iter()
                    .chain(l.theirs.iter())
                    .any(|k| k.path.eq_ignore_ascii_case(&path)),
                None => true,
            };
            if !still_locked {
                // The unlock reached GitHub before the command errored, a
                // file absent from this branch fails the local read-only step
                // with exit 2, for one. The lock is gone, so this file is a
                // success; tell the progress dialog it changed its mind.
                crate::logger::info(format!(
                    "unlock: {path} was released on GitHub despite the error"
                ));
                let _ = fsattr::set_readonly(&root.join(&path), true);
                progress(LockProgress::new("done", &path, total));
                outcomes.push(ReleaseOutcome {
                    path,
                    ok: true,
                    code: None,
                    message: None,
                });
                continue;
            }
            match lfs::unlock_file(root, &path, false).await {
                Ok(()) => {
                    let _ = fsattr::set_readonly(&root.join(&path), true);
                    progress(LockProgress::new("done", &path, total));
                    outcomes.push(ReleaseOutcome {
                        path,
                        ok: true,
                        code: None,
                        message: None,
                    });
                }
                Err(e) => {
                    progress(LockProgress::new("failed", &path, total));
                    outcomes.push(ReleaseOutcome {
                        path,
                        ok: false,
                        code: Some(e.code),
                        message: Some(e.message),
                    })
                }
            }
        }
    }
    Ok(outcomes)
}

/// "Sync now": fetch, sweep files another branch left behind, and put the
/// read-only flags back in line with the locks. Offline only skips the parts
/// that need GitHub.
pub async fn tidy_and_sync(
    root: &Path,
    username_hint: Option<&str>,
) -> AppResult<TidyResult> {
    let fetch_out = run_git(root, &["fetch", "--prune", "origin"], 600).await?;
    if !fetch_out.ok() {
        if !crate::error::looks_offline(&fetch_out.stderr)
            && crate::error::looks_signed_out(&fetch_out.stderr)
        {
            return Err(AppError::new("AUTH", messages::FETCH_SIGNED_OUT));
        }
        return Err(AppError::offline(messages::FETCH_OFFLINE));
    }
    let fetched = true;
    // fetch never updates origin/HEAD
    repo::refresh_default_branch(root).await;

    let swept = repo::sweep_foreign_files(root).await.unwrap_or_default();

    let attrs = sync_attributes(root, username_hint).await.ok();

    Ok(TidyResult {
        fetched,
        swept,
        made_writable: attrs.as_ref().map(|a| a.made_writable.len()).unwrap_or(0),
        made_readonly: attrs.as_ref().map(|a| a.made_readonly.len()).unwrap_or(0),
        anomalies: attrs.map(|a| a.anomalies).unwrap_or_default(),
    })
}

#[derive(Debug, Serialize)]
pub struct TidyResult {
    pub fetched: bool,
    /// Files another branch had left in the folder, now removed.
    pub swept: Vec<String>,
    pub made_writable: usize,
    pub made_readonly: usize,
    pub anomalies: Vec<Anomaly>,
}

pub async fn sync_attributes(root: &Path, username_hint: Option<&str>) -> AppResult<SyncResult> {
    let locks = lfs::get_locks(root, username_hint).await?;
    if !locks.fresh {
        return Err(AppError::offline(
            messages::LOCKS_UNVERIFIED_PERMS_UNCHANGED,
        ));
    }

    let mine: HashSet<String> = locks.ours.iter().map(|l| l.path.to_lowercase()).collect();
    let dirty = dirty_paths(root).await?;
    let files: Vec<repo::FileEntry> = repo::list_lockable_files(root)
        .await?
        .into_iter()
        .filter(|f| f.lockable)
        .collect();

    let mut made_writable = Vec::new();
    let mut made_readonly = Vec::new();
    let mut anomalies = Vec::new();

    for file in files {
        let abs = root.join(&file.rel_path);
        if mine.contains(&file.rel_path.to_lowercase()) {
            match fsattr::set_readonly(&abs, false) {
                Ok(true) => made_writable.push(file.rel_path),
                Ok(false) => {}
                Err(e) => anomalies.push(Anomaly {
                    path: file.rel_path,
                    reason: e.to_string(),
                }),
            }
        } else if dirty.contains(&file.rel_path) {
            anomalies.push(Anomaly {
                path: file.rel_path,
                reason: messages::NOT_CLAIMED_BY_YOU.into(),
            });
        } else {
            match fsattr::set_readonly(&abs, true) {
                Ok(true) => made_readonly.push(file.rel_path),
                Ok(false) => {}
                Err(e) => anomalies.push(Anomaly {
                    path: file.rel_path,
                    reason: e.to_string(),
                }),
            }
        }
    }

    Ok(SyncResult {
        made_writable,
        made_readonly,
        anomalies,
    })
}

#[derive(Debug, Serialize)]
pub struct GetLatestResult {
    pub merged: bool,
    pub behind_before: i64,
}

async fn lockable_subset(root: &Path, paths: &[String]) -> AppResult<HashSet<String>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let stdin_data = paths.join("\0").into_bytes();
    let out = crate::proc::run_git_stdin(
        root,
        &["check-attr", "--stdin", "-z", "lockable"],
        &stdin_data,
        30,
    )
    .await?;
    let fields: Vec<&str> = out.stdout.split('\0').collect();
    let mut lockable = HashSet::new();
    for chunk in fields.chunks(3) {
        if let [path, attr, value] = chunk {
            if *attr == "lockable" && *value == "set" {
                lockable.insert(path.to_string());
            }
        }
    }
    Ok(lockable)
}

pub async fn get_latest(root: &Path) -> AppResult<GetLatestResult> {
    let status = repo::get_repo_status(root).await?;
    if !status.conflicted.is_empty() {
        return Err(AppError::with_detail(
            "CONFLICT",
            messages::UPDATE_UNRESOLVED,
            serde_json::json!({ "files": status.conflicted }),
        ));
    }
    let real_dirty: Vec<String> = status
        .dirty
        .iter()
        .filter(|p| !repo::is_sw_temp(p))
        .cloned()
        .collect();
    if !real_dirty.is_empty() {
        return Err(AppError::with_detail(
            "NEEDS_COMMIT",
            messages::GET_LATEST_NEEDS_COMMIT,
            serde_json::json!({ "files": real_dirty }),
        ));
    }

    // Discard local churn on tracked ~$ SolidWorks temp files so the merge
    // below can't refuse on junk. Best effort; see repo::switch_branch.
    let junk_dirty: Vec<&str> = status
        .dirty
        .iter()
        .filter(|p| repo::is_sw_temp(p))
        .map(String::as_str)
        .collect();
    if !junk_dirty.is_empty() {
        let mut args = vec!["restore", "--staged", "--worktree", "--"];
        args.extend(&junk_dirty);
        let _ = run_git(root, &args, 30).await;
    }

    let fetch = run_git(root, &["fetch", "origin"], 600).await?;
    if !fetch.ok() {
        return Err(AppError::offline(messages::could_not_reach_github(
            fetch.stderr.trim(),
        )));
    }

    let status = repo::get_repo_status(root).await?;
    if status.upstream.is_none() || status.behind == 0 {
        return Ok(GetLatestResult {
            merged: false,
            behind_before: 0,
        });
    }
    let behind_before = status.behind;

    let ff = repo::merge_past_illusions(root, &["merge", "--ff-only", "@{u}"], 300).await?;
    if ff.ok() {
        return Ok(GetLatestResult {
            merged: true,
            behind_before,
        });
    }

    let merge = repo::merge_past_illusions(root, &["merge", "@{u}"], 300).await?;
    if merge.ok() {
        return Ok(GetLatestResult {
            merged: true,
            behind_before,
        });
    }

    let after = repo::get_repo_status(root).await?;
    let conflicted = after.conflicted;
    let cad_conflicts = lockable_subset(root, &conflicted).await?;
    if !cad_conflicts.is_empty() {
        // merge left in progress on purpose: the picker needs both versions in the index
        return Err(AppError::with_detail(
            "CAD_CONFLICT",
            messages::CAD_CONFLICT,
            serde_json::json!({ "files": cad_conflicts.into_iter().collect::<Vec<_>>() }),
        ));
    }
    if conflicted.is_empty() {
        let held = repo::files_held_open(&[&ff.stderr, &merge.stderr]);
        if !held.is_empty() {
            return Err(AppError::with_detail(
                "FILES_OPEN",
                messages::files_block_update(&held.join(", ")),
                serde_json::json!({ "files": held }),
            ));
        }
        // The merge refused without producing conflict entries
        return Err(AppError::git(messages::could_not_merge(
            merge.stderr.trim(),
        )));
    }
    Err(AppError::with_detail(
        "CONFLICT",
        messages::TEXT_CONFLICT,
        serde_json::json!({ "files": conflicted }),
    ))
}

pub async fn abort_merge(root: &Path) -> AppResult<()> {
    let out = run_git(root, &["merge", "--abort"], 60).await?;
    if out.ok() {
        Ok(())
    } else {
        Err(AppError::git(out.stderr.trim().to_string()))
    }
}

pub async fn resolve_keep_theirs(root: &Path, paths: Vec<String>) -> AppResult<()> {
    for path in &paths {
        let co = run_git(root, &["checkout", "--theirs", "--", path], 60).await?;
        if !co.ok() {
            return Err(AppError::git(co.stderr.trim().to_string()));
        }
        let add = run_git(root, &["add", "--", path], 60).await?;
        if !add.ok() {
            return Err(AppError::git(add.stderr.trim().to_string()));
        }
    }
    let status = repo::get_repo_status(root).await?;
    if status.conflicted.is_empty() {
        let commit = run_git(root, &["commit", "--no-edit"], 60).await?;
        if !commit.ok() {
            return Err(AppError::git(commit.stderr.trim().to_string()));
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct SaveResult {
    pub pushed: bool,
    pub moved_locks: Vec<LockMove>,
}

#[derive(Debug, Serialize, Clone)]
pub struct LockMove {
    pub from: String,
    pub to: String,
}

// LFS prints the paths and owners on stdout and the rejection on stderr.
// Some Git clients forward both to stderr. Keep the ref suffix on each row.
fn push_error(out: &GitOutput) -> AppError {
    let output = format!("{}\n{}", out.stdout, out.stderr);
    if output.contains("Cannot update locked files")
        || output.contains("Unable to push locked files:")
    {
        let files: Vec<_> = output
            .lines()
            .filter_map(|line| line.trim().strip_prefix("* "))
            .collect();
        return AppError::with_detail(
            "PUSH_LOCKED",
            messages::PUSH_LOCKED,
            serde_json::json!({ "files": files }),
        );
    }
    let reason = if out.stderr.trim().is_empty() {
        out.stdout.trim()
    } else {
        out.stderr.trim()
    };
    let message = messages::could_not_push(reason);
    if crate::error::looks_offline(reason) {
        AppError::offline(message)
    } else {
        AppError::git(message)
    }
}

pub async fn push_now(root: &Path) -> AppResult<SaveResult> {
    let status = repo::get_repo_status(root).await?;
    let push_args = repo::push_args(&status);
    let mut push = run_git(root, &push_args, 600).await?;
    if !push.ok()
        && (push.stderr.contains("fetch first") || push.stderr.contains("non-fast-forward"))
    {
        get_latest(root).await?;
        push = run_git(root, &push_args, 600).await?;
    }
    if !push.ok() {
        return Err(push_error(&push));
    }
    Ok(SaveResult { pushed: true, moved_locks: Vec::new() })
}

fn check_share_locks(
    locks: &lfs::LocksResult,
    selected: &[String],
    waiting: &HashSet<String>,
) -> AppResult<()> {
    if !locks.fresh {
        return Err(AppError::offline(messages::SHARE_LOCKS_UNVERIFIED));
    }
    let owners: HashMap<_, _> = locks
        .theirs
        .iter()
        .map(|lock| {
            let owner = lock.owner.as_ref().map(|o| o.name.as_str()).unwrap_or("another member");
            (lock.path.to_lowercase(), owner)
        })
        .collect();
    let conflict = |path: &String| {
        owners.get(&path.to_lowercase()).map(|owner| format!("{path} — {owner}"))
    };
    // A waiting commit goes out even if its files are unchecked this time.
    let mut files: Vec<_> = waiting.iter().filter_map(conflict).collect();
    let (code, message) = if files.is_empty() {
        files.extend(selected.iter().filter_map(conflict));
        ("SHARE_LOCKED", messages::SHARE_LOCKED)
    } else {
        ("WAITING_LOCKED", messages::WAITING_LOCKED)
    };
    if files.is_empty() {
        return Ok(());
    }
    files.sort();
    Err(AppError::with_detail(code, message, serde_json::json!({ "files": files })))
}

// A staged rename has one checkbox (the destination) but changes two paths.
async fn share_paths(root: &Path, mut selected: Vec<String>) -> AppResult<Vec<String>> {
    let status = run_git_ok(root, &["status", "--porcelain", "-z", "-uno"], 30).await?;
    for (old, new) in parse_renames_z(&status.stdout) {
        if selected.contains(&new) && !selected.contains(&old) {
            if root.join(&old).exists() {
                return Err(AppError::git(format!(
                    "The original path {old} is in use again. Review both files before sharing this rename."
                )));
            }
            selected.push(old);
        }
    }
    Ok(selected)
}

async fn commit_selected(
    root: &Path,
    message: &str,
    paths: &[String],
) -> AppResult<Vec<(String, String)>> {
    // commit --only sees tracked deletions, but new files must first be
    // added. git add would reject an already staged deletion.
    let to_add: Vec<_> = paths
        .iter()
        .filter(|p| root.join(p).exists())
        .map(String::as_str)
        .collect();
    if !to_add.is_empty() {
        let add = run_git_stdin(
            root,
            &["--literal-pathspecs", "add", "--pathspec-from-file=-", "--pathspec-file-nul"],
            to_add.join("\0").as_bytes(),
            60,
        ).await?;
        if !add.ok() {
            return Err(AppError::git(add.stderr.trim().to_string()));
        }
    }

    // Never sweep unrelated staged files into the commit. Literal NUL-separated
    // paths also handle brackets in part names and long Windows assembly lists.
    let commit = run_git_stdin(
        root,
        &["--literal-pathspecs", "commit", "--only", "-m", message,
          "--pathspec-from-file=-", "--pathspec-file-nul"],
        paths.join("\0").as_bytes(),
        60,
    ).await?;
    if !commit.ok() {
        if commit.stdout.contains("nothing to commit") {
            return Ok(Vec::new());
        }
        return Err(AppError::git(if commit.stderr.trim().is_empty() {
            commit.stdout.trim().to_string()
        } else {
            commit.stderr.trim().to_string()
        }));
    }

    // Inspect the actual commit, excluding any unrelated staged renames.
    let diff = run_git(
        root,
        &["diff-tree", "-r", "-M", "--no-commit-id", "--name-status", "--diff-filter=R", "-z", "HEAD"],
        30,
    ).await;
    Ok(match diff {
        Ok(out) if out.ok() => out.stdout
            .split_terminator('\0')
            .collect::<Vec<_>>()
            .chunks_exact(3)
            .map(|r| (r[1].to_owned(), r[2].to_owned()))
            .collect(),
        _ => Vec::new(),
    })
}

async fn commit_with_locks(
    root: &Path,
    message: &str,
    paths: Vec<String>,
    locks: &lfs::LocksResult,
) -> AppResult<Vec<(String, String)>> {
    let paths = share_paths(root, paths).await?;
    // A new branch may have local commits but no upstream yet. Exclude
    // commits already on any origin branch, including a branch merged in.
    let waiting = if locks.fresh && !locks.theirs.is_empty()
        && run_git(root, &["rev-parse", "--verify", "--quiet", "HEAD"], 15).await?.ok()
    {
        let out = run_git_ok(
            root,
            &["log", "--no-renames", "--name-only", "--format=", "-z", "HEAD", "--not", "--remotes=origin"],
            30,
        ).await?;
        out.stdout.split_terminator('\0').map(str::to_owned).collect()
    } else {
        HashSet::new()
    };
    check_share_locks(locks, &paths, &waiting)?;
    commit_selected(root, message, &paths).await
}

pub async fn save_and_share(
    root: &Path,
    message: String,
    paths: Vec<String>,
) -> AppResult<SaveResult> {
    if paths.is_empty() {
        return Err(AppError::new("INVALID", messages::NO_FILES_SELECTED));
    }
    if message.trim().is_empty() {
        return Err(AppError::new("INVALID", messages::NO_COMMIT_MESSAGE));
    }

    if paths.iter().any(|p| p.is_empty() || p.contains('\0') || root.join(p).is_dir()) {
        return Err(AppError::new("INVALID", "Select individual files to share."));
    }
    let locks = lfs::get_locks(root, None).await.map_err(|e| {
        AppError::new(&e.code, format!("{} {}", messages::SHARE_LOCKS_UNVERIFIED, e.message))
    })?;
    let renames = commit_with_locks(root, &message, paths, &locks).await?;
    let mut result = push_now(root).await?;
    // Only once the new name is actually shared, so the lock never points at
    // something nobody else can see.
    if result.pushed {
        result.moved_locks = move_locks_over_renames(root, &renames).await;
    }
    Ok(result)
}

#[derive(Debug, Serialize)]
pub struct RefResolution {
    pub resolved: Vec<String>,
    pub ambiguous: Vec<AmbiguousRef>,
    pub unresolved: Vec<String>,
    pub warning: Option<String>,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct AmbiguousRef {
    pub name: String,
    pub candidates: Vec<String>,
}

pub async fn resolve_references(root: &Path, start_rel: String) -> AppResult<RefResolution> {
    // Only what locking covers. This walk finds the parts a document needs so
    // they can be held together, and nothing else can be held.
    let files: Vec<repo::FileEntry> = repo::list_lockable_files(root)
        .await?
        .into_iter()
        .filter(|f| f.lockable)
        .collect();
    let mut by_basename: HashMap<String, Vec<String>> = HashMap::new();
    for f in &files {
        by_basename
            .entry(f.name.to_lowercase())
            .or_default()
            .push(f.rel_path.clone());
    }

    let mut resolved = Vec::new();
    let mut ambiguous: Vec<AmbiguousRef> = Vec::new();
    let mut unresolved = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut queue = VecDeque::new();

    visited.insert(start_rel.to_lowercase());
    resolved.push(start_rel.clone());
    queue.push_back(start_rel);

    let mut warning: Option<String> = None;
    #[cfg(windows)]
    let root_lower = root.to_string_lossy().replace('\\', "/").to_lowercase();
    #[cfg(windows)]
    let by_relpath: HashMap<String, String> = files
        .iter()
        .map(|f| (f.rel_path.to_lowercase(), f.rel_path.clone()))
        .collect();

    while let Some(current) = queue.pop_front() {
        let abs = root.join(&current);
        let abs_for_scan = abs.clone();
        let names = match tokio::task::spawn_blocking(move || swrefs::scan_file(&abs_for_scan))
            .await
            .map_err(|e| AppError::new("INTERNAL", e.to_string()))?
        {
            Ok(names) => names,
            Err(_) => {
                #[cfg(windows)]
                match swrefs::solidworks_dependencies(&abs).await {
                    Ok(dep_paths) => {
                        for dep in dep_paths {
                            let dep_norm = dep.replace('\\', "/");
                            let dep_lower = dep_norm.to_lowercase();
                            let base = dep_norm
                                .rsplit('/')
                                .next()
                                .unwrap_or(&dep_norm)
                                .to_string();
                            if let Some(rest) = dep_lower.strip_prefix(&root_lower) {
                                let rel_lower = rest.trim_start_matches('/');
                                if let Some(rel) = by_relpath.get(rel_lower) {
                                    seen_names.insert(base.to_lowercase());
                                    if visited.insert(rel.to_lowercase()) {
                                        resolved.push(rel.clone());
                                    }
                                    continue;
                                }
                            }
                            if seen_names.insert(base.to_lowercase()) {
                                unresolved.push(base);
                            }
                        }
                        continue;
                    }
                    Err(e) => {
                        if warning.is_none() {
                            let abs_l =
                                abs.to_string_lossy().replace('\\', "/").to_lowercase();
                            let open_docs = swrefs::solidworks_open_documents().await;
                            let is_open = open_docs
                                .iter()
                                .any(|p| p.replace('\\', "/").to_lowercase() == abs_l);
                            warning = Some(if is_open {
                                messages::refs_blocked_by_open_doc(
                                    current.rsplit('/').next().unwrap_or(&current),
                                )
                            } else {
                                e.message
                            });
                        }
                        continue;
                    }
                }
                #[cfg(not(windows))]
                {
                    if warning.is_none() {
                        warning = Some(messages::refs_unreadable(
                            current.rsplit('/').next().unwrap_or(&current),
                        ));
                    }
                    continue;
                }
            }
        };

        for name in names {
            if !seen_names.insert(name.clone()) {
                continue;
            }
            match by_basename.get(&name).map(|v| v.as_slice()) {
                Some([single]) => {
                    if visited.insert(single.to_lowercase()) {
                        resolved.push(single.clone());
                        if single.to_lowercase().ends_with(".sldasm") {
                            queue.push_back(single.clone());
                        }
                    }
                }
                Some(candidates) => {
                    ambiguous.push(AmbiguousRef {
                        name,
                        candidates: candidates.to_vec(),
                    });
                }
                None => unresolved.push(name),
            }
        }
    }

    ambiguous.sort_by(|a, b| a.name.cmp(&b.name));
    unresolved.sort();

    let mut suggestions = Vec::new();
    if warning.is_some() && resolved.len() <= 1 {
        let start = &resolved[0];
        let dir = start.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        for f in &files {
            if f.dir == dir && !f.rel_path.eq_ignore_ascii_case(start) {
                suggestions.push(f.rel_path.clone());
            }
        }
    }

    Ok(RefResolution {
        resolved,
        ambiguous,
        unresolved,
        warning,
        suggestions,
    })
}

#[derive(Debug, Serialize)]
pub struct MergeOutcome {
    pub merged: bool,
    pub already_up_to_date: bool,
}

pub async fn merge_branch(root: &Path, name: &str) -> AppResult<MergeOutcome> {
    let status = repo::get_repo_status(root).await?;
    if !status.conflicted.is_empty() {
        return Err(AppError::new("CONFLICT", messages::UPDATE_UNRESOLVED));
    }
    let real_dirty = status.dirty.iter().any(|p| !repo::is_sw_temp(p));
    if real_dirty {
        return Err(AppError::new("NEEDS_COMMIT", messages::MERGE_NEEDS_COMMIT));
    }

    // Freshest picture of the branch being merged
    let _ = run_git(root, &["fetch", "origin"], 120).await;
    let remote_ref = format!("refs/remotes/origin/{name}");
    let has_remote = run_git(root, &["rev-parse", "--verify", "--quiet", &remote_ref], 15)
        .await
        .map(|o| o.ok())
        .unwrap_or(false);
    let merge_ref = if has_remote {
        format!("origin/{name}")
    } else {
        name.to_string()
    };

    let args = crate::conflicts::merge_args(root, &merge_ref).await;
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let merge = repo::merge_past_illusions(root, &argv, 300).await?;
    if merge.ok() {
        let already = merge.stdout.contains("Already up to date");
        crate::logger::info(format!("merged {merge_ref} into current branch (already_up_to_date={already})"));
        return Ok(MergeOutcome {
            merged: !already,
            already_up_to_date: already,
        });
    }

    let after = repo::get_repo_status(root).await?;
    if !after.conflicted.is_empty() {
        // A .gitattributes-only collision is self-inflicted and safely 
        // union mergeable
        if after.conflicted == [".gitattributes"]
            && union_resolve_gitattributes(root).await
        {
            crate::logger::info(format!(
                "merged {merge_ref}: union-resolved the .gitattributes collision"
            ));
            return Ok(MergeOutcome {
                merged: true,
                already_up_to_date: false,
            });
        }
        // back out; clashes go through the picker (conflicts::combine_with_picks)
        let _ = run_git(root, &["merge", "--abort"], 60).await;
        return Err(AppError::with_detail(
            "CONFLICT",
            messages::merge_conflict_aborted(name, &after.conflicted.join(", ")),
            serde_json::json!({ "files": after.conflicted }),
        ));
    }
    Err(AppError::git(messages::could_not_merge(merge.stderr.trim())))
}

/// Resolves a conflicted .gitattributes by keeping every line from both
/// side and committing the merge.
async fn union_resolve_gitattributes(root: &Path) -> bool {
    let mut lines: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for stage in ["2", "3"] {
        let spec = format!(":{stage}:.gitattributes");
        match run_git(root, &["show", &spec], 30).await {
            Ok(out) if out.ok() => {
                for line in out.stdout.lines() {
                    if seen.insert(line.to_string()) {
                        lines.push(line.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return false;
    }
    let content = format!("{}\n", lines.join("\n"));
    if std::fs::write(root.join(".gitattributes"), content).is_err() {
        return false;
    }
    let add_ok = run_git(root, &["add", "--", ".gitattributes"], 30)
        .await
        .map(|o| o.ok())
        .unwrap_or(false);
    if !add_ok {
        return false;
    }
    run_git(root, &["commit", "--no-edit"], 60)
        .await
        .map(|o| o.ok())
        .unwrap_or(false)
}

pub async fn undo_merge(root: &Path) -> AppResult<()> {
    let status = repo::get_repo_status(root).await?;
    let real_dirty = status.dirty.iter().any(|p| !repo::is_sw_temp(p));
    if real_dirty || !status.conflicted.is_empty() {
        return Err(AppError::new("NEEDS_COMMIT", messages::UNDO_MERGE_DIRTY));
    }
    // Never rewind history that already reached GitHub.
    if status.upstream.is_some() && status.ahead == 0 {
        return Err(AppError::new("GIT", messages::UNDO_MERGE_PUSHED));
    }
    let verify = run_git(root, &["rev-parse", "--verify", "--quiet", "ORIG_HEAD"], 15).await?;
    if !verify.ok() {
        return Err(AppError::git(messages::UNDO_MERGE_NOTHING));
    }
    let out = run_git(root, &["reset", "--hard", "ORIG_HEAD"], 300).await?;
    if !out.ok() {
        return Err(AppError::git(out.stderr.trim().to_string()));
    }
    // Files swapped back may be LFS pointers on a cold cache.
    let _ = run_git(root, &["lfs", "checkout"], 120).await;
    crate::logger::info("undo_merge: reset to ORIG_HEAD");
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct MergePreview {
    /// What the merge would bring in, relative to the shared starting point.
    pub files: Vec<repo::CommitFileChange>,
    pub conflicts: Vec<String>,
    pub up_to_date: bool,
    pub unrelated: bool,
}

/// origin/<name> when it exists, otherwise the local branch.
pub async fn merge_ref_for(root: &Path, name: &str) -> String {
    let remote_ref = format!("refs/remotes/origin/{name}");
    let has_remote = run_git(root, &["rev-parse", "--verify", "--quiet", &remote_ref], 15)
        .await
        .map(|o| o.ok())
        .unwrap_or(false);
    if has_remote {
        format!("origin/{name}")
    } else {
        name.to_string()
    }
}

pub async fn merge_preview(root: &Path, name: &str) -> AppResult<MergePreview> {
    merge_preview_into(root, "HEAD", name).await
}

/// What `name` would bring into `base`: the files, and which would clash.
pub async fn merge_preview_between(
    root: &Path,
    base: &str,
    name: &str,
) -> AppResult<MergePreview> {
    // Fresh copies of both, so the request describes what GitHub has now.
    let _ = run_git(root, &["fetch", "--quiet", "origin", base, name], 120).await;
    let base_ref = merge_ref_for(root, base).await;
    merge_preview_into(root, &base_ref, name).await
}

async fn merge_preview_into(root: &Path, base_ref: &str, name: &str) -> AppResult<MergePreview> {
    let merge_ref = merge_ref_for(root, name).await;

    // No shared commit: there is no "since they parted", so the whole branch
    // is what comes in.
    let unrelated = !crate::conflicts::has_merge_base(root, base_ref, &merge_ref).await;
    let range = format!("{base_ref}...{merge_ref}");
    let diff_args: Vec<&str> = if unrelated {
        vec!["-c", "core.quotepath=false", "diff", "--name-status", crate::conflicts::EMPTY_TREE, &merge_ref]
    } else {
        vec!["-c", "core.quotepath=false", "diff", "--name-status", &range]
    };
    let out = crate::proc::run_git_ok(root, &diff_args, 60).await?;
    let mut files = Vec::new();
    for line in out.stdout.lines() {
        let Some((status, rest)) = line.trim_end().split_once('\t') else {
            continue;
        };
        let path = if status.starts_with('R') || status.starts_with('C') {
            rest.rsplit('\t').next().unwrap_or(rest)
        } else {
            rest
        };
        files.push(repo::CommitFileChange {
            status: status.chars().next().unwrap_or('M').to_string(),
            path: path.to_string(),
        });
    }

    // Dry-run the merge in memory to predict collisions. 
    // Older gits without --write-tree just skip the prediction.
    let mut conflicts: Vec<String> = Vec::new();
    if unrelated {
        conflicts = crate::conflicts::common_paths(root, base_ref, &merge_ref).await;
    } else if let Ok(mt) = run_git(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "--name-only",
            base_ref,
            &merge_ref,
        ],
        60,
    )
    .await
    {
        if mt.status == 1 {
            let mut seen = HashSet::new();
            conflicts = mt
                .stdout
                .lines()
                .skip(1) // first line is the resulting tree id
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .filter(|l| seen.insert(l.to_string()))
                .map(str::to_string)
                .collect();
            // The .gitattributes collision resolves itself (union merge).
            conflicts.retain(|f| f != ".gitattributes");
        }
    }

    Ok(MergePreview {
        up_to_date: files.is_empty(),
        files,
        conflicts,
        unrelated,
    })
}

#[derive(Debug, Serialize)]
pub struct RefsAtResult {
    pub resolved: Vec<String>,
    pub unresolved: Vec<String>,
    pub warning: Option<String>,
}

pub async fn resolve_references_at(
    root: &Path,
    start_rel: &str,
    sha: &str,
) -> AppResult<RefsAtResult> {
    let files = repo::files_at_commit(root, sha).await?;
    let mut by_basename: HashMap<String, Vec<String>> = HashMap::new();
    for f in &files {
        let base = f.rsplit('/').next().unwrap_or(f).to_lowercase();
        by_basename.entry(base).or_default().push(f.clone());
    }

    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    let mut warning: Option<String> = None;
    let mut visited: HashSet<String> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    visited.insert(start_rel.to_lowercase());
    queue.push_back(start_rel.to_string());

    while let Some(current) = queue.pop_front() {
        let scratch = match repo::extract_version(root, &current, sha).await {
            Ok(p) => p,
            Err(e) => {
                if warning.is_none() {
                    warning = Some(e.message);
                }
                continue;
            }
        };
        let scan_path = scratch.clone();
        let names = tokio::task::spawn_blocking(move || swrefs::scan_file(&scan_path))
            .await
            .map_err(|e| AppError::new("INTERNAL", e.to_string()))?;
        let _ = std::fs::remove_file(&scratch);
        let names = match names {
            Ok(n) => n,
            Err(e) => {
                if warning.is_none() {
                    warning = Some(e.message);
                }
                continue;
            }
        };

        let current_dir = current
            .rsplit_once('/')
            .map(|(d, _)| d.to_lowercase())
            .unwrap_or_default();
        for name in names {
            if !seen_names.insert(name.clone()) {
                continue;
            }
            let Some(candidates) = by_basename.get(&name) else {
                unresolved.push(name);
                continue;
            };
            let pick = candidates
                .iter()
                .find(|c| {
                    c.rsplit_once('/')
                        .map(|(d, _)| d.to_lowercase())
                        .unwrap_or_default()
                        == current_dir
                })
                .unwrap_or(&candidates[0]);
            if visited.insert(pick.to_lowercase()) {
                resolved.push(pick.clone());
                if pick.to_lowercase().ends_with(".sldasm") {
                    queue.push_back(pick.clone());
                }
            }
        }
    }

    resolved.sort();
    unresolved.sort();
    Ok(RefsAtResult {
        resolved,
        unresolved,
        warning,
    })
}

pub async fn open_version(root: &Path, path: &str, sha: &str) -> AppResult<String> {
    let short: String = sha.chars().take(8).collect();
    let dir = std::env::temp_dir().join(format!("solidlocker-view-{short}"));

    let mut targets = vec![path.to_string()];
    let mut skipped = Vec::new();
    if path.to_lowercase().ends_with(".sldasm") {
        let refs = resolve_references_at(root, path, sha).await?;
        targets.extend(refs.resolved);
        skipped = refs.unresolved;
    }

    for (i, rel) in targets.iter().enumerate() {
        let bytes = match repo::cat_version_bytes(root, rel, sha).await {
            Ok(b) => b,
            Err(e) if i > 0 => {
                crate::logger::warn(format!("open_version: could not extract {rel}: {}", e.message));
                continue;
            }
            Err(e) => return Err(e),
        };
        let dest = dir.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::from)?;
        }
        if dest.exists() {
            let _ = fsattr::set_readonly(&dest, false);
        }
        std::fs::write(&dest, &bytes).map_err(AppError::from)?;
        // Read-only, so nobody mistakes the scratch copy for the real file
        // and edits it.
        let _ = fsattr::set_readonly(&dest, true);
    }
    if !skipped.is_empty() {
        crate::logger::warn(format!(
            "open_version: {} referenced file(s) not found at {sha}: {}",
            skipped.len(),
            skipped.join(", ")
        ));
    }

    let target_abs = dir.join(path);
    tauri_plugin_opener::open_path(target_abs.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| AppError::new("OPEN", e.to_string()))?;
    Ok(target_abs.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::parse_porcelain_z;

    #[test]
    fn reads_rename_pairs_the_right_way_round() {
        // Straight from `git status --porcelain -z`: the new name rides with
        // the XY code, the old name follows it.
        let out = "R  -new.sldprt\0old.sldprt\0M  edited.sldprt\0A  added.sldprt\0";
        let pairs = super::parse_renames_z(out);
        assert_eq!(pairs, vec![("old.sldprt".to_string(), "-new.sldprt".to_string())]);
    }

    #[test]
    fn copies_are_not_renames() {
        // A copy leaves the original in place, so nothing has to move.
        let pairs = super::parse_renames_z("C  copy.sldprt\0source.sldprt\0");
        assert!(pairs.is_empty());
    }

    #[test]
    fn parses_simple_and_rename_entries() {
        let s = " M 01-Wing/spar.sldprt\0R  new.sldprt\0old.sldprt\0?? notes.txt\0";
        let paths = parse_porcelain_z(s);
        assert!(paths.contains("01-Wing/spar.sldprt"));
        assert!(paths.contains("new.sldprt"));
        assert!(!paths.contains("old.sldprt"));
        assert!(paths.contains("notes.txt"));
    }

    #[test]
    fn lock_rejection_preserves_owners_and_refs_from_both_streams() {
        let out = super::GitOutput {
            status: 1,
            stdout: "Unable to push locked files:\r\n* Vertical Tail/rib.SLDPRT - alice (refs: Prototype-1)\r\n".into(),
            stderr: "* Wings/A - B.SLDASM - bob (refs: Prototype-1)\nCannot update locked files.\nerror: failed to push some refs".into(),
        };
        let e = super::push_error(&out);
        assert_eq!(e.code, "PUSH_LOCKED");
        assert_eq!(e.detail.unwrap()["files"], serde_json::json!([
            "Vertical Tail/rib.SLDPRT - alice (refs: Prototype-1)",
            "Wings/A - B.SLDASM - bob (refs: Prototype-1)"
        ]));
    }

    #[test]
    fn distinguishes_network_errors_from_other_push_failures() {
        for (stderr, code) in [
            ("Cannot update locked files.", "PUSH_LOCKED"),
            ("Could not resolve host: github.com", "OFFLINE"),
            ("error: failed to push some refs", "GIT"),
        ] {
            let out = super::GitOutput { status: 1, stdout: String::new(), stderr: stderr.into() };
            assert_eq!(super::push_error(&out).code, code);
        }
    }

    fn fixture_locks() -> crate::lfs::LocksResult {
        let (ours, theirs) = crate::lfs::parse_verify_json(r#"{
            "ours":[{"id":"1","path":"mine.SLDASM","owner":{"name":"me"}}],
            "theirs":[{"id":"2","path":"RIB.sldprt","owner":{"name":"alice"}},
                      {"id":"3","path":"old.SLDASM","owner":null}]
        }"#).unwrap();
        crate::lfs::LocksResult { ours, theirs, fresh: true }
    }

    #[test]
    fn checks_every_lock_and_rejects_cached_data() {
        let mut locks = fixture_locks();
        let waiting = Default::default();
        let paths = ["mine.SLDASM".into(), "notes.txt".into(), "rib.SLDPRT".into(), "old.SLDASM".into()];
        super::check_share_locks(&locks, &paths[..2], &waiting).unwrap();
        let e = super::check_share_locks(&locks, &paths, &waiting).unwrap_err();
        assert_eq!(e.code, "SHARE_LOCKED");
        assert_eq!(e.detail.unwrap()["files"], serde_json::json!([
            "old.SLDASM — another member", "rib.SLDPRT — alice"
        ]));
        locks.fresh = false;
        let e = super::check_share_locks(&locks, &paths[..2], &waiting).unwrap_err();
        assert_eq!(e.code, "OFFLINE");
    }

    fn git(root: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
    }

    fn share_repo() -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("solidlocker-share-{stamp}"));
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "test@example.org"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        git(&root, &["config", "core.hooksPath", ".git/hooks"]);
        root
    }

    #[tokio::test]
    async fn share_checks_before_staging_and_only_commits_selected_paths() {
        use std::fs;
        let root = share_repo();
        let git = |args: &[&str]| git(&root, args);
        for name in ["rib.SLDPRT", "mine.SLDASM", "old.SLDASM", "delete.txt"] {
            fs::write(root.join(name), name).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let base = git(&["rev-parse", "HEAD"]);
        fs::write(root.join("rib.SLDPRT"), "edited").unwrap();
        fs::write(root.join("mine.SLDASM"), "edited").unwrap();
        fs::write(root.join("new [1].txt"), "new").unwrap();
        fs::remove_file(root.join("delete.txt")).unwrap();
        git(&["mv", "old.SLDASM", "renamed.SLDASM"]);
        let share = |names: &[&str]| names.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let locks = fixture_locks();
        let before = git(&["write-tree"]);
        for name in ["rib.SLDPRT", "renamed.SLDASM"] {
            let err = super::commit_with_locks(&root, "blocked", share(&["mine.SLDASM", name]), &locks)
                .await.unwrap_err();
            assert_eq!(err.code, "SHARE_LOCKED");
            assert_eq!(git(&["write-tree"]), before);
            assert_eq!(git(&["rev-parse", "HEAD"]), base);
        }

        git(&["add", "rib.SLDPRT"]);
        let selected = share(&["mine.SLDASM", "new [1].txt", "delete.txt"]);
        let moved = super::commit_with_locks(&root, "safe", selected, &locks).await.unwrap();
        assert!(moved.is_empty());
        assert_eq!(git(&["diff", "--name-only", "HEAD^", "HEAD"]),
                   "delete.txt\nmine.SLDASM\nnew [1].txt\n");
        assert_eq!(git(&["show", ":rib.SLDPRT"]), "edited");
        assert_eq!(git(&["show", "HEAD:rib.SLDPRT"]), "rib.SLDPRT");
        let mut released = fixture_locks();
        released.theirs.clear();
        let moved = super::commit_with_locks(&root, "move", share(&["renamed.SLDASM"]), &released)
            .await.unwrap();
        assert_eq!(moved, vec![("old.SLDASM".into(), "renamed.SLDASM".into())]);
        let err = super::commit_with_locks(&root, "wait", share(&["mine.SLDASM"]), &locks)
            .await.unwrap_err();
        assert_eq!(err.code, "WAITING_LOCKED");
        fs::remove_dir_all(&root).unwrap();
    }

    // A teammate can acquire a lock in the gap between verification and push.
    // Exercise Git's actual hook output and retry against a local bare remote.
    #[cfg(unix)]
    #[tokio::test]
    async fn rejected_push_keeps_commit_for_retry() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let root = share_repo();
        let git = |args: &[&str]| git(&root, args);
        git(&["init", "-q", "--bare", ".git/remote"]);
        git(&["remote", "add", "origin", ".git/remote"]);
        fs::write(root.join("rib.SLDPRT"), "base").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["push", "-qu", "origin", "HEAD"]);
        let hook = root.join(".git/hooks/pre-push");
        fs::write(&hook, r#"#!/bin/sh
echo 'Unable to push locked files:'
echo '* rib.SLDPRT - alice (refs: Prototype-1)'
echo 'Cannot update locked files.' >&2
exit 1
"#).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("rib.SLDPRT"), "my work").unwrap();
        let mut locks = fixture_locks();
        locks.theirs.clear();
        super::commit_with_locks(&root, "safe", vec!["rib.SLDPRT".into()], &locks).await.unwrap();
        let commit = git(&["rev-parse", "HEAD"]);
        let err = super::push_now(&root).await.unwrap_err();
        assert_eq!(err.code, "PUSH_LOCKED");
        assert_eq!(err.detail.unwrap()["files"][0], "rib.SLDPRT - alice (refs: Prototype-1)");
        assert!(super::unpushed_paths(&root).await.unwrap().contains("rib.SLDPRT"));
        fs::remove_file(hook).unwrap();
        assert!(super::push_now(&root).await.unwrap().pushed);
        assert_eq!(git(&["rev-parse", "@{u}"]), commit);
        fs::remove_dir_all(&root).unwrap();
    }
}
