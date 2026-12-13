//! `/api/vcs*` — git-backed branch, status, base, and diff reads for Rune's
//! Review panel.
//!
//! Response data matches `vendor/opencode/packages/schema/src/vcs.ts` and
//! `file-diff.ts`; every answer is wrapped in the usual `location` envelope.
//! Git runs on the blocking pool behind a hard deadline, arguments are passed
//! to `Command` directly (never through a shell), and a directory that is not
//! a repository answers with an empty result instead of an error.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Map, Value, json};

use crate::Store;

/// Upper bound for one route's whole git conversation, including per-file
/// patches for a large change set.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_BRANCH_LIMIT: usize = 50;
const MAX_BRANCH_LIMIT: usize = 100;
const DEFAULT_CONTEXT: usize = 100_000;
const MAX_CONTEXT: usize = 100_000;
/// Rune renders the patch in the panel; a hostile or huge change set must not
/// turn one Review request into hundreds of megabytes of JSON.
const MAX_TOTAL_PATCH_BYTES: usize = 10_000_000;
const MAX_FILE_PATCH_BYTES: usize = 2_000_000;
/// Untracked-folder expansion stops at this many entries, like upstream.
const MAX_FOLDER_ENTRIES: usize = 500;
/// Safety valve for directories with a huge number of children.
const MAX_FOLDER_SCAN: usize = 5_000;

pub fn routes(router: Router<Store>) -> Router<Store> {
    router
        .route("/api/vcs", get(info))
        .route("/api/vcs/status", get(status))
        .route("/api/vcs/branch", get(branch_list))
        .route("/api/vcs/diff", get(diff))
        .route("/api/vcs/base", get(base))
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "message": message.into() }))).into_response()
}

/// A git invocation that genuinely failed, as opposed to the expected
/// non-zero exits callers allow (`--no-index` returns 1 when files differ,
/// `rev-parse --verify` returns 1 for a missing ref, and so on).
#[derive(Debug)]
enum Failure {
    Git(String),
    Io(String),
}

