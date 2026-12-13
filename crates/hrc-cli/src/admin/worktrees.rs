//! Completed-task linked worktree audit and non-force removal (T-13050).
use crate::client::Daemon;
use crate::js;
use crate::process::{Run, run};
use crate::{Error, Result, parse::Parsed};
use serde_json::{Map, Value, json};
use std::path::Path;

const DEAD_RUNTIME_STATUSES: [&str; 8] = [
    "dead",
    "stale",
    "terminated",
    "stopped",
    "failed",
    "disposed",
    "crashed",
    "exited",
];

fn diagnostic(result: &Run) -> String {
    [
        result.error.as_deref().unwrap_or_default(),
        &result.stderr,
        &result.stdout,
    ]
    .into_iter()
    .map(js::trim)
    .find(|s| !s.is_empty())
    .map(str::to_owned)
    .unwrap_or_else(|| {
        format!(
            "exit {}",
            result
                .status
                .map_or_else(|| "unknown".into(), |s| s.to_string())
        )
    })
}

#[cfg(windows)]
fn resolve(segments: &[&str]) -> String {
    let joined: std::path::PathBuf = segments.iter().collect();
    std::path::absolute(&joined)
        .unwrap_or(joined)
        .display()
        .to_string()
}

#[cfg(unix)]
/// node:path `resolve` against the process cwd (lexical, no symlinks).
fn resolve(segments: &[&str]) -> String {
    let mut joined = String::new();
    let mut absolute = false;
    for segment in segments.iter().rev().filter(|s| !s.is_empty()) {
        joined = format!("{segment}/{joined}");
        if segment.starts_with('/') {
            absolute = true;
            break;
        }
    }
    if !absolute {
        let cwd = std::env::current_dir().unwrap_or_default();
        joined = format!("{}/{joined}", cwd.display());
    }
    let mut parts: Vec<&str> = vec![];
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

#[cfg(unix)]
/// node:path `relative` between two resolved absolute paths.
fn relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

fn expand_home(path: &str) -> String {
    let home = hrc_common::home().ok().unwrap_or_else(|| {
        std::env::home_dir()
            .unwrap_or_default()
            .display()
            .to_string()
    });
    if path == "~" {
        return home;
    }
    match path.strip_prefix("~/") {
        Some(rest) if home.is_empty() => rest.into(),
        Some(rest) => format!("{home}/{rest}"),
        None => path.into(),
    }
}

fn is_dir(path: &str) -> bool {
    Path::new(path).is_dir()
}

/// hrc-core `ownerTaskTokens` (`/(?<!\d)T-\d+(?!\d)/g`), deduplicated.
fn task_tokens(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let mut tokens: Vec<String> = vec![];
    let mut i = 0;
    while i + 2 < bytes.len() {
        let preceded = i > 0 && bytes[i - 1].is_ascii_digit();
        let digits = bytes[i + 2..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if !preceded && bytes[i] == b'T' && bytes[i + 1] == b'-' && digits > 0 {
            let token = value[i..i + 2 + digits].to_owned();
            if !tokens.contains(&token) {
                tokens.push(token);
            }
            i += 2 + digits;
        } else {
            i += 1;
        }
    }
    tokens
}

/// hrc-core `taskOwnerId`: the owner of an exact task or subtask id.
fn task_owner_id(value: &str) -> Option<String> {
    let owner = value
        .get(..7)
        .filter(|o| o.starts_with("T-") && o[2..].bytes().all(|b| b.is_ascii_digit()))?;
    let rest = &value[7..];
    let slug_ok = |slug: &str| {
        let b = slug.as_bytes();
        !b.is_empty()
            && b[0].is_ascii_lowercase()
            && b[b.len() - 1].is_ascii_lowercase() | b[b.len() - 1].is_ascii_digit()
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    };
    (value.len() <= 64 && (rest.is_empty() || rest.strip_prefix('.').is_some_and(slug_ok)))
        .then(|| owner.to_owned())
}

struct Occupancy {
    runtime_id: String,
    status: String,
    project_id: Option<String>,
    task_id: Option<String>,
    cwd: Option<String>,
}

/// Daemon-owned, paginated occupancy projection. Older daemons must refuse,
/// rather than silently discard the cwd part of the safety check.
fn live_occupancies() -> Result<Vec<Occupancy>> {
    let mut occupancies = vec![];
    let mut runtimes = Daemon::diagnostic()?.runtimes(vec![
        ("all".into(), "true".into()),
        ("omitState".into(), "true".into()),
        ("worktreeOccupancy".into(), "true".into()),
    ])?;
    // Bun listAll orders by created_at/runtime_id, whereas the socket list
    // prioritizes statuses. Preserve the first occupant named in its report.
    runtimes.sort_by(|a, b| {
        (a["createdAt"].as_str(), a["runtimeId"].as_str())
            .cmp(&(b["createdAt"].as_str(), b["runtimeId"].as_str()))
    });
    for runtime in runtimes {
        let runtime_id = runtime["runtimeId"].as_str().unwrap_or_default().to_owned();
        let status = runtime["status"].as_str().unwrap_or_default().to_owned();
        if DEAD_RUNTIME_STATUSES.contains(&status.as_str()) {
            continue;
        }
        if !runtime["worktreeOccupancy"].is_object() {
            return Err(Error::failure(
                "HRC daemon does not serve worktree occupancy; activate a compatible daemon before pruning",
            ));
        }
        occupancies.push(Occupancy {
            runtime_id,
            status,
            project_id: runtime["identity"]["projectId"].as_str().map(str::to_owned),
            task_id: runtime["identity"]["taskId"].as_str().map(str::to_owned),
            cwd: runtime["worktreeOccupancy"]["cwd"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        });
    }
    Ok(occupancies)
}

#[cfg(windows)]
fn path_contains(root: &str, candidate: &str) -> bool {
    // An inaccessible or stale cwd cannot prove the worktree is unoccupied.
    if !Path::new(candidate).is_absolute() {
        return true;
    }
    match (
        std::fs::canonicalize(root),
        std::fs::canonicalize(candidate),
    ) {
        (Ok(root), Ok(candidate)) => candidate.starts_with(root),
        _ => true,
    }
}

#[cfg(unix)]
fn path_contains(root: &str, candidate: &str) -> bool {
    if !candidate.starts_with('/') {
        return false;
    }
    let canonical = |p: &str| {
        std::fs::canonicalize(p)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| resolve(&[p]))
    };
    let suffix = relative(&canonical(root), &canonical(candidate));
    suffix.is_empty() || (!suffix.starts_with("..") && !suffix.starts_with('/'))
}

fn occupying<'a>(
    occupancies: &'a [Occupancy],
    project: &str,
    path: &str,
    tasks: &[String],
) -> Option<&'a Occupancy> {
    occupancies.iter().find(|runtime| {
        if let Some(cwd) = &runtime.cwd {
            return path_contains(path, cwd);
        }
        let task = runtime
            .task_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|selector| {
                task_owner_id(selector).or_else(|| {
                    let digits = selector.strip_prefix("T-")?;
                    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                        .then(|| selector.to_owned())
                })
            });
        runtime.project_id.as_deref() == Some(project) && task.is_some_and(|t| tasks.contains(&t))
    })
}

