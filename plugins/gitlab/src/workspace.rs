//! Multi-repository workspaces: a workspace root can hold several independent Git
//! repositories (the window's own, plus ones in child folders). The merge request
//! views show the repository picked with the list's Repository button; without a
//! pick the window's own repository wins, and a workspace whose window repository
//! has no GitLab remote falls back to its only GitLab repository.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use openidea_plugin::host::{self, storage};
use openidea_plugin::{Error, PickItem, Project, RepositoryStatus};
use serde::Serialize;

use crate::api;
use crate::branch;
use crate::Repo;

/// The prefix of the stored picks: `workspace-repo:<workspace root>` is the absolute root of the
/// workspace repository the merge request views show. One pick per workspace root, because the
/// plugin's storage is shared by every window of the plugin instance.
const SELECTED_KEY: &str = "workspace-repo";

/// Child repositories probed with `git` per discovery run.
const MAX_CHILDREN: usize = 128;

/// Maximum folder nesting depth scanned for non-submodule nested repositories (e.g. `a/b/c/d`).
const MAX_DEPTH: usize = 4;

/// Hard cap on `project.exists` probes per discovery run to stay comfortably within WASM CPU fuel.
const MAX_EXISTS_PROBES: usize = 2048;

/// Maximum entries consumed per `find_files` or ignored-directory scan.
const MAX_SCAN_ENTRIES: usize = 4096;

/// Maximum ignored container directories expanded via `git ls-files --others`.
const MAX_IGNORED_DIRS: usize = 16;

/// Maximum index entries inspected in `git ls-files --stage -z` when looking for `160000` gitlinks.
const MAX_STAGE_ENTRIES: usize = 100_000;

/// Heavy dependency/build directories never descended into when discovering child repositories.
const SKIPPED_DIRS: &[&str] = &["node_modules", "target", "dist", "build", "vendor"];

/// A GitLab repository of the workspace: the window's own or an independent one in a child folder.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceRepo {
    /// Absolute repository root.
    pub root: String,
    /// `group/name` on the configured GitLab server.
    pub path: String,
    /// The git remote pointing at it (`origin` first, as git does).
    pub remote: String,
    /// The checked-out branch, when it could be read (`None` on a detached head).
    pub branch: Option<String>,
    /// The checked-out commit, when it could be read.
    pub commit: Option<String>,
}

impl WorkspaceRepo {
    fn into_repo(self) -> Repo {
        Repo {
            status: RepositoryStatus { root: self.root, branch: self.branch, commit: self.commit, ..RepositoryStatus::default() },
            path: self.path,
            remote: self.remote,
        }
    }
}

/// The storage key of the workspace rooted at `workspace_root`'s pick.
fn selected_key(workspace_root: &str) -> String {
    format!("{SELECTED_KEY}:{}", workspace_root.trim_end_matches(['/', '\\']))
}

/// The picked repository root of the workspace rooted at `workspace_root`, or `None` for the window's own.
pub fn selected(workspace_root: &str) -> Option<String> {
    storage::get(&selected_key(workspace_root)).ok().flatten().filter(|root| !root.is_empty())
}

/// Stores the pick of the workspace rooted at `workspace_root`; `None` or an empty root clears it.
pub fn select(workspace_root: &str, picked: Option<&str>) -> Result<(), Error> {
    match picked.filter(|picked| !picked.is_empty()) {
        Some(picked) => storage::set(&selected_key(workspace_root), picked),
        None => storage::delete(&selected_key(workspace_root)),
    }
}

thread_local! {
    /// The GitLab repositories found, keyed by (workspace root, server); dropped by [`forget`].
    static CACHE: RefCell<BTreeMap<(String, String), Vec<WorkspaceRepo>>> = const { RefCell::new(BTreeMap::new()) };
}

/// Drops the discovery cache: the next use walks the workspace again.
pub fn forget() {
    CACHE.with(|cache| cache.borrow_mut().clear());
}

/// The GitLab repositories of the workspace, the window's own first. Cached per workspace root and
/// server until [`forget`] runs, so two windows of different workspaces keep their entries instead
/// of evicting each other's.
pub fn repositories(project: &Project, root: &str) -> Vec<WorkspaceRepo> {
    let key = (root.to_owned(), api::server());
    if let Some(repos) = CACHE.with(|cache| cache.borrow().get(&key).cloned()) {
        return repos;
    }

    let repos = discover(project, root);
    CACHE.with(|cache| cache.borrow_mut().insert(key, repos.clone()));
    repos
}

/// The repository the merge request views show: the pick while it is still a
/// workspace repository, else the window's own, else the workspace's only GitLab
/// repository (a window repository without a GitLab remote defers to it).
pub fn resolve(project: &Project) -> Result<Repo, Error> {
    // Without `project.read` there is no workspace discovery; the window's own repository still works.
    let root = project.root().ok();
    let status = project.vcs_status()?;
    let in_repository = status.is_some();

    if let Some(workspace) = root.as_deref()
        && let Some(picked) = selected(workspace)
    {
        let picked = repositories(project, workspace).into_iter().find(|repo| same_root(&repo.root, &picked));
        match picked {
            Some(repo) => return Ok(repo.into_repo()),
            // The picked repository is gone or left the configured server: fall back to the default.
            None => select(workspace, None)?,
        }
    }

    if let Some((remote, path)) = gitlab_remote(&project.vcs_remotes()?) {
        return Ok(WorkspaceRepo {
            root: status.as_ref().map(|status| status.root.clone()).unwrap_or_default(),
            path,
            remote,
            branch: status.as_ref().and_then(|status| status.branch.clone()),
            commit: status.as_ref().and_then(|status| status.commit.clone()),
        }
        .into_repo());
    }

    let workspace = root.as_deref().map(|root| repositories(project, root)).unwrap_or_default();
    match workspace.as_slice() {
        [only] => Ok(only.clone().into_repo()),
        [] => Err(if in_repository { crate::NO_REMOTE } else { crate::NO_REPOSITORY }.into()),
        _ => Err("This workspace has several GitLab repositories. Pick one with Repository in the Merge Requests tab.".into()),
    }
}

/// Whether the workspace has repositories to pick from, so an unavailable list still offers the picker.
pub fn pickable(project: &Project) -> bool {
    project.root().map(|root| !repositories(project, &root).is_empty()).unwrap_or(false)
}

/// A repository entry rendered in the WebView searchable repository picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoPickerItem {
    /// Absolute repository root (selection key).
    pub root: String,
    /// Short repository name (last segment of `path`, e.g. `retail-h5-prepaid`).
    pub name: String,
    /// Full GitLab `group/name` path.
    pub path: String,
    /// Workspace-relative path (or `"this window"` for the window's own repository).
    pub place: String,
    /// Checked-out branch name when available.
    pub branch: Option<String>,
    /// Whether this entry is the window's own repository.
    pub is_window: bool,
    /// Whether this repository is currently active in the Merge Requests panel.
    pub selected: bool,
}