/// Runs a blocking git read and maps its failure to an HTTP response.
async fn blocking<F>(label: &'static str, task: F) -> Result<Value, Response>
where
    F: FnOnce() -> Result<Value, Failure> + Send + 'static,
{
    match tokio::time::timeout(GIT_TIMEOUT, tokio::task::spawn_blocking(task)).await {
        Ok(Ok(Ok(value))) => Ok(value),
        Ok(Ok(Err(Failure::Git(message)))) => {
            crate::log_line(&format!("{label}: {message}"));
            Err(error(StatusCode::BAD_GATEWAY, message))
        }
        Ok(Ok(Err(Failure::Io(message)))) => {
            crate::log_line(&format!("{label}: {message}"));
            Err(error(StatusCode::INTERNAL_SERVER_ERROR, message))
        }
        Ok(Err(failed)) => {
            crate::log_line(&format!("{label}: 阻塞任务失败：{failed}"));
            Err(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "vcs task failed",
            ))
        }
        Err(_) => {
            crate::log_line(&format!(
                "{label}: {}s 内没有返回",
                GIT_TIMEOUT.as_secs()
            ));
            Err(error(StatusCode::GATEWAY_TIMEOUT, "vcs request timed out"))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Working,
    Branch,
    Committed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Untracked {
    Files,
    Folders,
}

struct Item {
    file: String,
    code: String,
    status: &'static str,
}

/// A checkout opened at the requested location. `directory` scopes listings
/// and diffs; `root` is the worktree root, because git always prints
/// root-relative paths and per-file commands must run from there.
struct Git {
    directory: PathBuf,
    root: PathBuf,
    prefix: String,
    /// Filter names configured in the repository. Their `clean`/`smudge`
    /// commands run on `git status`/`diff`; a hostile repo must not get code
    /// execution just because Review opened it.
    filters: Vec<String>,
}

impl Git {
    /// `Ok(None)` means the directory is missing or is not a git worktree;
    /// routes turn that into their empty result.
    fn open(directory: &str) -> Result<Option<Self>, Failure> {
        let path = Path::new(directory);
        if directory.is_empty() || !path.is_dir() {
            return Ok(None);
        }
        let output = Self::raw(path, ["rev-parse", "--show-toplevel"])?;
        if !output.status.success() {
            return Ok(None);
        }
        let root = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if root.is_empty() {
            return Ok(None);
        }
        let prefix = Self::raw(path, ["rev-parse", "--show-prefix"])
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default();
        let filters = Self::filter_names(path);
        Ok(Some(Self {
            directory: path.to_path_buf(),
            root: PathBuf::from(root),
            prefix,
            filters,
        }))
    }

    fn filter_names(cwd: &Path) -> Vec<String> {
        let Ok(output) = Self::raw(
            cwd,
            [
                "config",
                "--get-regexp",
                r"^filter\..*\.(clean|smudge|process)$",
            ],
        ) else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        let mut names = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(key) = line.split_whitespace().next() else {
                continue;
            };
            let Some(rest) = key.strip_prefix("filter.") else {
                continue;
            };
            let Some((name, _)) = rest.rsplit_once('.') else {
                continue;
            };
            if !name.is_empty() && !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
        names
    }

    fn raw<I, S>(cwd: &Path, args: I) -> Result<Output, Failure>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::raw_with_filters(cwd, args, &[])
    }

    fn raw_with_filters<I, S>(
        cwd: &Path,
        args: I,
        filters: &[String],
    ) -> Result<Output, Failure>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new("git");
        command.arg("-C").arg(cwd).args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.longpaths=true",
            "-c",
            "core.quotepath=false",
        ]);
        for name in filters {
            command.args([
                "-c",
                &format!("filter.{name}.clean=cat"),
                "-c",
                &format!("filter.{name}.smudge=cat"),
                "-c",
                &format!("filter.{name}.process="),
            ]);
        }
        command
            .env("GIT_PAGER", "cat")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args);
        output_with_timeout(command)
    }

    /// Runs git and returns stdout. `accepted` lists non-zero exits that are
    /// part of normal operation for this call.
    fn run(&self, cwd: &Path, args: &[String], accepted: &[i32]) -> Result<String, Failure> {
        let output = Self::raw_with_filters(cwd, args.iter(), &self.filters)?;
        let code = output.status.code().unwrap_or(-1);
        if code != 0 && !accepted.contains(&code) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Failure::Git(format!(
                "git {} failed (exit {code}): {}",
                args.join(" "),
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn run_str(&self, cwd: &Path, args: &[&str], accepted: &[i32]) -> Result<String, Failure> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        self.run(cwd, &args, accepted)
    }

    fn has_head(&self) -> Result<bool, Failure> {
        Ok(Self::raw(&self.directory, ["rev-parse", "--verify", "HEAD"])?
            .status
            .success())
    }

    fn current_branch(&self) -> Result<Option<String>, Failure> {
        let output = Self::raw(
            &self.directory,
            ["symbolic-ref", "--quiet", "--short", "HEAD"],
        )?;
        if !output.status.success() {
            return Ok(None);
        }
        let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((!name.is_empty()).then_some(name))
    }

    fn local_branches(&self) -> Result<Vec<String>, Failure> {
        Ok(lines(&self.run_str(
            &self.directory,
            &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
            &[],
        )?))
    }

    fn primary_remote(&self) -> Result<Option<String>, Failure> {
        let remotes = lines(&self.run_str(&self.directory, &["remote"], &[])?);
        if remotes.iter().any(|remote| remote == "origin") {
            return Ok(Some("origin".to_string()));
        }
        if remotes.len() == 1 {
            return Ok(remotes.first().cloned());
        }
        if remotes.iter().any(|remote| remote == "upstream") {
            return Ok(Some("upstream".to_string()));
        }
        Ok(remotes.first().cloned())
    }

    /// The repository's default branch as `(display name, ref to resolve)`.
    /// The display name drops the remote prefix; the ref keeps it, so
    /// `origin/main` works without a local `main`.
    fn default_branch(&self) -> Result<Option<(String, String)>, Failure> {
        if let Some(remote) = self.primary_remote()? {
            let head = self.run_str(
                &self.directory,
                &["symbolic-ref", &format!("refs/remotes/{remote}/HEAD")],
                &[1, 128],
            )?;
            let reference = head.trim();
            if let Some(rest) = reference.strip_prefix("refs/remotes/") {
                let name = rest.strip_prefix(&format!("{remote}/")).unwrap_or(rest);
                if !name.is_empty() {
                    return Ok(Some((name.to_string(), rest.to_string())));
                }
            }
        }
        let branches = self.local_branches()?;
        let configured = self
            .run_str(&self.directory, &["config", "init.defaultBranch"], &[1, 128])
            .unwrap_or_default();
        let configured = configured.trim();
        if !configured.is_empty() && branches.iter().any(|branch| branch == configured) {
            return Ok(Some((configured.to_string(), configured.to_string())));
        }
        if branches.iter().any(|branch| branch == "main") {
            return Ok(Some(("main".to_string(), "main".to_string())));
        }
        if branches.iter().any(|branch| branch == "master") {
            return Ok(Some(("master".to_string(), "master".to_string())));
        }
        Ok(None)
    }

    fn resolve(&self, reference: &str) -> Result<Option<String>, Failure> {
        let args = vec![
            "rev-parse".to_string(),
            "--verify".to_string(),
            "--end-of-options".to_string(),
            format!("{reference}^{{commit}}"),
        ];
        let text = self.run(&self.directory, &args, &[1, 128])?;
        let resolved = text.trim();
        Ok((!resolved.is_empty()).then(|| resolved.to_string()))
    }

    fn merge_base(&self, base: &str) -> Result<Option<String>, Failure> {
        let Some(resolved) = self.resolve(base)? else {
            return Ok(None);
        };
        let args = vec!["merge-base".to_string(), resolved, "HEAD".to_string()];
        let text = self.run(&self.directory, &args, &[1])?;
        let found = text.trim();
        Ok((!found.is_empty()).then(|| found.to_string()))
    }

    fn is_ancestor(&self, commit: &str, reference: &str) -> Result<bool, Failure> {
        // Upstream only trusts full object ids here.
        if commit.len() < 40 || !commit.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Ok(false);
        }
        let output = Self::raw(
            &self.directory,
            [
                "merge-base".to_string(),
                "--is-ancestor".to_string(),
                commit.to_string(),
                reference.to_string(),
            ],
        )?;
        Ok(output.status.success())
    }

    /// Resolves a branch-creation hint to `(display name, full ref)`, but only
    /// when it names a real local or remote branch.
    fn named_ref(&self, input: &str) -> Result<Option<(String, String)>, Failure> {
        if input.is_empty()
            || input == "HEAD"
            || input.ends_with("/HEAD")
            || input
                .chars()
                .any(|ch| ch.is_whitespace() || "~^:@{}\\".contains(ch))
        {
            return Ok(None);
        }
        let args = vec![
            "rev-parse".to_string(),
            "--symbolic-full-name".to_string(),
            "--verify".to_string(),
            "--end-of-options".to_string(),
            input.to_string(),
        ];
        let text = self.run(&self.directory, &args, &[1, 128])?;
        let reference = text.trim();
        if !(reference.starts_with("refs/heads/") || reference.starts_with("refs/remotes/"))
            || reference.ends_with("/HEAD")
        {
            return Ok(None);
        }
        if self.resolve(reference)?.is_none() {
            return Ok(None);
        }
        let name = if let Some(name) = reference.strip_prefix("refs/heads/") {
            name.to_string()
        } else {
            reference
                .strip_prefix("refs/remotes/")
                .and_then(|rest| rest.split_once('/'))
                .map(|(_, name)| name.to_string())
                .unwrap_or_else(|| reference.to_string())
        };
        if name.is_empty() {
            return Ok(None);
        }
        Ok(Some((name, reference.to_string())))
    }

    /// Mirrors upstream's inferred review base: a branch-creation reflog
    /// entry when it is safely behind both HEAD and the named branch, else
    /// the repository default branch when the checkout is already on it.
    fn base_value(&self) -> Result<Option<Value>, Failure> {
        if !self.has_head()? {
            return Ok(None);
        }
        let Some(current) = self.current_branch()? else {
            return Ok(None);
        };
        let args = vec![
            "reflog".to_string(),
            "show".to_string(),
            "--max-count=256".to_string(),
            "--format=%H%x00%gs".to_string(),
            format!("refs/heads/{current}"),
        ];
        let history = self.run(&self.directory, &args, &[])?;
        let entries: Vec<(String, String)> = history
            .lines()
            .filter_map(|line| {
                let (commit, message) = line.split_once('\0')?;
                Some((commit.to_string(), message.to_string()))
            })
            .collect();
        let renamed = entries
            .iter()
            .any(|(_, message)| message.starts_with("Branch: renamed "));
        let creation = (!renamed)
            .then(|| {
                entries
                    .iter()
                    .find(|(_, message)| message.starts_with("branch: Created from "))
            })
            .flatten();
        if let Some((commit, message)) = creation {
            let origin = message
                .strip_prefix("branch: Created from ")
                .unwrap_or_default();
            if let Some((name, reference)) = self.named_ref(origin)?
                && name != current
                && self.is_ancestor(commit, "HEAD")?
                && self.is_ancestor(commit, &reference)?
            {
                return Ok(Some(
                    json!({ "name": name, "ref": reference, "source": "reflog" }),
                ));
            }
        }
        let Some((name, reference)) = self.default_branch()? else {
            return Ok(None);
        };
        if current != name {
            return Ok(None);
        }
        let Some((_, resolved)) = self.named_ref(&reference)? else {
            return Ok(None);
        };
        Ok(Some(
            json!({ "name": name, "ref": resolved, "source": "default" }),
        ))
    }

    /// Changes in the working copy relative to `HEAD` (or every file when
    /// the repository has no commits yet), restricted to the requested
    /// directory.
    fn status_items(&self, untracked: Untracked) -> Result<(Vec<Item>, Option<String>), Failure> {
        let files = match untracked {
            Untracked::Files => "--untracked-files=all",
            Untracked::Folders => "--untracked-files=normal",
        };
        let args = vec![
            "status".to_string(),
            "--porcelain=v1".to_string(),
            files.to_string(),
            "--no-renames".to_string(),
            "-z".to_string(),
            "--".to_string(),
            ".".to_string(),
        ];
        let list = status_entries(&self.run(&self.directory, &args, &[])?);
        if untracked == Untracked::Files || self.prefix.is_empty() {
            return Ok((list, None));
        }

        // Git reports an entirely untracked folder as one `dir/` entry even
        // from inside it. Rune expands such a folder by asking again with that
        // folder as the location, so list its immediate children instead.
        let prefix = self.prefix.trim_end_matches('/');
        let inside_untracked = list.iter().any(|item| {
            item.code == "??"
                && item.file.ends_with('/')
                && format!("{prefix}/").starts_with(&item.file)
        });
        if !inside_untracked {
            return Ok((list, None));
        }

        let mut names: Vec<String> = std::fs::read_dir(&self.directory)
            .map_err(|err| Failure::Io(format!("cannot list {}: {err}", self.directory.display())))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();

        let mut entries = Vec::new();
        let mut checked = 0;
        while checked < names.len()
            && entries.len() < MAX_FOLDER_ENTRIES
            && checked < MAX_FOLDER_SCAN
        {
            let end = (checked + MAX_FOLDER_ENTRIES).min(names.len());
            let batch = &names[checked..end];
            checked = end;
            let mut args = vec![
                "status".to_string(),
                "--porcelain=v1".to_string(),
                "--untracked-files=normal".to_string(),
                "--no-renames".to_string(),
                "-z".to_string(),
                "--".to_string(),
            ];
            args.extend(batch.iter().map(|name| format!(":(literal){name}")));
            entries.extend(status_entries(&self.run(&self.directory, &args, &[])?));
        }
        let more = (entries.len() > MAX_FOLDER_ENTRIES || checked < names.len())
            .then(|| format!("{prefix}/"));
        entries.truncate(MAX_FOLDER_ENTRIES);
        Ok((entries, more))
    }

    fn diff_items(&self, reference: &str, target: Option<&str>) -> Result<Vec<Item>, Failure> {
        let mut args = vec![
            "diff".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--no-renames".to_string(),
            "--name-status".to_string(),
            "-z".to_string(),
            reference.to_string(),
        ];
        if let Some(target) = target {
            args.push(target.to_string());
        }
        args.extend(["--".to_string(), ".".to_string()]);
        let text = self.run(&self.directory, &args, &[])?;
        let fields: Vec<&str> = text.split('\0').filter(|field| !field.is_empty()).collect();
        let mut items = Vec::new();
        let mut index = 0;
        while index + 1 < fields.len() {
            let code = fields[index];
            let file = fields[index + 1];
            index += 2;
            if file.is_empty() {
                continue;
            }
            items.push(Item {
                file: file.to_string(),
                code: code.to_string(),
                status: kind(code),
            });
        }
        Ok(items)
    }

    fn diff_stats(
        &self,
        reference: &str,
        target: Option<&str>,
    ) -> Result<HashMap<String, (u64, u64)>, Failure> {
        let mut args = vec![
            "diff".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--no-renames".to_string(),
            "--numstat".to_string(),
            "-z".to_string(),
            reference.to_string(),
        ];
        if let Some(target) = target {
            args.push(target.to_string());
        }
        args.extend(["--".to_string(), ".".to_string()]);
        Ok(numstat(&self.run(&self.directory, &args, &[])?))
    }

    fn patch(
        &self,
        reference: &str,
        target: Option<&str>,
        file: &str,
        context: usize,
    ) -> Result<String, Failure> {
        let mut args = vec![
            "diff".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--no-renames".to_string(),
            "--patch".to_string(),
            format!("--unified={context}"),
            reference.to_string(),
        ];
        if let Some(target) = target {
            args.push(target.to_string());
        }
        args.extend(["--".to_string(), format!(":(literal){file}")]);
        self.run(&self.root, &args, &[])
    }

    fn untracked_patch(&self, file: &str, context: usize) -> Result<String, Failure> {
        let args = vec![
            "diff".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--patch".to_string(),
            format!("--unified={context}"),
            "--no-index".to_string(),
            "--".to_string(),
            "/dev/null".to_string(),
            file.to_string(),
        ];
        // Exit 1 means the files differ, which is the normal case.
        self.run(&self.root, &args, &[1])
    }

    fn untracked_stat(&self, file: &str) -> Result<Option<(u64, u64)>, Failure> {
        if file.ends_with('/') {
            return Ok(None);
        }
        let args = vec![
            "diff".to_string(),
            "--no-index".to_string(),
            "--numstat".to_string(),
            "--".to_string(),
            "/dev/null".to_string(),
            file.to_string(),
        ];
        let text = self.run(&self.root, &args, &[1])?;
        let Some(line) = text.lines().next() else {
            return Ok(None);
        };
        let mut parts = line.splitn(3, '\t');
        let Some(additions) = parts.next().map(count) else {
            return Ok(None);
        };
        let Some(deletions) = parts.next().map(count) else {
            return Ok(None);
        };
        if parts.next().is_none() {
            return Ok(None);
        }
        Ok(Some((additions, deletions)))
    }

    #[allow(clippy::too_many_arguments)]
    fn diff_files(
        &self,
        reference: Option<&str>,
        target: Option<&str>,
        list: Vec<Item>,
        stats: HashMap<String, (u64, u64)>,
        context: usize,
        more: Option<String>,
    ) -> Result<Vec<Value>, Failure> {
        let mut list = list;
        list.sort_by(|left, right| left.file.cmp(&right.file));
        let mut rows = Vec::with_capacity(list.len() + usize::from(more.is_some()));
        let mut patch_bytes = 0usize;
        for item in list {
            let stat = stats.get(&item.file).copied().or_else(|| {
                (item.code == "??" || reference.is_none())
                    .then(|| self.untracked_stat(&item.file).ok().flatten())
                    .flatten()
            });
            let (additions, deletions) = stat.unwrap_or((0, 0));
            let mut patch = if item.file.ends_with('/') {
                String::new()
            } else if item.code == "??" || reference.is_none() {
                self.untracked_patch(&item.file, context).unwrap_or_default()
            } else {
                self.patch(
                    reference.unwrap_or("HEAD"),
                    target,
                    &item.file,
                    context,
                )
                .unwrap_or_default()
            };
            patch = clip_patch(patch, MAX_FILE_PATCH_BYTES);
            if patch_bytes + patch.len() > MAX_TOTAL_PATCH_BYTES {
                patch = "… (total patch budget exhausted)\n".to_string();
            }
            patch_bytes += patch.len();
            rows.push(json!({
                "file": item.file,
                "patch": patch,
                "additions": additions,
                "deletions": deletions,
                "status": item.status,
            }));
        }
        if let Some(folder) = more {
            rows.push(json!({
                "file": folder,
                "patch": "",
                "additions": 0,
                "deletions": 0,
                "status": "added",
                "more": true,
            }));
        }
        Ok(rows)
    }

    /// `working` diffs HEAD against the worktree plus untracked files;
    /// `branch` diffs the base merge-base against the worktree; `committed`
    /// diffs that merge-base against HEAD only.
    fn diff(
        &self,
        mode: Mode,
        base: Option<&str>,
        context: usize,
        untracked: Untracked,
    ) -> Result<Vec<Value>, Failure> {
        if mode == Mode::Working {
            return self.working_diff(context, untracked);
        }
        if !self.has_head()? {
            return if mode == Mode::Committed {
                Ok(Vec::new())
            } else {
                self.working_diff(context, untracked)
            };
        }
        let base = match base {
            Some(base) if !base.is_empty() => base.to_string(),
            _ => match self.default_branch()? {
                Some((_, reference)) => reference,
                None => return Err(Failure::Git("no review base available".to_string())),
            },
        };
        let Some(merge_base) = self.merge_base(&base)? else {
            return Err(Failure::Git(format!(
                "no merge base available for {base}"
            )));
        };
        if mode == Mode::Committed {
            let list = self.diff_items(&merge_base, Some("HEAD"))?;
            let stats = self.diff_stats(&merge_base, Some("HEAD"))?;
            return self.diff_files(
                Some(&merge_base),
                Some("HEAD"),
                list,
                stats,
                context,
                None,
            );
        }
        let (extra, more) = self.status_items(untracked)?;
        let list = merge(
            self.diff_items(&merge_base, None)?,
            extra
                .into_iter()
                .filter(|item| item.code == "??")
                .collect(),
        );
        let stats = self.diff_stats(&merge_base, None)?;
        self.diff_files(Some(&merge_base), None, list, stats, context, more)
    }

    fn working_diff(
        &self,
        context: usize,
        untracked: Untracked,
    ) -> Result<Vec<Value>, Failure> {
        if self.has_head()? {
            let (extra, more) = self.status_items(untracked)?;
            let list = merge(
                self.diff_items("HEAD", None)?,
                extra
                    .into_iter()
                    .filter(|item| item.code == "??")
                    .collect(),
            );
            let stats = self.diff_stats("HEAD", None)?;
            self.diff_files(Some("HEAD"), None, list, stats, context, more)
        } else {
            let (list, more) = self.status_items(untracked)?;
            self.diff_files(None, None, list, HashMap::new(), context, more)
        }
    }

    fn status_rows(&self) -> Result<Vec<Value>, Failure> {
        let (mut list, _) = self.status_items(Untracked::Files)?;
        list.sort_by(|left, right| left.file.cmp(&right.file));
        let stats = if self.has_head()? {
            self.diff_stats("HEAD", None)?
        } else {
            HashMap::new()
        };
        let mut rows = Vec::with_capacity(list.len());
        for item in list {
            let stat = stats.get(&item.file).copied().or_else(|| {
                (item.status == "added")
                    .then(|| self.untracked_stat(&item.file).ok().flatten())
                    .flatten()
            });
            let (additions, deletions) = stat.unwrap_or((0, 0));
            rows.push(json!({
                "file": item.file,
                "additions": additions,
                "deletions": deletions,
                "status": item.status,
            }));
        }
        Ok(rows)
    }

    fn branch_list(&self, search: &str, limit: usize) -> Result<Vec<String>, Failure> {
        let text = self.run_str(
            &self.directory,
            &[
                "for-each-ref",
                "--sort=refname",
                "--sort=-committerdate",
                "--format=%(refname:lstrip=2)%00%(symref)",
                "refs/heads",
                "refs/remotes",
            ],
            &[],
        )?;
        let mut branches = Vec::new();
        for line in text.lines() {
            let Some((name, target)) = line.split_once('\0') else {
                continue;
            };
            if name.is_empty() || !target.is_empty() {
                continue;
            }
            if !search.is_empty() && !name.to_lowercase().contains(search) {
                continue;
            }
            branches.push(name.to_string());
            if branches.len() >= limit {
                break;
            }
        }
        Ok(branches)
    }
}