fn project_id(project: &Value) -> Option<String> {
    ["slug", "path", "title"]
        .iter()
        .find_map(|k| project.get(*k).filter(|v| !v.is_null()))
        .map(js::display)
}

fn project_root(project: &Value) -> Option<String> {
    if let Some(root) = project.get("root").filter(|r| super::truthy(Some(r))) {
        return Some(resolve(&[&expand_home(&js::display(root))]));
    }
    let relative = ["path", "slug"]
        .iter()
        .find_map(|k| project.get(*k).filter(|v| !v.is_null()))
        .filter(|v| super::truthy(Some(v)))?;
    let configured = std::env::var("HRC_PROJECT_SEARCH_ROOTS")
        .ok()
        .and_then(|roots| {
            std::env::split_paths(&roots).find_map(|path| {
                let root = js::trim(path.to_str()?);
                (!root.is_empty()).then(|| root.to_owned())
            })
        });
    let search = resolve(&[&expand_home(
        configured.as_deref().unwrap_or("~/praesidium"),
    )]);
    Some(resolve(&[&search, &js::display(relative)]))
}

// Same explicit owner path as the platform recipes (20ce0810/T-12651).
fn wrkq(args: &[&str]) -> Run {
    let owner = expand_home("~/.local/bin/wrkq");
    crate::process::run_bounded(&owner, args, std::time::Duration::from_secs(15))
}