/// Payload sent to the WebView searchable repository picker dialog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoPickerPayload {
    /// Root of the currently active repository, if resolved.
    pub current_root: Option<String>,
    /// Repository containing the currently focused editor file when it differs from `current_root`.
    pub active_file_repo: Option<RepoPickerItem>,
    /// All discovered GitLab repositories in the workspace (window's own first).
    pub items: Vec<RepoPickerItem>,
}

/// Short repository name from a GitLab `group/name` path.
pub fn short_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().filter(|segment| !segment.is_empty()).unwrap_or(trimmed)
}

/// Label for the Merge Requests toolbar repository switcher button.
pub fn button_label(repo: Option<&Repo>) -> String {
    match repo {
        Some(repo) => {
            let name = short_name(&repo.path);
            if name.is_empty() { "Repository".to_owned() } else { name.to_owned() }
        }
        None => "Repository".to_owned(),
    }
}

/// Tooltip for the Merge Requests toolbar repository switcher button.
pub fn button_tooltip(repo: Option<&Repo>, workspace_root: Option<&str>) -> String {
    match repo {
        Some(repo) => match workspace_root {
            Some(root) => format!("{} ({})", repo.path, place(&repo.status.root, root)),
            None => repo.path.clone(),
        },
        None => "Switch GitLab repository".to_owned(),
    }
}

/// Human-readable location of `repo_root` within `window_root`.
pub fn place(repo_root: &str, window_root: &str) -> String {
    match same_root(repo_root, window_root) {
        true => "this window".to_owned(),
        false => relative_under(window_root, repo_root).unwrap_or_else(|| {
            repo_root.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(repo_root).to_owned()
        }),
    }
}

/// The pick list: every workspace repository, the window's own first.
pub fn pick_items(project: &Project, root: &str) -> Vec<PickItem> {
    repositories(project, root).iter().map(|repo| PickItem::new(&repo.root, &label(repo, root))).collect()
}

/// Builds the searchable repository picker payload for the WebView dialog.
pub fn picker_payload(project: &Project, workspace_root: &str, active_file: Option<&str>) -> RepoPickerPayload {
    let repos = repositories(project, workspace_root);
    let current_root = resolve(project).ok().map(|repo| repo.status.root);
    let to_item = |repo: &WorkspaceRepo| RepoPickerItem {
        root: repo.root.clone(),
        name: short_name(&repo.path).to_owned(),
        path: repo.path.clone(),
        place: place(&repo.root, workspace_root),
        branch: repo.branch.clone(),
        is_window: same_root(&repo.root, workspace_root),
        selected: current_root.as_deref().is_some_and(|current| same_root(current, &repo.root)),
    };

    let items: Vec<RepoPickerItem> = repos.iter().map(to_item).collect();
    let active_file_repo = active_file
        .and_then(|file| find_containing(project, &repos, file))
        .map(to_item)
        .filter(|item| !item.selected);

    RepoPickerPayload { current_root, active_file_repo, items }
}

/// `path (place)` with the window's repository marked and child ones named by their path relative to the workspace.
fn label(repo: &WorkspaceRepo, window_root: &str) -> String {
    format!("{} ({})", repo.path, place(&repo.root, window_root))
}

/// Longest-root repository in `repos` containing `path`, skipping paths separated by an unowned nested `.git`.
fn find_containing<'a>(project: &Project, repos: &'a [WorkspaceRepo], path: &str) -> Option<&'a WorkspaceRepo> {
    let normalized = path.replace('\\', "/");
    let matched = repos
        .iter()
        .filter(|repo| within(&repo.root, &normalized))
        .max_by_key(|repo| repo.root.chars().count())?;

    if has_nested_git_between(project, &matched.root, &normalized) {
        return None;
    }

    Some(matched)
}

/// Whether there is a nested `.git` directory/file strictly between `repo_root` and `path`.
fn has_nested_git_between(project: &Project, repo_root: &str, path: &str) -> bool {
    let root = repo_root.trim_end_matches(['/', '\\']).replace('\\', "/");
    let path = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    if !within(&root, &path) {
        return false;
    }

    let mut dir = path.as_str();
    while !same_root(dir, &root) {
        if project.exists(&format!("{dir}/.git")).unwrap_or(false) {
            return true;
        }
        let Some((parent, _)) = dir.rsplit_once('/') else {
            break;
        };
        dir = parent;
    }

    false
}

/// Resolves the GitLab repository containing `file_path` for switching the Merge Requests panel.
/// Fast-paths files inside the window's own repository without running child discovery on single-repo workspaces.
pub fn repo_for_file(project: &Project, workspace_root: &str, file_path: &str) -> Option<Repo> {
    let normalized = file_path.replace('\\', "/");
    if selected(workspace_root).is_none() && in_window_repository(project, &normalized) {
        let status = project.vcs_status().ok().flatten()?;
        let (remote, path) = gitlab_remote(&project.vcs_remotes().ok()?)?;
        return Some(
            WorkspaceRepo {
                root: status.root,
                path,
                remote,
                branch: status.branch,
                commit: status.commit,
            }
            .into_repo(),
        );
    }

    let repos = repositories(project, workspace_root);
    if let Some(repo) = find_containing(project, &repos, &normalized) {
        return Some(repo.clone().into_repo());
    }

    if !within(workspace_root, &normalized) {
        return None;
    }

    // Retry once after dropping cache in case a new nested repository or submodule was added.
    forget();
    let refreshed = repositories(project, workspace_root);
    find_containing(project, &refreshed, &normalized).cloned().map(WorkspaceRepo::into_repo)
}

/// Relative path of `path` strictly under `root`, normalized with `/`.
fn relative_under(root: &str, path: &str) -> Option<String> {
    let root = root.trim_end_matches(['/', '\\']).replace('\\', "/");
    let path = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    if root.is_empty() {
        return None;
    }

    path.strip_prefix(&format!("{root}/")).filter(|rel| !rel.is_empty()).map(str::to_owned)
}

/// The workspace repository containing `path` (an editor file or selection), longest root first.
/// `None` without a pick for a path of the window's own repository: the window's repository serves
/// it, so single-repository workspaces never walk the workspace for a link.
pub fn containing(project: &Project, path: &str) -> Option<Repo> {
    let root = project.root().ok()?;
    let path = path.replace('\\', "/");
    if selected(&root).is_none() && in_window_repository(project, &path) {
        return None;
    }

    repositories(project, &root)
        .iter()
        .filter(|repo| within(&repo.root, &path))
        .max_by_key(|repo| repo.root.chars().count())
        .cloned()
        .map(WorkspaceRepo::into_repo)
}

/// Whether `path` is under the window's repository root with no `.git` entry (a nested
/// repository) between them.
fn in_window_repository(project: &Project, path: &str) -> bool {
    let Ok(Some(status)) = project.vcs_status() else {
        return false;
    };
    let root = status.root.trim_end_matches(['/', '\\']).replace('\\', "/");
    let path = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    if !within(&root, &path) {
        return false;
    }

    let mut dir = path.as_str();
    while !same_root(dir, &root) {
        if project.exists(&format!("{dir}/.git")).unwrap_or(false) {
            return false;
        }
        let Some((parent, _)) = dir.rsplit_once('/') else {
            break;
        };
        dir = parent;
    }

    true
}