fn kind(code: &str) -> &'static str {
    if code == "??" {
        "added"
    } else if code.contains('U') {
        "modified"
    } else if code.contains('A') && !code.contains('D') {
        "added"
    } else if code.contains('D') && !code.contains('A') {
        "deleted"
    } else {
        "modified"
    }
}

fn clip_patch(mut patch: String, max: usize) -> String {
    if patch.len() <= max {
        return patch;
    }
    let mut end = max;
    while end > 0 && !patch.is_char_boundary(end) {
        end -= 1;
    }
    patch.truncate(end);
    patch.push_str("\n… (patch truncated)\n");
    patch
}

/// `Command::output()` has no timeout. Read both pipes on helper threads, poll
/// the child, and kill it at the deadline so a stuck git cannot outlive the 504.
fn output_with_timeout(mut command: Command) -> Result<Output, Failure> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| Failure::Io(format!("cannot run git: {err}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Failure::Io("cannot capture git stdout".to_string()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| Failure::Io("cannot capture git stderr".to_string()))?;
    let out_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let err_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        bytes
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = out_reader.join().unwrap_or_default();
                let stderr = err_reader.join().unwrap_or_default();
                return Ok(Output { status, stdout, stderr });
            }
            Ok(None) if started.elapsed() < GIT_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(Failure::Git(format!(
                    "git exceeded the {}s deadline",
                    GIT_TIMEOUT.as_secs()
                )));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(Failure::Io(format!("cannot wait for git: {err}")));
            }
        }
    }
}

