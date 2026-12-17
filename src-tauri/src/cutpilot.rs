//! Read only the tracking ref fetched by SolidLocker's normal Git sync.
//! The optional launcher is local to the user, never read from the repository.
use crate::{
    error::{AppError, AppResult},
    proc::run_git_ok,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

pub const BRANCH: &str = "cutpilot-data";

pub fn check_branch(name: &str) -> AppResult<()> {
    if name == BRANCH {
        return Err(AppError::quiet(
            "BRANCH",
            "cutpilot-data is reserved for manufacturing records.",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Document {
    version: u32,
    repository: String,
    assemblies: Vec<Assembly>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Assembly {
    branch: String,
    assembly: String,
    configuration: Option<String>,
    updated_at: String,
    files: HashMap<String, String>,
    parts: Vec<Part>,
}
#[derive(Deserialize)]
struct Part {
    name: String,
    included: bool,
    quantity: u32,
    spare: Option<u32>,
    cut: u32,
    previous: u32,
    files: Vec<String>,
}
#[derive(Serialize)]
pub struct Status {
    branch: String,
    assembly: String,
    configuration: Option<String>,
    updated: String,
    cut: u64,
    total: u64,
    stale: bool,
    manufactured: Vec<Manufactured>,
}
#[derive(Serialize)]
struct Manufactured {
    name: String,
    files: Vec<String>,
    pieces: u64,
    changed: bool,
}

fn summarize(a: Assembly, tree: &HashMap<&str, &str>) -> Status {
    let changed = |path: &String| match (tree.get(path.as_str()), a.files.get(path)) {
        (Some(actual), Some(expected)) => *actual != expected,
        _ => true,
    };
    let mut status = Status {
        stale: a.files.keys().any(changed),
        branch: a.branch,
        assembly: a.assembly,
        configuration: a.configuration,
        updated: a.updated_at,
        cut: 0,
        total: 0,
        manufactured: Vec::new(),
    };
    for part in a.parts {
        if part.included {
            let target = u64::from(part.quantity) + u64::from(part.spare.unwrap_or(0));
            status.total += target;
            status.cut += target.min(u64::from(part.cut));
        }
        let pieces = u64::from(part.cut) + u64::from(part.previous);
        if pieces > 0 {
            status.manufactured.push(Manufactured {
                name: part.name,
                pieces,
                changed: part.previous > 0 || part.files.iter().any(changed),
                files: part.files,
            });
        }
    }
    status
}

fn invalid() -> AppError {
    AppError::quiet(
        "CUTPILOT",
        "Cutting progress is unavailable. Check the tracking branch in CutPilot.",
    )
}
pub async fn progress(root: &Path, repo: &str, branch: &str) -> AppResult<Vec<Status>> {
    let found = run_git_ok(
        root,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/remotes/origin/cutpilot-data",
        ],
        10,
    )
    .await?;
    let head = found.stdout.trim();
    if head.is_empty() {
        return Ok(Vec::new());
    }
    if !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let object = format!("{head}:production.json");
    let size = run_git_ok(root, &["cat-file", "-s", &object], 10).await?;
    if size.stdout.trim().parse::<usize>().unwrap_or(usize::MAX) > 8 * 1024 * 1024 {
        return Err(invalid());
    }
    let content = run_git_ok(root, &["cat-file", "blob", &object], 15).await?;
    // The UI can still hold the previous branch during a checkout. Never
    // compare its production records with the new branch's working tree.
    let current = run_git_ok(root, &["branch", "--show-current"], 10).await?;
    if branch.is_empty() || current.stdout.trim() != branch {
        return Ok(Vec::new());
    }
    let reference = format!("refs/heads/{branch}");
    let output = run_git_ok(root, &["ls-tree", "-rz", &reference], 15).await?;
    let tree: HashMap<_, _> = output
        .stdout
        .split('\0')
        .filter_map(|row| {
            let (meta, path) = row.split_once('\t')?;
            Some((path, meta.split_whitespace().last()?))
        })
        .collect();
    read(&content.stdout, repo, branch, &tree)
}

fn supported_model(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".sldasm") || lower.ends_with(".sldprt")
}

pub fn read(
    content: &str,
    repo: &str,
    branch: &str,
    tree: &HashMap<&str, &str>,
) -> AppResult<Vec<Status>> {
    if content.len() > 8 * 1024 * 1024 {
        return Err(invalid());
    }
    let doc: Document = serde_json::from_str(content).map_err(|_| invalid())?;
    if doc.version != 1 || !doc.repository.eq_ignore_ascii_case(repo) {
        return Err(invalid());
    }
    Ok(doc
        .assemblies
        .into_iter()
        .filter(|a| a.branch == branch && supported_model(&a.assembly))
        .map(|a| summarize(a, tree))
        .collect())
}

#[derive(Deserialize)]
struct Launcher {
    executable: PathBuf,
    root: Option<PathBuf>,
}
fn launcher(config: &Path) -> Option<Launcher> {
    let data = std::fs::read(config.join("CutPilot").join("solidlocker.json")).ok()?;
    let cmd: Launcher = serde_json::from_slice(&data).ok()?;
    if !cmd.executable.is_absolute() || !cmd.executable.is_file() {
        return None;
    }
    let name = cmd.executable.file_stem()?.to_str()?.to_lowercase();
    match &cmd.root {
        None if name == "cutpilot" => Some(cmd),
        Some(dir)
            if name == "electron"
                && dir.is_absolute()
                && dir.join("electron/main.cjs").is_file() =>
        {
            Some(cmd)
        }
        _ => None,
    }
}
pub fn recent(config: &Path, repo: &str, branch: &str) -> Option<String> {
    let bytes = std::fs::read(config.join("CutPilot/workspaces/recent.json")).ok()?;
    let records: Vec<serde_json::Value> = serde_json::from_slice(&bytes).ok()?;
    records.iter().find_map(|item| {
        let git = item.get("git")?;
        let path = git["assembly"].as_str()?;
        (git["repository"].as_str()?.eq_ignore_ascii_case(repo)
            && git["branch"] == branch
            && supported_model(path))
        .then(|| path.to_owned())
    })
}

pub fn available(config: &Path) -> bool {
    launcher(config).is_some()
}

pub async fn open(root: &Path, config: &Path, assembly: &str, branch: &str) -> AppResult<()> {
    let cmd = launcher(config).ok_or_else(|| {
        AppError::quiet("CUTPILOT", "Open CutPilot once to enable this shortcut.")
    })?;
    let invalid_path = || {
        AppError::quiet(
            "CUTPILOT",
            "Select a tracked assembly or part on the current branch.",
        )
    };
    if !supported_model(assembly)
        || assembly
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == ".." || s.contains(['\\', ':']))
        || !root.join(assembly).is_file()
    {
        return Err(invalid_path());
    }
    let current = run_git_ok(root, &["symbolic-ref", "--short", "HEAD"], 10).await?;
    if current.stdout.trim() != branch {
        return Err(invalid_path());
    }
    let remote = run_git_ok(root, &["remote", "get-url", "origin"], 10).await?;
    let repo = crate::repo::parse_slug_from_remote(&remote.stdout).ok_or_else(invalid_path)?;
    let payload =
        serde_json::json!({"repository":repo,"branch":branch,"assembly":assembly,"folder":root});
    let mut process = std::process::Command::new(cmd.executable);
    if let Some(dir) = cmd.root {
        process.arg(dir);
    }
    process
        .arg(format!(
            "--solidlocker={}",
            URL_SAFE_NO_PAD.encode(payload.to_string())
        ))
        .spawn()
        .map_err(|_| {
            AppError::quiet(
                "CUTPILOT",
                "Could not open CutPilot. Launch it once and try again.",
            )
        })?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn parts_and_assemblies_are_supported_models_on_the_current_branch() {
        let item = |name: &str, branch: &str| serde_json::json!({
            "branch": branch, "assembly": name, "updatedAt": "2026-12-01T00:00:00Z",
            "files": {}, "parts": []
        });
        let content = serde_json::json!({
            "version": 1, "repository": "team/plane",
            "assemblies": [
                item("Wing/Rib.SlDPrT", "main"), item("Plane.SLDASM", "main"),
                item("Other.SLDPRT", "other"), item("Rib.sldprt.bak", "main")
            ]
        });
        let rows = read(&content.to_string(), "team/plane", "main", &HashMap::new()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].assembly, "Wing/Rib.SlDPrT");
        assert_eq!(rows[1].assembly, "Plane.SLDASM");
    }

    #[tokio::test]
    async fn fetched_progress_is_read_only_scoped_and_compares_dependency_blobs() {
        let root = std::env::temp_dir().join(format!("solidlocker-cuts-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        fs::write(root.join("master sketch.txt"), "original").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "CAD"]);
        let sha = git(&["rev-parse", "HEAD:master sketch.txt"]);
        assert!(progress(&root, "team/cad", "main")
            .await
            .unwrap()
            .is_empty());
        git(&["switch", "--orphan", "cutpilot-data"]);
        let doc = serde_json::json!({"version":1,"repository":"team/cad","assemblies":[{
            "assembly":"Plane.SLDASM","branch":"main","updatedAt":"2026-12-01T00:00:00Z","files":{"master sketch.txt":sha},
            "parts":[{"included":true,"quantity":2,"spare":1,"cut":5,"previous":0,"name":"Rib","files":["master sketch.txt"]},
                     {"included":true,"quantity":2,"cut":0,"previous":0,"name":"Spar","files":[]}]
        }]});
        fs::write(root.join("production.json"), doc.to_string()).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "manufacturing"]);
        git(&["update-ref", "refs/remotes/origin/cutpilot-data", "HEAD"]);
        git(&["switch", "main"]);
        assert!(crate::repo::remote_branches(&root)
            .await
            .unwrap()
            .is_empty());
        assert!(progress(&root, "team/cad", "other")
            .await
            .unwrap()
            .is_empty());
        let data = progress(&root, "TEAM/CAD", "main").await.unwrap();
        assert_eq!((data[0].cut, data[0].total), (3, 5));
        assert!(!data[0].stale);
        fs::write(root.join("master sketch.txt"), "modified").unwrap();
        git(&["commit", "-qam", "change master"]);
        let data = progress(&root, "team/cad", "main").await.unwrap();
        assert!(data[0].manufactured[0].changed);
        assert_eq!(data[0].manufactured[0].pieces, 5);
        assert_eq!(data[0].branch, "main");
        git(&["switch", "-c", "Prototype-2"]);
        // Same file and SHA, but no production record on this branch.
        for request in ["main", "Prototype-2"] {
            assert!(progress(&root, "team/cad", request).await.unwrap().is_empty());
        }
        git(&["switch", "main"]);
        assert_eq!(git(&["branch", "--show-current"]), "main");
        assert!(git(&["status", "--porcelain"]).is_empty());
        assert!(!available(&root));
        fs::remove_dir_all(root).unwrap();
    }
}