/// `repo` with the commit checked out now. Discovery keeps each repository's commit until the
/// next VCS change event, which a window without events never gets, so links read it again.
pub fn with_live_commit(project: &Project, mut repo: Repo) -> Repo {
    match project.vcs_status() {
        Ok(Some(status)) if same_root(&status.root, &repo.status.root) => repo.status.commit = status.commit,
        _ => {
            if let Ok(commit) = branch::git_ok(project, &["-C", &repo.status.root, "rev-parse", "HEAD"]) {
                repo.status.commit = Some(commit.trim().to_owned()).filter(|commit| !commit.is_empty());
            }
        }
    }

    repo
}

/// Whether `root` is `path` itself or an ancestor of it, on either separator.
pub fn within(root: &str, path: &str) -> bool {
    let root = root.trim_end_matches(['/', '\\']).replace('\\', "/");
    let path = path.trim_end_matches(['/', '\\']).replace('\\', "/");
    if root.is_empty() {
        return false;
    }

    path == root || path.starts_with(&format!("{root}/"))
}

/// Equality of two repository roots, ignoring trailing separators and separator style.
pub fn same_root(a: &str, b: &str) -> bool {
    a.trim_end_matches(['/', '\\']).replace('\\', "/") == b.trim_end_matches(['/', '\\']).replace('\\', "/")
}

/// The window's repository (`origin` first, as git does) when it is on the configured GitLab server.
fn gitlab_remote(remotes: &[(String, String)]) -> Option<(String, String)> {
    remotes
        .iter()
        .filter_map(|(name, url)| api::project_path(url).map(|path| (name.clone(), path)))
        .min_by_key(|(name, _)| name != "origin")
}

/// The window's repository, then the independent child repositories (including nested ones and
/// git submodules) with a GitLab remote.
fn discover(project: &Project, root: &str) -> Vec<WorkspaceRepo> {
    // A call gets 5×10⁹ fuel; running discovery under a task gives 12× fuel and 60 s on large monorepos.
    let _task = host::begin_task("Discovering GitLab repositories", false);
    let root = root.trim_end_matches(['/', '\\']).to_owned();
    let mut repos = Vec::new();

    let status = project.vcs_status().ok().flatten();
    if let Some((remote, path)) = gitlab_remote(&project.vcs_remotes().unwrap_or_default()) {
        repos.push(WorkspaceRepo {
            root: status.as_ref().map(|status| status.root.clone()).unwrap_or_else(|| root.clone()),
            path,
            remote,
            branch: status.as_ref().and_then(|status| status.branch.clone()),
            commit: status.as_ref().and_then(|status| status.commit.clone()),
        });
    }

    let candidates = discover_candidates(project, &root, status.as_ref().map(|status| status.root.as_str()));
    let mut children = Vec::new();
    let mut discovered_git_dirs: Vec<String> = Vec::new();
    let mut probed = 0usize;
    let mut exists_probes = 0usize;
    let mut denied = false;

    // Phase 1: probe high-priority exact candidates (git submodules / gitlinks / `.git` files) first.
    for child in &candidates.priority {
        if probed >= MAX_CHILDREN || exists_probes >= MAX_EXISTS_PROBES {
            break;
        }
        exists_probes += 1;
        if !project.exists(&format!("{child}/.git")).unwrap_or(false) {
            continue;
        }
        discovered_git_dirs.push(child.clone());
        probed += 1;
        match probe_child(project, &root, child) {
            Ok(Some(repo)) => children.push(repo),
            Ok(None) => {}
            // Without the git permission child repositories stay undiscovered; the window's own still works.
            Err(Error::Denied(_)) => {
                denied = true;
                break;
            }
            Err(_) => {}
        }
    }

    // Phase 2: probe scanned directory prefixes shallowest-first, skipping descendants of found git dirs.
    if !denied {
        for child in &candidates.scanned {
            if probed >= MAX_CHILDREN || exists_probes >= MAX_EXISTS_PROBES {
                break;
            }
            if discovered_git_dirs.iter().any(|dir| within(dir, child)) {
                continue;
            }
            exists_probes += 1;
            if !project.exists(&format!("{child}/.git")).unwrap_or(false) {
                continue;
            }
            discovered_git_dirs.push(child.clone());
            probed += 1;
            match probe_child(project, &root, child) {
                Ok(Some(repo)) => children.push(repo),
                Ok(None) => {}
                Err(Error::Denied(_)) => break,
                Err(_) => {}
            }
        }
    }

    children.sort_by(|a, b| a.root.cmp(&b.root));
    repos.extend(children);
    repos
}

fn probe_child(project: &Project, root: &str, child: &str) -> Result<Option<WorkspaceRepo>, Error> {
    let remotes = child_remotes(project, child)?;
    let Some((remote, path)) = gitlab_remote(&remotes) else {
        return Ok(None);
    };
    let (branch, commit) = child_head(project, child).unwrap_or((None, None));
    Ok(Some(WorkspaceRepo { root: format!("{root}/{child}"), path, remote, branch, commit }))
}

struct Candidates {
    /// High-priority exact repository paths (git submodules, `160000` gitlinks, `.git` files, nested git dirs).
    priority: Vec<String>,
    /// Directory prefixes discovered via the project index and `git status`, ordered shallowest-first.
    scanned: Vec<String>,
}

/// Whether a single path segment is hidden (starts with `.`) or a heavy build/dependency directory.
fn is_skipped_segment(segment: &str) -> bool {
    segment.is_empty() || segment.starts_with('.') || SKIPPED_DIRS.contains(&segment)
}

/// Normalizes a relative path to forward slashes without leading `./` or trailing `/`.
fn normalize_relative(path: &str) -> String {
    let mut path = path.replace('\\', "/");
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.to_owned();
    }
    path.trim_matches('/').to_owned()
}

/// Whether `relative` is a safe, non-hidden, non-dependency candidate path.
fn is_valid_candidate(relative: &str) -> bool {
    !relative.is_empty()
        && !relative.chars().any(char::is_control)
        && relative.split('/').all(|segment| !is_skipped_segment(segment))
}