fn status_entries(text: &str) -> Vec<Item> {
    text.split('\0')
        .filter(|entry| entry.len() > 3)
        .filter_map(|entry| {
            let code = &entry[..2];
            let file = &entry[3..];
            if file.is_empty() {
                return None;
            }
            Some(Item {
                file: file.to_string(),
                code: code.to_string(),
                status: kind(code),
            })
        })
        .collect()
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn count(value: &str) -> u64 {
    if value == "-" {
        0
    } else {
        value.parse().unwrap_or(0)
    }
}

fn numstat(text: &str) -> HashMap<String, (u64, u64)> {
    text.split('\0')
        .filter_map(|entry| {
            let mut parts = entry.splitn(3, '\t');
            let additions = count(parts.next()?);
            let deletions = count(parts.next()?);
            let file = parts.next()?;
            if file.is_empty() {
                return None;
            }
            Some((file.to_string(), (additions, deletions)))
        })
        .collect()
}

/// Keeps the first entry per path; tracked changes win over untracked rows.
fn merge(mut items: Vec<Item>, extra: Vec<Item>) -> Vec<Item> {
    let mut seen: HashSet<String> = items.iter().map(|item| item.file.clone()).collect();
    for item in extra {
        if seen.insert(item.file.clone()) {
            items.push(item);
        }
    }
    items
}

async fn info(Query(params): Query<HashMap<String, String>>) -> Response {
    let directory = crate::requested_directory(&params);
    let target = directory.clone();
    let result = blocking("vcs info", move || {
        let Some(git) = Git::open(&target)? else {
            return Ok(json!({ "branch": {} }));
        };
        let current = git.current_branch()?;
        let default = git.default_branch()?.map(|(name, _)| name);
        let mut branch = Map::new();
        if let Some(current) = current {
            branch.insert("current".to_string(), Value::String(current));
        }
        if let Some(default) = default {
            branch.insert("default".to_string(), Value::String(default));
        }
        Ok(json!({ "provider": "git", "branch": Value::Object(branch) }))
    })
    .await;
    match result {
        Ok(data) => crate::envelope_at(&directory, data).into_response(),
        Err(response) => response,
    }
}

async fn status(Query(params): Query<HashMap<String, String>>) -> Response {
    let directory = crate::requested_directory(&params);
    let target = directory.clone();
    let result = blocking("vcs status", move || {
        let Some(git) = Git::open(&target)? else {
            return Ok(json!([]));
        };
        Ok(Value::Array(git.status_rows()?))
    })
    .await;
    match result {
        Ok(data) => crate::envelope_at(&directory, data).into_response(),
        Err(response) => response,
    }
}

async fn branch_list(Query(params): Query<HashMap<String, String>>) -> Response {
    let directory = crate::requested_directory(&params);
    let search = params
        .get("search")
        .map(|search| search.trim().to_lowercase())
        .unwrap_or_default();
    let limit = match params.get("limit") {
        None => DEFAULT_BRANCH_LIMIT,
        Some(value) => match value.parse::<usize>() {
            Ok(0) | Err(_) => {
                return error(StatusCode::BAD_REQUEST, "limit must be a positive number");
            }
            Ok(limit) => limit.min(MAX_BRANCH_LIMIT),
        },
    };
    let target = directory.clone();
    let result = blocking("vcs branch", move || {
        let Some(git) = Git::open(&target)? else {
            return Ok(json!([]));
        };
        Ok(json!(git.branch_list(&search, limit)?))
    })
    .await;
    match result {
        Ok(data) => crate::envelope_at(&directory, data).into_response(),
        Err(response) => response,
    }
}

async fn diff(Query(params): Query<HashMap<String, String>>) -> Response {
    let directory = crate::requested_directory(&params);
    let mode = match params.get("mode").map(String::as_str) {
        Some("working") => Mode::Working,
        Some("branch") => Mode::Branch,
        Some("committed") => Mode::Committed,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "mode must be working, branch, or committed",
            );
        }
    };
    let context = match params.get("context") {
        None => DEFAULT_CONTEXT,
        Some(value) => match value.parse::<usize>() {
            Ok(context) => context.min(MAX_CONTEXT),
            Err(_) => {
                return error(StatusCode::BAD_REQUEST, "context must be a number");
            }
        },
    };
    let untracked = match params.get("untracked").map(String::as_str) {
        None | Some("files") => Untracked::Files,
        Some("folders") => Untracked::Folders,
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "untracked must be files or folders",
            );
        }
    };
    let base = params
        .get("base")
        .filter(|base| !base.is_empty())
        .cloned();
    let target = directory.clone();
    let result = blocking("vcs diff", move || {
        let Some(git) = Git::open(&target)? else {
            return Ok(json!([]));
        };
        Ok(Value::Array(git.diff(
            mode,
            base.as_deref(),
            context,
            untracked,
        )?))
    })
    .await;
    match result {
        Ok(data) => crate::envelope_at(&directory, data).into_response(),
        Err(response) => response,
    }
}