fn projects() -> Result<Vec<Value>> {
    let label = "wrkq projects failed";
    let result = wrkq(&["projects", "--json"]);
    if result.status != Some(0) {
        return Err(Error::failure(format!("{label}: {}", diagnostic(&result))));
    }
    match serde_json::from_str::<Value>(&result.stdout) {
        Ok(Value::Array(projects)) => Ok(projects),
        Ok(_) => Err(Error::failure(format!("{label}: response is not an array"))),
        Err(e) => Err(Error::failure(format!("{label}: {e}"))),
    }
}

/// worktree-prune.ts `defaultTaskReader`: a genuine miss is `None`, any other
/// failure is infrastructure and must not read as task state.
fn task_state(task: &str) -> std::result::Result<Option<Value>, String> {
    let result = wrkq(&["cat", task, "--json"]);
    if result.status != Some(0) {
        if result.stderr.to_lowercase().contains("task not found") {
            return Ok(None);
        }
        return Err(format!("wrkq cat {task} failed: {}", diagnostic(&result)));
    }
    match serde_json::from_str::<Value>(&result.stdout) {
        Ok(Value::Array(records)) => Ok(records.first().and_then(|r| r.get("state")).cloned()),
        Ok(_) => Ok(None),
        Err(_) => Err(format!("wrkq cat {task} returned unparseable JSON")),
    }
}

struct Worktree {
    path: String,
    branch: Option<String>,
}

fn parse_porcelain(output: &str) -> Vec<Worktree> {
    let mut worktrees = vec![];
    let mut current: Option<Worktree> = None;
    for line in output.split('\n') {
        if let Some(path) = line.strip_prefix("worktree ") {
            worktrees.extend(current.take());
            current = Some(Worktree {
                path: path.into(),
                branch: None,
            });
        } else if let (Some(worktree), Some(branch)) =
            (current.as_mut(), line.strip_prefix("branch "))
        {
            worktree.branch = Some(branch.strip_prefix("refs/heads/").unwrap_or(branch).into());
        } else if line.is_empty() {
            worktrees.extend(current.take());
        }
    }
    worktrees.extend(current);
    worktrees
}