/// Strips `root` from `path` (when absolute under `root`) and returns the normalized project-relative path.
fn relative_to_root(path: &str, root: &str) -> Option<String> {
    let root_norm = root.trim_end_matches(['/', '\\']).replace('\\', "/");
    let path_norm = path.replace('\\', "/");
    let rel = if !root_norm.is_empty()
        && let Some(rest) = path_norm.strip_prefix(&root_norm)
    {
        rest.strip_prefix('/')?
    } else if path_norm.starts_with('/')
        || (path_norm.as_bytes().get(1) == Some(&b':') && path_norm.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
    {
        return None;
    } else {
        path_norm.as_str()
    };

    let rel = normalize_relative(rel);
    (!rel.is_empty()).then_some(rel)
}

/// Pushes valid directory prefixes of `relative` up to `max_depth`.
/// Stops immediately when encountering a hidden or skipped directory segment.
fn push_prefixes(out: &mut Vec<String>, relative: &str, include_last: bool, max_depth: usize) {
    let segments: Vec<&str> = relative.split('/').filter(|s| !s.is_empty()).collect();
    let dir_count = if include_last { segments.len() } else { segments.len().saturating_sub(1) };
    let mut prefix = String::new();
    for segment in segments.into_iter().take(dir_count.min(max_depth)) {
        if is_skipped_segment(segment) || segment.chars().any(char::is_control) {
            break;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        out.push(prefix.clone());
    }
}

/// Parses submodule `path = ...` entries from a `.gitmodules` file.
fn parse_gitmodules(content: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_submodule = false;
    for line in content.lines().take(10_000) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        if trimmed.starts_with('[') {
            in_submodule = trimmed.to_ascii_lowercase().starts_with("[submodule") && trimmed.ends_with(']');
            continue;
        }
        if !in_submodule {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("path") {
            continue;
        }
        let value = value.trim();
        let unquoted = match value.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            Some(inner) => inner,
            None => value.split(['#', ';']).next().unwrap_or(value).trim(),
        };
        let normalized = normalize_relative(unquoted);
        if is_valid_candidate(&normalized) {
            paths.push(normalized);
        }
    }
    paths
}

/// Extracts gitlink (`mode 160000`) paths from `git ls-files --stage -z` (or newline-separated) output.
fn parse_gitlinks(output: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in output.split(['\0', '\n']).take(MAX_STAGE_ENTRIES) {
        let Some(rest) = entry.strip_prefix("160000 ") else {
            continue;
        };
        let Some((_, path)) = rest.split_once('\t') else {
            continue;
        };
        let normalized = normalize_relative(path);
        if is_valid_candidate(&normalized) {
            paths.push(normalized);
        }
    }
    paths
}

/// Discovers candidate child repository paths under `root`:
/// - Source A (priority): `.gitmodules`, `git ls-files --stage -z` (`160000` gitlinks), and `**/.git` files.
/// - Source B (scanned): project index files up to depth `MAX_DEPTH`, plus untracked/ignored paths from
///   `git status --porcelain -z --ignored --untracked-files=normal` (with bounded expansion of ignored
///   container directories such as `packages/`).
fn discover_candidates(project: &Project, root: &str, repository_root: Option<&str>) -> Candidates {
    let mut priority: Vec<String> = Vec::new();
    let mut scanned: Vec<String> = Vec::new();

    // Source A1: `.gitmodules` in the workspace root (zero subprocesses).
    if repository_root.is_some_and(|repo| same_root(repo, root))
        && let Ok(gitmodules) = project.read_file(".gitmodules")
    {
        priority.extend(parse_gitmodules(&gitmodules));
    }

    // Source A2: `git ls-files --stage -z` gitlinks (1 git call, arbitrary nesting depth).
    if repository_root.is_some()
        && let Ok(stage) = branch::git_ok(project, &["ls-files", "--stage", "-z"])
    {
        priority.extend(parse_gitlinks(&stage));
    }

    // Source A3: explicit `.git` files if indexed/exposed by the host.
    for path in project.find_files("**/.git", 512).unwrap_or_default().into_iter().take(512) {
        if let Some(rel) = relative_to_root(&path, root)
            && let Some(dir) = rel.strip_suffix("/.git")
            && is_valid_candidate(dir)
        {
            priority.push(dir.to_owned());
        }
    }

    // Source B1: nested directories visible in the project index up to `MAX_DEPTH`.
    for glob in ["*/*", "*/*/*", "*/*/*/*", "*/*/*/*/*"] {
        for path in project.find_files(glob, MAX_SCAN_ENTRIES as u32).unwrap_or_default().into_iter().take(MAX_SCAN_ENTRIES) {
            if let Some(rel) = relative_to_root(&path, root) {
                push_prefixes(&mut scanned, &rel, false, MAX_DEPTH);
            }
        }
    }

    // Source B2: untracked and ignored entries in the window's repository.
    let mut ignored_containers: Vec<String> = Vec::new();
    if let Some(repository_root) = repository_root
        && let Ok(status) = branch::git_ok(project, &["status", "--porcelain", "-z", "--ignored", "--untracked-files=normal"])
    {
        // `XY path` entries, relative to the repository root; a rename or copy is followed by its source path alone.
        let mut entries = status.split('\0').filter(|entry| !entry.is_empty());
        while let Some(entry) = entries.next() {
            let (Some(xy), Some(path)) = (entry.get(..2), entry.get(3..)) else {
                continue;
            };
            if xy.contains(['R', 'C']) {
                entries.next();
            }
            let is_dir = path.ends_with(['/', '\\']);
            let abs = format!("{}/{path}", repository_root.trim_end_matches(['/', '\\']));
            if within(root, &abs)
                && let Some(rel) = relative_to_root(&abs, root)
            {
                push_prefixes(&mut scanned, &rel, true, MAX_DEPTH);
                if xy == "!!" && is_dir && is_valid_candidate(&rel) {
                    ignored_containers.push(rel);
                }
            }
        }
    }

    // Source B3: bounded expansion of ignored container directories (e.g. `.gitignore` ignoring `packages/`).
    ignored_containers.sort();
    ignored_containers.dedup();
    for dir in ignored_containers.into_iter().take(MAX_IGNORED_DIRS) {
        if project.exists(&format!("{dir}/.git")).unwrap_or(false) {
            continue;
        }
        let args = [
            "ls-files",
            "--others",
            "--exclude=node_modules",
            "--exclude=target",
            "--exclude=dist",
            "--exclude=build",
            "--exclude=vendor",
            "--exclude=.*",
            "-z",
            "--",
            dir.as_str(),
        ];
        if let Ok(output) = branch::git_ok(project, &args) {
            for entry in output.split('\0').filter(|entry| !entry.is_empty()).take(MAX_SCAN_ENTRIES) {
                let is_dir = entry.ends_with(['/', '\\']);
                let rel = normalize_relative(entry);
                if !within(&dir, &rel) || same_root(&dir, &rel) {
                    continue;
                }
                if is_dir {
                    push_prefixes(&mut scanned, &rel, true, MAX_DEPTH);
                    if is_valid_candidate(&rel) {
                        priority.push(rel);
                    }
                } else {
                    push_prefixes(&mut scanned, &rel, false, MAX_DEPTH);
                }
            }
        }
    }

    priority.sort();
    priority.dedup();
    let priority_set: BTreeSet<String> = priority.iter().cloned().collect();

    scanned.sort_by(|a, b| a.matches('/').count().cmp(&b.matches('/').count()).then_with(|| a.cmp(b)));
    scanned.dedup();
    scanned.retain(|path| !priority_set.contains(path));

    Candidates { priority, scanned }
}

/// Combined candidate list for tests: high-priority candidates followed by shallowest-first scanned prefixes.
#[cfg(test)]
fn child_candidates(project: &Project, root: &str, repository_root: Option<&str>) -> Vec<String> {
    let candidates = discover_candidates(project, root, repository_root);
    let mut all = candidates.priority;
    all.extend(candidates.scanned);
    all
}

/// The first path segment of `path`, absolute under `root` or project-relative.
#[cfg(test)]
fn first_segment<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let relative = path.strip_prefix(root.trim_end_matches(['/', '\\'])).map(|rest| rest.trim_start_matches(['/', '\\'])).unwrap_or(path);

    relative.split(['/', '\\']).next().filter(|name| !name.is_empty())
}