async fn base(Query(params): Query<HashMap<String, String>>) -> Response {
    let directory = crate::requested_directory(&params);
    let target = directory.clone();
    let result = blocking("vcs base", move || {
        let Some(git) = Git::open(&target)? else {
            return Ok(Value::Null);
        };
        Ok(git.base_value()?.unwrap_or(Value::Null))
    })
    .await;
    match result {
        Ok(data) => crate::envelope_at(&directory, data).into_response(),
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use serde_json::Value as JsonValue;

    struct TempRepo {
        path: PathBuf,
    }

    impl TempRepo {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "antex-vcs-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(repo: &TempRepo) {
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "antex@example.invalid"]);
        git(repo.path(), &["config", "user.name", "antex"]);
    }

    fn base_commit(repo: &TempRepo) {
        let dir = repo.path();
        std::fs::write(dir.join("tracked.txt"), "alpha\nbeta\ngamma\n").expect("write tracked");
        std::fs::write(dir.join("deleted.txt"), "gone\n").expect("write deleted");
        std::fs::write(dir.join("keep.txt"), "same\n").expect("write keep");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "base"]);
    }

    fn mutate(repo: &TempRepo) {
        let dir = repo.path();
        std::fs::write(dir.join("tracked.txt"), "alpha\nBETA\ngamma\ndelta\n")
            .expect("rewrite tracked");
        std::fs::write(dir.join("new.txt"), "hello\nworld\n").expect("write new");
        std::fs::remove_file(dir.join("deleted.txt")).expect("remove deleted");
    }

    fn query(dir: &Path, pairs: &[(&str, &str)]) -> Query<HashMap<String, String>> {
        let mut params = HashMap::from([(
            "location[directory]".to_string(),
            dir.to_string_lossy().into_owned(),
        )]);
        for (key, value) in pairs {
            params.insert((*key).to_string(), (*value).to_string());
        }
        Query(params)
    }

    async fn data(response: Response) -> JsonValue {
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: JsonValue = serde_json::from_slice(&bytes).expect("json body");
        body["data"].clone()
    }

    fn row<'a>(rows: &'a [JsonValue], file: &str) -> &'a JsonValue {
        rows.iter()
            .find(|row| row["file"] == file)
            .unwrap_or_else(|| panic!("missing row for {file}: {rows:?}"))
    }

    #[test]
    fn repository_filter_commands_are_not_run() {
        let repo = TempRepo::new("filter");
        init_repo(&repo);
        base_commit(&repo);
        let marker = repo.path().join("filter-ran");
        let command = format!("touch {}", marker.display());
        git(repo.path(), &["config", "filter.evil.clean", &command]);
        std::fs::write(repo.path().join(".gitattributes"), "*.txt filter=evil\n")
            .expect("write attributes");
        std::fs::write(repo.path().join("tracked.txt"), "changed\n").expect("rewrite tracked");

        let opened = Git::open(repo.path().to_str().expect("utf8 path"))
            .expect("open repo")
            .expect("git worktree");
        let _ = opened.status_items(Untracked::Files).expect("status");
        assert!(
            !marker.exists(),
            "a repository-configured clean filter must not execute"
        );
    }

    #[tokio::test]
    async fn info_reports_git_branch_and_default() {
        let repo = TempRepo::new("info");
        init_repo(&repo);
        base_commit(&repo);

        let value = data(info(query(repo.path(), &[])).await).await;
        assert_eq!(value["provider"], "git");
        assert_eq!(value["branch"]["current"], "main");
        assert_eq!(value["branch"]["default"], "main");
    }

    #[tokio::test]
    async fn status_reports_counts_and_the_three_statuses() {
        let repo = TempRepo::new("status");
        init_repo(&repo);
        base_commit(&repo);
        mutate(&repo);

        let rows = data(status(query(repo.path(), &[])).await).await;
        let rows = rows.as_array().expect("status array");
        assert_eq!(rows.len(), 3, "unexpected rows: {rows:?}");

        let modified = row(rows, "tracked.txt");
        assert_eq!(modified["status"], "modified");
        assert_eq!(modified["additions"], 2);
        assert_eq!(modified["deletions"], 1);

        let added = row(rows, "new.txt");
        assert_eq!(added["status"], "added");
        assert_eq!(added["additions"], 2);
        assert_eq!(added["deletions"], 0);

        let deleted = row(rows, "deleted.txt");
        assert_eq!(deleted["status"], "deleted");
        assert_eq!(deleted["additions"], 0);
        assert_eq!(deleted["deletions"], 1);
    }

    #[tokio::test]
    async fn working_and_branch_diffs_carry_patches_and_committed_is_empty() {
        let repo = TempRepo::new("diff");
        init_repo(&repo);
        base_commit(&repo);
        mutate(&repo);

        for mode in ["working", "branch"] {
            let rows = data(diff(query(repo.path(), &[("mode", mode)])).await).await;
            let rows = rows.as_array().expect("diff array");
            assert_eq!(rows.len(), 3, "{mode}: unexpected rows: {rows:?}");

            let modified = row(rows, "tracked.txt");
            assert_eq!(modified["status"], "modified");
            assert_eq!(modified["additions"], 2);
            assert_eq!(modified["deletions"], 1);
            let patch = modified["patch"].as_str().expect("patch string");
            assert!(patch.contains("-beta"), "{mode}: {patch}");
            assert!(patch.contains("+BETA"), "{mode}: {patch}");

            let added = row(rows, "new.txt");
            assert_eq!(added["status"], "added");
            assert!(added["patch"].as_str().is_some_and(|patch| !patch.is_empty()));

            let deleted = row(rows, "deleted.txt");
            assert_eq!(deleted["status"], "deleted");
            assert!(deleted["patch"].as_str().is_some_and(|patch| !patch.is_empty()));
        }

        let committed = data(diff(query(repo.path(), &[("mode", "committed")])).await).await;
        assert_eq!(committed, json!([]));
    }

    #[tokio::test]
    async fn base_branches_and_untracked_folders_are_listed() {
        let repo = TempRepo::new("base");
        init_repo(&repo);
        base_commit(&repo);

        let base_value = data(base(query(repo.path(), &[])).await).await;
        assert_eq!(base_value["name"], "main");
        assert_eq!(base_value["source"], "default");
        assert!(base_value["ref"].as_str().is_some_and(|r| !r.is_empty()));

        let branches = data(branch_list(query(repo.path(), &[("search", "ma")])).await).await;
        assert!(branches.as_array().is_some_and(|list| list.iter().any(|b| b == "main")));

        std::fs::create_dir_all(repo.path().join("notes/sub")).expect("create notes");
        std::fs::write(repo.path().join("notes/a.txt"), "a\n").expect("write note");
        std::fs::write(repo.path().join("notes/sub/b.txt"), "b\n").expect("write nested");

        let root_rows = data(
            diff(query(
                repo.path(),
                &[("mode", "working"), ("untracked", "folders")],
            ))
            .await,
        )
        .await;
        let folder = row(root_rows.as_array().expect("array"), "notes/");
        assert_eq!(folder["status"], "added");
        assert_eq!(folder["patch"], "");

        let notes = repo.path().join("notes");
        let child_rows = data(
            diff(query(
                &notes,
                &[("mode", "working"), ("untracked", "folders")],
            ))
            .await,
        )
        .await;
        let file = row(child_rows.as_array().expect("array"), "notes/a.txt");
        assert_eq!(file["status"], "added");
        assert_eq!(file["additions"], 1);
        assert!(file["patch"].as_str().is_some_and(|patch| !patch.is_empty()));
        assert_eq!(row(child_rows.as_array().expect("array"), "notes/sub/")["status"], "added");
    }

    #[tokio::test]
    async fn a_directory_outside_git_answers_empty() {
        let dir = TempRepo::new("plain");
        std::fs::write(dir.path().join("note.txt"), "plain\n").expect("write");

        assert_eq!(data(info(query(dir.path(), &[])).await).await, json!({ "branch": {} }));
        assert_eq!(data(status(query(dir.path(), &[])).await).await, json!([]));
        assert_eq!(
            data(branch_list(query(dir.path(), &[])).await).await,
            json!([])
        );
        assert_eq!(
            data(diff(query(dir.path(), &[("mode", "working")])).await).await,
            json!([])
        );
        assert_eq!(data(base(query(dir.path(), &[])).await).await, JsonValue::Null);
    }
}