pub(super) fn command(args: &Parsed<'_>, audit: bool) -> Result<()> {
    if !audit && args.flag("dry-run") && args.flag("yes") {
        return Err(Error::failure("--dry-run and --yes are mutually exclusive"));
    }
    let apply = !audit && args.flag("yes");
    let mode = if apply { "apply" } else { "dry-run" };
    let project_filter = args.value("project").filter(|p| !p.is_empty());
    let root_override = args.value("root").filter(|r| !r.is_empty());
    let projects = match (project_filter, root_override) {
        (Some(id), Some(root)) => vec![json!({"slug": id, "root": root})],
        _ => projects()?,
    };
    let selected: Vec<&Value> = match project_filter {
        Some(id) => projects
            .iter()
            .filter(|p| project_id(p).as_deref() == Some(id))
            .collect(),
        None => projects.iter().collect(),
    };
    if root_override.is_some() && project_filter.is_none() {
        return Err(Error::usage(
            "--root requires --project. Retry with: hrc admin worktrees prune --project <id> --root <path>",
        ));
    }
    if let Some(id) = project_filter
        && selected.is_empty()
    {
        let known: Vec<String> = projects.iter().filter_map(project_id).collect();
        return Err(Error::usage(format!(
            "unknown project: {id}. Known projects: {}. List projects with: wrkq projects --json",
            if known.is_empty() {
                "(none)".into()
            } else {
                known.join(", ")
            }
        )));
    }

    let mut results: Vec<Value> = vec![];
    let mut inspected = 0;
    let mut occupancies: Option<Vec<Occupancy>> = None;
    for project in selected {
        let (Some(id), Some(root)) = (
            project_id(project).filter(|i| !i.is_empty()),
            project_root(project),
        ) else {
            continue;
        };
        if !Path::new(&root).exists() {
            continue;
        }
        inspected += 1;
        let result = |path: &str,
                      branch: Option<&str>,
                      tasks: &[String],
                      disposition: &str,
                      reason: String| {
            let mut row = Map::new();
            row.insert("projectId".into(), id.clone().into());
            row.insert("canonicalRoot".into(), root.clone().into());
            row.insert("path".into(), path.into());
            if let Some(branch) = branch.filter(|b| !b.is_empty()) {
                row.insert("branch".into(), branch.into());
            }
            row.insert("taskIds".into(), tasks.into());
            row.insert("disposition".into(), disposition.into());
            row.insert("reason".into(), reason.into());
            Value::Object(row)
        };
        if !is_dir(&format!("{root}/.git")) {
            results.push(result(
                &root,
                None,
                &[],
                "error",
                "project root is not a canonical checkout (.git directory required)".into(),
            ));
            continue;
        }
        let listed = run("git", &["-C", &root, "worktree", "list", "--porcelain"]);
        if listed.status != Some(0) {
            results.push(result(
                &root,
                None,
                &[],
                "error",
                format!("cannot list worktrees: {}", diagnostic(&listed)),
            ));
            continue;
        }
        for worktree in parse_porcelain(&listed.stdout) {
            let path = worktree.path.as_str();
            let branch = worktree.branch.as_deref();
            if resolve(&[path]) == resolve(&[&root]) {
                continue;
            }
            let Some(branch_name) = branch else {
                let tokens = task_tokens(path);
                if !tokens.is_empty() {
                    results.push(result(path, None, &tokens, "skipped", "detached worktree; task token from path; not eligible for automated pruning".into()));
                }
                continue;
            };
            let tokens = task_tokens(branch_name);
            if tokens.is_empty() {
                continue;
            }
            let skip = |reason: String| result(path, branch, &tokens, "skipped", reason);
            let error = |reason: String| result(path, branch, &tokens, "error", reason);
            if !is_dir(path) || !Path::new(&format!("{path}/.git")).is_file() {
                results.push(skip("worktree path is absent or not linked".into()));
                continue;
            }
            let mut states = vec![];
            let mut lookup_error = None;
            for task in &tokens {
                match task_state(task) {
                    Ok(state) => states.push((task, state)),
                    Err(message) => {
                        lookup_error = Some(message);
                        break;
                    }
                }
            }
            if let Some(message) = lookup_error {
                eprintln!("worktree-prune: task lookup failed for {path}: {message}");
                results.push(error(format!("task lookup failed: {message}")));
                continue;
            }
            let incomplete: Vec<String> = states
                .iter()
                .filter(|(_, state)| state.as_ref().is_none_or(|s| s != "completed"))
                .map(|(task, state)| {
                    let state = state
                        .as_ref()
                        .filter(|s| !s.is_null())
                        .map_or_else(|| "not-found".into(), js::display);
                    format!("{task}={state}")
                })
                .collect();
            if !incomplete.is_empty() {
                results.push(skip(format!(
                    "task not completed: {}",
                    incomplete.join(", ")
                )));
                continue;
            }
            if occupancies.is_none() {
                occupancies = Some(live_occupancies()?);
            }
            if let Some(runtime) = occupying(
                occupancies.as_deref().unwrap_or_default(),
                &id,
                path,
                &tokens,
            ) {
                results.push(skip(format!(
                    "live runtime {} ({}) occupies the worktree",
                    runtime.runtime_id, runtime.status
                )));
                continue;
            }
            let status = run(
                "git",
                &[
                    "-C",
                    path,
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                ],
            );
            if status.status != Some(0) {
                results.push(error(format!(
                    "cannot inspect worktree status: {}",
                    diagnostic(&status)
                )));
                continue;
            }
            if !js::trim(&status.stdout).is_empty() {
                results.push(skip("worktree is dirty".into()));
                continue;
            }
            let head = run("git", &["-C", path, "rev-parse", "HEAD"]);
            if head.status != Some(0) {
                results.push(error(format!(
                    "cannot resolve worktree HEAD: {}",
                    diagnostic(&head)
                )));
                continue;
            }
            let merged = run(
                "git",
                &[
                    "-C",
                    &root,
                    "merge-base",
                    "--is-ancestor",
                    js::trim(&head.stdout),
                    "HEAD",
                ],
            );
            match merged.status {
                Some(1) => {
                    results.push(skip(
                        "worktree HEAD is not merged into canonical HEAD".into(),
                    ));
                    continue;
                }
                Some(0) => {}
                _ => {
                    results.push(error(format!(
                        "cannot verify merge ancestry: {}",
                        diagnostic(&merged)
                    )));
                    continue;
                }
            }
            if !apply {
                results.push(result(
                    path,
                    branch,
                    &tokens,
                    "would-prune",
                    "completed, clean, and merged; branch will be preserved".into(),
                ));
                continue;
            }
            // Match Bun's final occupancy recheck. Git performs the final dirty
            // check; deliberately omit --force and preserve every branch ref.
            if let Some(runtime) = occupying(&live_occupancies()?, &id, path, &tokens) {
                results.push(skip(format!(
                    "live runtime {} ({}) occupied the worktree before removal",
                    runtime.runtime_id, runtime.status
                )));
                continue;
            }
            let removed = run("git", &["-C", &root, "worktree", "remove", path]);
            if removed.status != Some(0) {
                results.push(error(format!(
                    "git refused worktree removal: {}",
                    diagnostic(&removed)
                )));
                continue;
            }
            results.push(result(
                path,
                branch,
                &tokens,
                "pruned",
                "removed linked worktree; branch preserved".into(),
            ));
        }
    }

    let count = |d: &str| results.iter().filter(|r| r["disposition"] == d).count();
    let report = json!({
        "mode": mode,
        "projectsInspected": inspected,
        "summary": {
            "matched": results.len(),
            "wouldPrune": count("would-prune"),
            "pruned": count("pruned"),
            "skipped": count("skipped"),
            "errors": count("error"),
        },
    });
    let (would_prune, pruned, skipped, errors) = (
        count("would-prune"),
        count("pruned"),
        count("skipped"),
        count("error"),
    );
    if args.flag("json") {
        let mut ordered = Map::new();
        ordered.insert("mode".into(), report["mode"].clone());
        ordered.insert(
            "projectsInspected".into(),
            report["projectsInspected"].clone(),
        );
        ordered.insert("results".into(), results.into());
        ordered.insert("summary".into(), report["summary"].clone());
        crate::print_json(&Value::Object(ordered));
        return Ok(());
    }
    let mut lines = vec![format!("worktree prune ({mode})")];
    for r in &results {
        let tasks = r["taskIds"].as_array().filter(|t| !t.is_empty()).map(|t| {
            format!(
                " {}",
                t.iter().map(js::display).collect::<Vec<_>>().join(",")
            )
        });
        lines.push(format!(
            "[{}] {}{} {}: {}",
            js::display(&r["disposition"]),
            js::display(&r["projectId"]),
            tasks.unwrap_or_default(),
            js::display(&r["path"]),
            js::display(&r["reason"])
        ));
    }
    lines.push(format!(
        "summary: projects={inspected} matched={} would-prune={would_prune} pruned={pruned} skipped={skipped} errors={errors}",
        results.len()
    ));
    crate::cli_print!("{}\n", lines.join("\n"));
    Ok(())
}