/// The remotes of an independent child repository, as `git -C` reports them; a `fetch` line per remote.
fn child_remotes(project: &Project, child: &str) -> Result<Vec<(String, String)>, Error> {
    let out = branch::git_ok(project, &["-C", child, "remote", "-v"])?;

    Ok(out
        .lines()
        .filter_map(|line| {
            let (name, url) = line.split_once('\t')?;
            url.strip_suffix(" (fetch)").map(|url| (name.to_owned(), url.to_owned()))
        })
        .collect())
}

/// The branch and commit of an independent child repository; a detached head is no branch.
fn child_head(project: &Project, child: &str) -> Result<(Option<String>, Option<String>), Error> {
    let branch = branch::git_ok(project, &["-C", child, "rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_owned();
    let commit = branch::git_ok(project, &["-C", child, "rev-parse", "HEAD"])?.trim().to_owned();

    Ok((Some(branch).filter(|branch| !branch.is_empty() && branch != "HEAD"), Some(commit).filter(|commit| !commit.is_empty())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::ProcessOutput;

    const CAPS: &[&str] = &["vcs.read", "net:gitlab.com", "storage", "project.read", "process:git"];

    fn git(status: Option<i32>, stdout: &str) -> Result<ProcessOutput, Error> {
        Ok(ProcessOutput { status, stdout: stdout.to_owned(), stderr: String::new() })
    }

    fn root_status(root: &str) -> RepositoryStatus {
        RepositoryStatus { root: root.into(), branch: Some("main".into()), commit: Some("abc123".into()), ..RepositoryStatus::default() }
    }

    /// A workspace root with `svc-a` (GitLab), `svc-b` (GitHub), `svc-c` (a plain folder) and `svc-d` (GitLab, unlisted by the index).
    fn workspace() -> MockHost {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/g/p.git")]);
        host.add_file("README.md", "x");
        host.add_dir("svc-a/.git");
        host.add_file("svc-a/README.md", "x");
        host.add_dir("svc-b/.git");
        host.add_file("svc-b/nested/lib.rs", "x");
        host.add_file("svc-c/notes.txt", "x");
        host.add_dir("svc-d/.git");
        host.on_process("git", |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["status", "--porcelain", "-z", "--ignored", "--untracked-files=normal"] => git(Some(0), "!! svc-d/\0"),
            ["-C", "svc-a", "remote", "-v"] => git(Some(0), "origin\thttps://gitlab.com/g/svc-a.git (fetch)\norigin\thttps://gitlab.com/g/svc-a.git (push)\n"),
            ["-C", "svc-b", "remote", "-v"] => git(Some(0), "origin\tgit@github.com:x/y.git (fetch)\n"),
            ["-C", "svc-d", "remote", "-v"] => git(Some(0), "upstream\thttps://gitlab.com/g/svc-d.git (fetch)\n"),
            ["-C", "svc-a", "rev-parse", "--abbrev-ref", "HEAD"] => git(Some(0), "feature\n"),
            ["-C", "svc-a", "rev-parse", "HEAD"] => git(Some(0), "def456\n"),
            _ => git(Some(128), ""),
        });
        host
    }

    fn project_of(host: &MockHost) -> Project {
        host.invocation().project().unwrap()
    }

    #[test]
    fn finds_the_window_and_the_child_repositories_with_a_gitlab_remote() {
        let host = workspace();
        let project = project_of(&host);

        assert_eq!(
            repositories(&project, "/work"),
            [
                WorkspaceRepo {
                    root: "/work".into(),
                    path: "g/p".into(),
                    remote: "origin".into(),
                    branch: Some("main".into()),
                    commit: Some("abc123".into())
                },
                WorkspaceRepo {
                    root: "/work/svc-a".into(),
                    path: "g/svc-a".into(),
                    remote: "origin".into(),
                    branch: Some("feature".into()),
                    commit: Some("def456".into())
                },
                WorkspaceRepo {
                    root: "/work/svc-d".into(),
                    path: "g/svc-d".into(),
                    remote: "upstream".into(),
                    branch: None,
                    commit: None
                },
            ]
        );
    }

    #[test]
    fn the_cache_serves_until_the_root_or_server_changes_or_forget_runs() {
        let host = workspace();
        let project = project_of(&host);
        repositories(&project, "/work");

        host.on_process("git", |_, _| git(Some(128), ""));
        assert_eq!(repositories(&project, "/work").len(), 3, "cached");
        assert_eq!(repositories(&project, "/other").len(), 1, "another root rediscovers, and only the window's own is under it");

        forget();
        assert_eq!(repositories(&project, "/work").len(), 1, "forget rediscovers: the window's own, without git answers");
    }

    #[test]
    fn the_pick_switches_the_views_and_a_stale_pick_falls_back() {
        let host = workspace();
        let project = project_of(&host);
        select("/work", Some("/work/svc-a")).unwrap();
        let repo = resolve(&project).unwrap();
        assert_eq!(repo.path, "g/svc-a");
        assert_eq!(repo.status.root, "/work/svc-a");
        assert_eq!(repo.status.branch.as_deref(), Some("feature"));

        select("/work", Some("/work/gone")).unwrap();
        let repo = resolve(&project).unwrap();
        assert_eq!(repo.path, "g/p", "a stale pick is cleared");
        assert_eq!(selected("/work"), None);
    }

    #[test]
    fn windows_of_different_roots_keep_their_own_picks_and_caches() {
        let host = workspace();
        let project = project_of(&host);
        select("/work", Some("/work/svc-a")).unwrap();
        assert_eq!(resolve(&project).unwrap().path, "g/svc-a");

        // A second window over another workspace root resolves without a pick of
        // its own — and must not touch /work's pick or evict its cache entry.
        host.set_project_root(Some("/elsewhere"));
        host.set_vcs_status(Some(root_status("/elsewhere")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/o/other.git")]);
        host.add_dir("svc-x/.git");
        host.add_file("svc-x/README.md", "x");
        host.on_process("git", |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["-C", "svc-x", "remote", "-v"] => git(Some(0), "origin\thttps://gitlab.com/o/svc-x.git (fetch)\n"),
            _ => git(Some(128), ""),
        });
        let other = project_of(&host);
        assert_eq!(resolve(&other).unwrap().path, "o/other", "the other window falls back to its own repository");
        select("/elsewhere", Some("/elsewhere/svc-x")).unwrap();
        assert_eq!(resolve(&other).unwrap().path, "o/svc-x");

        // The first window again: its pick is intact and its repositories come
        // from the cache (git answers nothing anymore).
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/g/p.git")]);
        host.on_process("git", |_, _| git(Some(128), ""));
        let again = project_of(&host);
        assert_eq!(
            resolve(&again).unwrap().path,
            "g/svc-a",
            "the first root's pick survives the other window"
        );
        assert_eq!(selected("/work").as_deref(), Some("/work/svc-a"));
        assert_eq!(selected("/elsewhere").as_deref(), Some("/elsewhere/svc-x"));
    }

    #[test]
    fn a_workspace_of_only_children_serves_its_single_gitlab_repository_or_asks_for_a_pick() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(None);
        host.add_file("one/README.md", "x");
        host.add_file("two/README.md", "x");
        host.add_dir("one/.git");
        host.add_dir("two/.git");
        host.on_process("git", |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["-C", "one", "remote", "-v"] => git(Some(0), "origin\thttps://gitlab.com/g/one.git (fetch)\n"),
            ["-C", "two", "remote", "-v"] => git(Some(0), "origin\thttps://gitlab.com/g/two.git (fetch)\n"),
            _ => git(Some(128), ""),
        });
        let project = project_of(&host);

        let error = match resolve(&project) {
            Err(error) => error.to_string(),
            Ok(repo) => panic!("a workspace of two child repositories needs a pick, got {}", repo.path),
        };
        assert!(error.contains("Pick one with Repository in the Merge Requests tab"), "{error}");
        assert!(pickable(&project));

        select("/work", Some("/work/two")).unwrap();
        assert_eq!(resolve(&project).unwrap().path, "g/two");
    }

    #[test]
    fn status_paths_are_read_from_the_repository_root_and_rename_sources_are_skipped() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work/sub"));
        host.on_process("git", |_, _| git(Some(0), "!! sub/svc-d/\0R  sub/new.txt\0sub/docs/old.txt\0?? other/\0"));
        let project = project_of(&host);
        assert_eq!(child_candidates(&project, "/work/sub", Some("/work")), ["new.txt", "svc-d"], "a window on a repository subfolder");

        host.set_project_root(Some("/work"));
        host.on_process("git", |_, _| git(Some(0), "R  new.txt\0abcd/old.txt\0C  copy.txt\0wxyz/src.txt\0"));
        let project = project_of(&host);
        assert_eq!(child_candidates(&project, "/work", Some("/work")), ["copy.txt", "new.txt"], "rename and copy sources are not entries");
    }

    #[test]
    fn plain_folders_do_not_use_up_the_child_repository_limit() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(None);
        for n in 0..=MAX_CHILDREN {
            host.add_file(&format!("a{n:02}/notes.txt"), "x");
        }
        host.add_file("zz/README.md", "x");
        host.add_dir("zz/.git");
        host.on_process("git", |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["-C", "zz", "remote", "-v"] => git(Some(0), "origin\thttps://gitlab.com/g/zz.git (fetch)\n"),
            _ => git(Some(128), ""),
        });

        let repos = repositories(&project_of(&host), "/work");

        assert_eq!(repos.iter().map(|repo| repo.path.as_str()).collect::<Vec<_>>(), ["g/zz"]);
    }

    #[test]
    fn files_follow_the_repository_containing_them() {
        let host = workspace();
        let project = project_of(&host);
        select("/work", Some("/work/svc-a")).unwrap();

        assert_eq!(containing(&project, "/work/svc-a/src/lib.rs").unwrap().path, "g/svc-a");
        assert_eq!(containing(&project, "/work/README.md").unwrap().path, "g/p");
        assert!(containing(&project, "/elsewhere/x.rs").is_none());
    }

    #[test]
    fn paths_compare_across_separators_and_trailing_slashes() {
        assert!(within("/work", "/work/svc-a/x"));
        assert!(within("/work/", "/work"));
        assert!(within("C:\\work", "C:\\work\\svc\\x"));
        assert!(!within("/work", "/workspace/x"));
        assert!(same_root("/work/", "/work"));
        assert_eq!(first_segment("/work/svc-a/file", "/work"), Some("svc-a"));
        assert_eq!(first_segment("svc-a/file", "/work"), Some("svc-a"));
        assert_eq!(first_segment("", "/work"), None);
    }

    #[test]
    fn the_pick_labels_name_the_place() {
        let repos = [
            WorkspaceRepo { root: "/work".into(), path: "g/p".into(), remote: "origin".into(), branch: None, commit: None },
            WorkspaceRepo { root: "/work/svc-a".into(), path: "g/svc-a".into(), remote: "origin".into(), branch: None, commit: None },
            WorkspaceRepo {
                root: "/work/packages/frontend/retail-store-ordering-web".into(),
                path: "retail-web/retail-store-ordering-web".into(),
                remote: "origin".into(),
                branch: None,
                commit: None,
            },
        ];

        assert_eq!(label(&repos[0], "/work"), "g/p (this window)");
        assert_eq!(label(&repos[1], "/work"), "g/svc-a (svc-a)");
        assert_eq!(
            label(&repos[2], "/work"),
            "retail-web/retail-store-ordering-web (packages/frontend/retail-store-ordering-web)"
        );
    }

    #[test]
    fn discovers_nested_three_and_four_level_repositories() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/root.git")]);
        host.add_dir("packages/frontend/web-a/.git");
        host.add_file("packages/frontend/web-a/package.json", "{}");
        host.add_file("packages/backend/svc-b/.git", "gitdir: ../../../.git/modules/svc-b\n");
        host.add_file("packages/backend/svc-b/pom.xml", "<project/>");
        host.add_dir("areas/retail/web/app-c/.git");
        host.add_file("areas/retail/web/app-c/README.md", "hi");
        host.add_file("packages/docs/notes.md", "plain folder");
        host.on_process("git", |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["-C", "packages/frontend/web-a", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail-web/web-a.git (fetch)\n")
            }
            ["-C", "packages/frontend/web-a", "rev-parse", "--abbrev-ref", "HEAD"] => git(Some(0), "feat/ui\n"),
            ["-C", "packages/frontend/web-a", "rev-parse", "HEAD"] => git(Some(0), "111aaa\n"),
            ["-C", "packages/backend/svc-b", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail/svc-b.git (fetch)\n")
            }
            ["-C", "packages/backend/svc-b", "rev-parse", "--abbrev-ref", "HEAD"] => git(Some(0), "main\n"),
            ["-C", "packages/backend/svc-b", "rev-parse", "HEAD"] => git(Some(0), "222bbb\n"),
            ["-C", "areas/retail/web/app-c", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail/app-c.git (fetch)\n")
            }
            ["-C", "areas/retail/web/app-c", "rev-parse", "--abbrev-ref", "HEAD"] => git(Some(0), "develop\n"),
            ["-C", "areas/retail/web/app-c", "rev-parse", "HEAD"] => git(Some(0), "333ccc\n"),
            _ => git(Some(128), ""),
        });

        let project = project_of(&host);
        let repos = repositories(&project, "/work");
        let roots: Vec<&str> = repos.iter().map(|r| r.root.as_str()).collect();
        assert_eq!(
            roots,
            [
                "/work",
                "/work/areas/retail/web/app-c",
                "/work/packages/backend/svc-b",
                "/work/packages/frontend/web-a",
            ]
        );
        let labels: Vec<String> = pick_items(&project, "/work").into_iter().map(|i| i.label).collect();
        assert_eq!(
            labels,
            [
                "ws/root (this window)",
                "retail/app-c (areas/retail/web/app-c)",
                "retail/svc-b (packages/backend/svc-b)",
                "retail-web/web-a (packages/frontend/web-a)",
            ]
        );
    }

    #[test]
    fn discovers_git_submodules_via_ls_files_stage_and_gitmodules() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/store-ordering.git")]);
        host.add_file(
            ".gitmodules",
            "[submodule \"packages/frontend/retail-store-ordering-web\"]\n\tpath = packages/frontend/retail-store-ordering-web\n\turl = git@gitlab.com:retail-web/retail-store-ordering-web.git\n",
        );
        // Submodules use a `.git` file (or dir) and may not have indexed files yet.
        host.add_file("packages/frontend/retail-store-ordering-web/.git", "gitdir: ../../../.git/modules/web\n");
        host.add_dir("a/b/c/d/deep-sub/.git");
        // Uninitialized submodule has no `.git` and must be skipped.
        host.add_dir("packages/uninit-sub");
        let stage = concat!(
            "100644 1111111111111111111111111111111111111111 0\tREADME.md\0",
            "160000 2222222222222222222222222222222222222222 0\tpackages/frontend/retail-store-ordering-web\0",
            "160000 3333333333333333333333333333333333333333 0\ta/b/c/d/deep-sub\0",
            "160000 4444444444444444444444444444444444444444 0\tpackages/uninit-sub\0",
        );
        host.on_process("git", move |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["ls-files", "--stage", "-z"] => git(Some(0), stage),
            ["-C", "packages/frontend/retail-store-ordering-web", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail-web/retail-store-ordering-web.git (fetch)\n")
            }
            ["-C", "a/b/c/d/deep-sub", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail/deep-sub.git (fetch)\n")
            }
            ["-C", "packages/uninit-sub", ..] => panic!("uninitialized submodule without .git must not be probed"),
            _ => git(Some(128), ""),
        });

        let repos = repositories(&project_of(&host), "/work");
        let paths: Vec<&str> = repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            ["ws/store-ordering", "retail/deep-sub", "retail-web/retail-store-ordering-web"]
        );
    }

    #[test]
    fn expands_ignored_container_directory_for_nested_repositories() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/root.git")]);
        host.add_dir("packages/frontend/web-a/.git");
        host.add_file("packages/backend/svc-b/.git", "gitdir: ../../../.git/modules/svc-b\n");
        host.on_process("git", |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["status", "--porcelain", "-z", "--ignored", "--untracked-files=normal"] => git(Some(0), "!! packages/\0"),
            [
                "ls-files",
                "--others",
                "--exclude=node_modules",
                "--exclude=target",
                "--exclude=dist",
                "--exclude=build",
                "--exclude=vendor",
                "--exclude=.*",
                "-z",
                "--",
                "packages",
            ] => git(Some(0), "packages/frontend/web-a/\0packages/backend/svc-b/README.md\0"),
            ["-C", "packages/frontend/web-a", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/g/web-a.git (fetch)\n")
            }
            ["-C", "packages/backend/svc-b", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/g/svc-b.git (fetch)\n")
            }
            _ => git(Some(128), ""),
        });

        let repos = repositories(&project_of(&host), "/work");
        let paths: Vec<&str> = repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["ws/root", "g/svc-b", "g/web-a"]);
    }

    #[test]
    fn skips_hidden_and_dependency_directories() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/root.git")]);
        for bad in [
            ".archify/run-1/evidence",
            ".openidea/cache",
            "packages/frontend/node_modules/some-pkg",
            "packages/backend/svc/target",
            "dist/bundle",
            "build/out",
            "vendor/lib",
        ] {
            host.add_dir(&format!("{bad}/.git"));
            host.add_file(&format!("{bad}/README.md"), "x");
        }
        host.add_dir("packages/frontend/web-a/.git");
        host.add_file("packages/frontend/web-a/README.md", "x");

        let stage = concat!(
            "160000 1111111111111111111111111111111111111111 0\t.archify/run-1/evidence\0",
            "160000 2222222222222222222222222222222222222222 0\tpackages/frontend/node_modules/some-pkg\0",
        );
        host.on_process("git", move |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["ls-files", "--stage", "-z"] => git(Some(0), stage),
            ["status", "--porcelain", "-z", "--ignored", "--untracked-files=normal"] => {
                git(Some(0), "!! .archify/\0!! node_modules/\0!! target/\0!! dist/\0!! build/\0!! vendor/\0")
            }
            ["-C", "packages/frontend/web-a", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/g/web-a.git (fetch)\n")
            }
            ["-C", "packages/frontend/web-a", ..] => git(Some(128), ""),
            ["-C", other, ..] => panic!("skipped directory must not be probed with git: {other}"),
            _ => git(Some(128), ""),
        });

        let repos = repositories(&project_of(&host), "/work");
        let paths: Vec<&str> = repos.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["ws/root", "g/web-a"]);
    }

    #[test]
    fn discovers_more_than_thirty_two_nested_child_repositories() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/local-life.git")]);

        let mut stage = String::new();
        for i in 1..=20 {
            let fe = format!("packages/frontend/web-{i:02}");
            let be = format!("packages/backend/svc-{i:02}");
            host.add_file(&format!("{fe}/.git"), "gitdir: ../../../.git/modules/fe\n");
            host.add_file(&format!("{be}/.git"), "gitdir: ../../../.git/modules/be\n");
            stage.push_str(&format!("160000 {:040x} 0\t{fe}\0", i));
            stage.push_str(&format!("160000 {:040x} 0\t{be}\0", 100 + i));
        }

        host.on_process("git", move |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["ls-files", "--stage", "-z"] => git(Some(0), &stage),
            ["-C", child, "remote", "-v"] => {
                let name = child.rsplit('/').next().unwrap();
                git(Some(0), &format!("origin\thttps://gitlab.com/local-life/{name}.git (fetch)\n"))
            }
            _ => git(Some(128), ""),
        });

        let repos = repositories(&project_of(&host), "/work");
        assert_eq!(repos.len(), 41, "window repo plus all 40 nested child repositories");
        assert!(repos.iter().any(|r| r.path == "local-life/web-20"));
        assert!(repos.iter().any(|r| r.path == "local-life/svc-20"));
    }

    #[test]
    fn containing_matches_deepest_nested_repository_without_a_pick() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/store-ordering.git")]);
        host.add_file("README.md", "root");
        host.add_file("packages/frontend/retail-store-ordering-web/.git", "gitdir: ../../../.git/modules/web\n");
        host.add_file("packages/frontend/retail-store-ordering-web/src/App.tsx", "export {}");
        let stage = "160000 1111111111111111111111111111111111111111 0\tpackages/frontend/retail-store-ordering-web\0";
        host.on_process("git", move |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["ls-files", "--stage", "-z"] => git(Some(0), stage),
            ["-C", "packages/frontend/retail-store-ordering-web", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail-web/retail-store-ordering-web.git (fetch)\n")
            }
            ["-C", "packages/frontend/retail-store-ordering-web", "rev-parse", "--abbrev-ref", "HEAD"] => git(Some(0), "feat/order\n"),
            ["-C", "packages/frontend/retail-store-ordering-web", "rev-parse", "HEAD"] => git(Some(0), "cafe999\n"),
            _ => git(Some(128), ""),
        });

        let project = project_of(&host);
        // File in root repo skips discovery when no pick is stored.
        assert!(containing(&project, "/work/README.md").is_none());
        assert!(host.process_runs().is_empty());

        // File in 3-level nested repo is attributed to the nested repo, not root.
        let nested = containing(&project, "/work/packages/frontend/retail-store-ordering-web/src/App.tsx").unwrap();
        assert_eq!(nested.path, "retail-web/retail-store-ordering-web");
        assert_eq!(nested.status.root, "/work/packages/frontend/retail-store-ordering-web");
        assert_eq!(nested.status.commit.as_deref(), Some("cafe999"));

        // Folder path with trailing slash also resolves to the nested repo.
        let folder = containing(&project, "/work/packages/frontend/retail-store-ordering-web/").unwrap();
        assert_eq!(folder.path, "retail-web/retail-store-ordering-web");
    }

    #[test]
    fn button_label_and_tooltip_reflect_selected_repo_or_fallback() {
        assert_eq!(short_name("retail-web/retail-h5-prepaid"), "retail-h5-prepaid");
        assert_eq!(short_name("team/sub/prepaid-workspace/"), "prepaid-workspace");
        assert_eq!(short_name("single"), "single");

        let window_repo = WorkspaceRepo {
            root: "/work".into(),
            path: "ws/prepaid-workspace".into(),
            remote: "origin".into(),
            branch: Some("main".into()),
            commit: Some("abc".into()),
        }
        .into_repo();
        let child_repo = WorkspaceRepo {
            root: "/work/packages/frontend/retail-h5-prepaid".into(),
            path: "retail-web/retail-h5-prepaid".into(),
            remote: "origin".into(),
            branch: Some("feat/prepaid".into()),
            commit: Some("def".into()),
        }
        .into_repo();

        assert_eq!(button_label(None), "Repository");
        assert_eq!(button_label(Some(&window_repo)), "prepaid-workspace");
        assert_eq!(button_label(Some(&child_repo)), "retail-h5-prepaid");

        assert_eq!(button_tooltip(None, Some("/work")), "Switch GitLab repository");
        assert_eq!(button_tooltip(Some(&window_repo), Some("/work")), "ws/prepaid-workspace (this window)");
        assert_eq!(
            button_tooltip(Some(&child_repo), Some("/work")),
            "retail-web/retail-h5-prepaid (packages/frontend/retail-h5-prepaid)"
        );
        assert_eq!(button_tooltip(Some(&child_repo), None), "retail-web/retail-h5-prepaid");
    }

    #[test]
    fn picker_payload_builds_full_paths_selection_and_active_file_shortcut() {
        let host = MockHost::install().with_capabilities(CAPS);
        host.set_project_root(Some("/work"));
        host.set_vcs_status(Some(root_status("/work")));
        host.set_vcs_remotes(&[("origin", "https://gitlab.com/ws/prepaid-workspace.git")]);
        host.add_file("README.md", "root");
        host.add_file("packages/frontend/retail-h5-prepaid/.git", "gitdir: ../../../.git/modules/fe\n");
        host.add_file("packages/frontend/retail-h5-prepaid/src/index.ts", "export {}");
        host.add_dir("packages/gh-only/.git");
        host.add_file("packages/gh-only/index.ts", "export {}");
        let stage = "160000 1111111111111111111111111111111111111111 0\tpackages/frontend/retail-h5-prepaid\0";
        host.on_process("git", move |args, _| match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["ls-files", "--stage", "-z"] => git(Some(0), stage),
            ["-C", "packages/frontend/retail-h5-prepaid", "remote", "-v"] => {
                git(Some(0), "origin\thttps://gitlab.com/retail-web/retail-h5-prepaid.git (fetch)\n")
            }
            ["-C", "packages/frontend/retail-h5-prepaid", "rev-parse", "--abbrev-ref", "HEAD"] => git(Some(0), "feat/prepaid\n"),
            ["-C", "packages/frontend/retail-h5-prepaid", "rev-parse", "HEAD"] => git(Some(0), "cafe111\n"),
            ["-C", "packages/gh-only", "remote", "-v"] => {
                git(Some(0), "origin\tgit@github.com:org/gh-only.git (fetch)\n")
            }
            _ => git(Some(128), ""),
        });

        let project = project_of(&host);
        // Active file in nested child while window repo is currently selected -> shortcut offered.
        let payload = picker_payload(&project, "/work", Some("/work/packages/frontend/retail-h5-prepaid/src/index.ts"));
        assert_eq!(payload.current_root.as_deref(), Some("/work"));
        assert_eq!(payload.items.len(), 2);
        assert!(payload.items[0].is_window && payload.items[0].selected);
        assert_eq!(payload.items[0].place, "this window");
        assert_eq!(payload.items[1].name, "retail-h5-prepaid");
        assert_eq!(payload.items[1].path, "retail-web/retail-h5-prepaid");
        assert_eq!(payload.items[1].place, "packages/frontend/retail-h5-prepaid");
        assert_eq!(payload.items[1].branch.as_deref(), Some("feat/prepaid"));
        assert!(!payload.items[1].selected);
        assert_eq!(payload.active_file_repo.as_ref().map(|r| r.root.as_str()), Some("/work/packages/frontend/retail-h5-prepaid"));

        // Selecting that child repo hides the redundant active-file shortcut.
        select("/work", Some("/work/packages/frontend/retail-h5-prepaid")).unwrap();
        let same_payload = picker_payload(&project, "/work", Some("/work/packages/frontend/retail-h5-prepaid/src/index.ts"));
        assert_eq!(same_payload.active_file_repo, None);
        assert!(same_payload.items[1].selected);

        // Editing a root file while child is selected offers switching back to the window repo.
        let back_payload = picker_payload(&project, "/work", Some("/work/README.md"));
        assert_eq!(back_payload.active_file_repo.as_ref().map(|r| r.place.as_str()), Some("this window"));

        // A file inside a non-GitLab nested repository must not be attributed to the enclosing window repo.
        let gh_payload = picker_payload(&project, "/work", Some("/work/packages/gh-only/index.ts"));
        assert_eq!(gh_payload.active_file_repo, None);
    }

    #[test]
    fn repo_for_file_fast_paths_single_repo_and_resolves_nested_children() {
        let host = workspace();
        let project = project_of(&host);

        // Window file with no stored pick skips child discovery completely.
        let root_repo = repo_for_file(&project, "/work", "/work/README.md").unwrap();
        assert_eq!(root_repo.path, "g/p");
        assert!(host.process_runs().is_empty());

        // Child GitLab repository file resolves to svc-a.
        let child_repo = repo_for_file(&project, "/work", "/work/svc-a/README.md").unwrap();
        assert_eq!(child_repo.path, "g/svc-a");

        // Child GitHub repository file is not misattributed to the GitLab root repo.
        assert!(repo_for_file(&project, "/work", "/work/svc-b/nested/lib.rs").is_none());

        // Outside file resolves to None.
        assert!(repo_for_file(&project, "/work", "/outside/file.rs").is_none());
    }
}
