//! Git in a workspace on this machine.
//!
//! [`steve_node_api::WorkspaceExecutor::git_facts`]: what git says in a workspace, read through the
//! workspace's [`Commands`] pipe (registered, bounded by its deadline, never a lazy fetch). Only
//! fixed read commands; a ref or revision never becomes an option. A fetch (and `RemoteTags`)
//! talks to the remote under [`NET_DEADLINE`]. A rebase ([`rebase`]) runs through the same pipe.
//!
//! The push (N0e-E8, [`GitAction::Push`]), as the Hub's own did it:
//! - the workspace's remote must point at `origin_must_be` (`github.com/<owner>/<name>`, the URL
//!   as configured, not rewritten by `insteadOf`), else it is refused;
//! - the branch must be at `expected_local`, and HEAD and the revision as the Hub saw them;
//! - it runs from a throwaway bare repository under the Node's home (`push/<op>`) that borrows the
//!   workspace's objects (`objects/info/alternates`), so the workspace's own config (hooks,
//!   `http.proxy`, `insteadOf`, credential helpers) plays no part;
//! - the credential, taken from the Hub ([`crate::secrets`]) once, right before, goes in as
//!   `http.<url>.extraheader` through `GIT_CONFIG_COUNT` environment variables: not on the command
//!   line, not in a file, not in the journal;
//! - the target is the canonical `url`, as a fast-forward or under the `expected_remote` lease;
//! - it is a command like [`crate::exec`]: its process group is journaled before git starts, killed
//!   at the deadline, and a Node that died while it ran leaves it `unknown` (never pushed again).
//!
//! The git that sets up the bare repository runs with the system and global config off, no
//! prompts, and nothing in the environment that points it elsewhere (`GIT_DIR`,
//! `GIT_CONFIG_PARAMETERS`…). With `STEVE_FORBID_REAL_HOSTS=1` (the test guard) a push to anything
//! but a local path or a loopback address is refused here too, whatever the Hub let through.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::Digest as _;
use steve_node_api::*;
use zeroize::Zeroizing;

use crate::workspace::{Commands, Failed};

/// What one fixed command may print before it is cut (a patch or a file is cut at the read's own
/// `max`, well below this).
const OUT_CAP: usize = 8 << 20;
/// Stdout cap for the compact one-line `git diff --shortstat` fallback used when `--raw --numstat`
/// hits [`OUT_CAP`].
const SHORTSTAT_OUT_CAP: usize = 4 * 1024;
/// Bytes of a patch read past `max`, so the cut is made after git's leading blank line is trimmed.
const SLACK: usize = 4096;
/// Reserve inside [`MAX_FRAME`] for the surrounding JSON envelope and `GitFacts` metadata.
const FRAME_ENVELOPE_RESERVE: usize = 4 * 1024;
/// Hard JSON byte budget for one `git.facts` response before the wire envelope check.
const GIT_FACTS_WIRE_BUDGET: usize = MAX_FRAME - FRAME_ENVELOPE_RESERVE;
/// Maximum `--stat` bytes kept for `Commit` and `Diff` answers (`1/8` of `MAX_FRAME`).
const DIFF_STAT_MAX_BYTES: usize = MAX_FRAME / 8;
/// Maximum unified patch bytes kept for `Commit`, `Diff`, and `FileDiff` (`1/2` of `MAX_FRAME`).
const DIFF_PATCH_MAX_BYTES: usize = MAX_FRAME / 2;
/// Hex encoding doubles binary blob byte length (`crate::blob::hexbytes`).
const BLOB_HEX_ENCODING_FACTOR: usize = 2;
/// Maximum raw blob bytes returned inside a `GitAnswer::Blob` (hex encoding doubles size).
const BLOB_WIRE_MAX_BYTES: usize =
    (GIT_FACTS_WIRE_BUDGET - FRAME_ENVELOPE_RESERVE) / BLOB_HEX_ENCODING_FACTOR;
/// Estimated per-entry JSON framing bytes used by `shrinkable_weight` when ranking large answers.
const DIFF_SUMMARY_ENTRY_JSON_OVERHEAD: usize = 64;
const LOG_COMMIT_JSON_OVERHEAD: usize = 96;
const CHANGED_PATH_JSON_OVERHEAD: usize = 4;
const STATUS_ENTRY_JSON_OVERHEAD: usize = 16;
/// What a patch fed to `patch-id` may be (a branch's whole upstream log, for `Landed`).
const PATCH_CAP: usize = 64 << 20;
/// How long a fetch or `ls-remote` may take.
pub(crate) const NET_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
/// How long one local read may take.
const READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// Maximum reflog entries inspected on a branch when checking whether `to_sha` was authored on
/// that branch (distinguishing a fast-forward merge of branch commits from an untouched branch
/// fast-forwarded onto mainline).
const BRANCH_REFLOG_SCAN_LIMIT: usize = 64;
/// Maximum changed file paths included in one [`GitAnswer::BranchUnpushed`] summary.
pub(crate) const UNPUSHED_CHANGED_FILES_CAP: usize = 20;
/// Maximum commits ahead of default branch for which `merge-tree` is checked for landing.
pub(crate) const MAX_MERGE_TREE_LANDED_COMMITS: u32 = 64;
/// Maximum commit subjects returned per entry by `housekeeping::disk_inspect`.
pub(crate) const INSPECT_UNPUSHED_SUBJECTS_CAP: usize = 5;

/// Validates a short Git branch or remote-tracking name before interpolations into `refs/...`.
pub(crate) fn is_valid_branch_refname(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
}

fn normalize_preferred_branch(raw: &str) -> ApiResult<&str> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| trimmed.strip_prefix("origin/"))
        .or_else(|| trimmed.strip_prefix("refs/heads/"))
        .unwrap_or(trimmed);
    if !is_valid_branch_refname(stripped) {
        return Err(invalid("not a valid branch name"));
    }
    Ok(stripped)
}

/// The refs a branch may have started from, most authoritative first (as the Hub's own git has
/// always looked for them).
const BASES: &[&str] = &[
    "refs/remotes/origin/HEAD",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
    "refs/heads/main",
    "refs/heads/master",
];

fn invalid(what: impl Into<String>) -> Error {
    Error::new(Code::Invalid, what)
}

/// A ref or revision the Hub names: never empty, never an option, no NUL, no space.
fn rev(s: &str) -> ApiResult<&str> {
    if s.is_empty() || s.starts_with('-') || s.chars().any(|c| c.is_whitespace() || c == '\0') {
        return Err(invalid("not a revision"));
    }
    Ok(s)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

/// `s` cut to at most `max` bytes at a character, and whether it was.
fn cut(mut s: String, max: usize, more: bool) -> (String, bool) {
    if s.len() <= max {
        return (s, more);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    (s, true)
}

struct Git<'a> {
    c: &'a Commands,
    dir: &'a Path,
}

impl Git<'_> {
    /// What git printed. Git refusing is `invalid`; git not finishing under the pipe (its deadline,
    /// a cancel) is `internal`, never mistaken for an answer.
    fn out(&self, args: &[&str], cap: usize) -> ApiResult<(Vec<u8>, bool)> {
        self.c.read(self.dir, args, cap).map_err(|f| match f {
            Failed::Git(e) => invalid(e),
            Failed::Forbidden(e) => Error::new(Code::Forbidden, e),
            Failed::Pipe(e) => Error::new(Code::Internal, e),
        })
    }
    /// What git printed, or `None` when git refused.
    fn may(&self, args: &[&str]) -> ApiResult<Option<String>> {
        match self.line(args) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.code == Code::Invalid => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn line(&self, args: &[&str]) -> ApiResult<String> {
        Ok(text(&self.out(args, 64 * 1024)?.0))
    }
    /// The commit `r` names, or `None` when it names none.
    fn commit(&self, r: &str) -> ApiResult<Option<String>> {
        let spec = format!("{}^{{commit}}", rev(r)?);
        Ok(self
            .may(&["rev-parse", "--verify", "--quiet", &spec])?
            .filter(|s| !s.is_empty()))
    }
    fn must(&self, r: &str) -> ApiResult<String> {
        self.commit(r)?
            .ok_or_else(|| invalid(format!("no such revision: {r}")))
    }
    /// A git that answers with its exit status (`merge-base --is-ancestor`): 0 yes, 1 no, anything
    /// else an error, never a no.
    fn test(&self, args: &[&str]) -> ApiResult<bool> {
        let r = self.ran(args, &[], &[], 64 * 1024, READ_DEADLINE)?;
        match r.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(invalid(r.stderr)),
        }
    }
    /// One git under the pipe as it ran; only a git that did not finish is an error (`internal`).
    fn ran(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
        cap: usize,
        deadline: std::time::Duration,
    ) -> ApiResult<crate::workspace::Ran> {
        let r = self
            .c
            .read_with(self.dir, args, env, input, cap, deadline)
            .map_err(|f| match f {
                Failed::Forbidden(e) => Error::new(Code::Forbidden, e),
                other => Error::new(Code::Internal, String::from(other)),
            })?;
        if r.code.is_none() {
            return Err(Error::new(Code::Internal, "git cancelled or timed out"));
        }
        Ok(r)
    }
    /// The merge base of two commits: `None` when they share no history.
    fn merge_base(&self, a: &str, b: &str) -> ApiResult<Option<String>> {
        let r = self.ran(&["merge-base", a, b], &[], &[], 64 * 1024, READ_DEADLINE)?;
        match r.code {
            Some(0) => Ok(Some(text(&r.stdout))),
            Some(1) if r.stderr.is_empty() => Ok(None),
            _ => Err(invalid(r.stderr)),
        }
    }
    fn count(&self, span: &str) -> ApiResult<u32> {
        self.line(&["rev-list", "--count", span])?
            .parse()
            .map_err(|_| invalid("rev-list printed no count"))
    }
    /// `(patch id, commit)` of each commit (or the one diff) `args` prints, through
    /// `patch-id --stable`; empty when there is no change. A patch past [`PATCH_CAP`] is an error:
    /// part of it would give another id.
    fn patch_ids(&self, args: &[&str]) -> ApiResult<Vec<(String, String)>> {
        let src = self.ran(args, &[], &[], PATCH_CAP, READ_DEADLINE)?;
        if src.code != Some(0) {
            return Err(invalid(src.stderr));
        }
        if src.truncated {
            return Err(invalid("the patch is too big to compare"));
        }
        let ids = self.ran(
            &["patch-id", "--stable"],
            &[],
            &src.stdout,
            1 << 20,
            READ_DEADLINE,
        )?;
        if ids.code != Some(0) {
            return Err(invalid(ids.stderr));
        }
        Ok(String::from_utf8_lossy(&ids.stdout)
            .lines()
            .filter_map(|l| {
                let mut p = l.split_whitespace();
                Some((p.next()?.to_string(), p.next()?.to_string()))
            })
            .collect())
    }
    /// Where `head`'s branch left the line it came from: its merge base with the nearest of the
    /// default branches there are.
    fn base_of(&self, head: &str) -> ApiResult<Option<String>> {
        let mut refs = vec![];
        for r in BASES {
            if self.commit(r)?.is_some() {
                refs.push(*r);
            }
        }
        if refs.is_empty() {
            return Ok(None);
        }
        let mut args = vec!["merge-base", head];
        args.extend(refs);
        Ok(self.may(&args)?.filter(|b| !b.is_empty()))
    }
    /// The tree the working directory would commit as, untracked files included, through a
    /// throwaway index inside `<node_home>/staging/` (the workspace's own index is never touched),
    /// and the own change in it.
    fn fingerprint(&self, head: &str) -> ApiResult<GitAnswer> {
        let tree = self.c.fingerprint_tree(self.dir, READ_DEADLINE)?;
        let own = match self.base_of(head)? {
            Some(base) => {
                let patch = self
                    .patch_ids(&["diff-tree", "-p", "--no-color", &base, &tree])?
                    .into_iter()
                    .next()
                    .map(|(p, _)| p)
                    .unwrap_or_else(|| "-".into());
                Some(OwnChange { base, patch })
            }
            None => None,
        };
        Ok(GitAnswer::Fingerprint { tree, own })
    }
    /// The commit on `up` that brought `head`'s change in (the Hub's `upstream::presence`).
    fn landed(&self, head: &str, up: &str) -> ApiResult<Option<String>> {
        if self.test(&["merge-base", "--is-ancestor", head, up])? {
            return Ok(Some(head.into()));
        }
        // no shared history: it can't be on `up`
        let Some(mb) = self.merge_base(head, up)? else {
            return Ok(None);
        };
        let range = format!("{mb}..{up}");
        let upstream = self.patch_ids(&["log", "--no-merges", "-p", "--no-color", &range])?;
        let find = |pid: &str| {
            upstream
                .iter()
                .find(|(p, _)| p == pid)
                .map(|(_, c)| c.clone())
        };
        let cherry = self.line(&["cherry", up, head])?;
        if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
            let tip = self.patch_ids(&["show", "-p", "--no-color", "--format=commit %H", head])?;
            if let Some(c) = tip.first().and_then(|(p, _)| find(p)) {
                return Ok(Some(c));
            }
        }
        // squash merge: one upstream commit with the whole change
        let all = self.patch_ids(&["diff-tree", "-p", "--no-color", &mb, head])?;
        Ok(all.first().and_then(|(p, _)| find(p)))
    }
    /// The working tree's changes, as `status --porcelain -z --ignore-submodules=all` lists them,
    /// plus whether git stdout hit [`OUT_CAP`].
    fn status(&self) -> ApiResult<(Vec<StatusEntry>, bool)> {
        let (out, more) = self.out(
            &["status", "--porcelain", "-z", "--ignore-submodules=all"],
            OUT_CAP,
        )?;
        Ok((porcelain(&out), more))
    }

    /// Whether one reflog subject represents commits authored or replayed on this branch (as
    /// opposed to a pure fast-forward or reset onto an upstream tip).
    fn is_branch_commit_reflog_action(&self, entry_sha: &str, subject: &str) -> ApiResult<bool> {
        if subject.starts_with("commit:")
            || subject.starts_with("commit (")
            || subject.starts_with("cherry-pick:")
            || subject.starts_with("revert:")
            || subject.starts_with("am:")
        {
            return Ok(true);
        }
        if (subject.starts_with("merge ") || subject.starts_with("pull "))
            && subject.contains(": Merge made by ")
        {
            return Ok(true);
        }
        if let Some(rest) = subject.strip_prefix("rebase (finish): ")
            && let Some((_, onto)) = rest.rsplit_once(" onto ")
        {
            let onto = onto.trim();
            if onto.is_empty() || onto == entry_sha {
                return Ok(false);
            }
            if onto.len() == entry_sha.len() && onto.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(true);
            }
            return Ok(self.commit(onto)?.as_deref() != Some(entry_sha));
        }
        Ok(false)
    }

    /// Whether `branch_name`'s reflog shows `to_sha` arriving via work authored on that branch.
    fn branch_authored_commit(&self, branch_name: &str, to_sha: &str) -> ApiResult<bool> {
        if branch_name.is_empty() || branch_name.starts_with('-') || branch_name == "HEAD" {
            return Ok(false);
        }
        let limit = BRANCH_REFLOG_SCAN_LIMIT.to_string();
        let ref_spec = format!("refs/heads/{branch_name}");
        let r = self.ran(
            &["log", "-g", "-n", &limit, "--format=%H%x1f%gs", &ref_spec],
            &[("LC_ALL", "C")],
            &[],
            OUT_CAP,
            READ_DEADLINE,
        )?;
        if r.code != Some(0) {
            return Ok(false);
        }
        for line in String::from_utf8_lossy(&r.stdout).lines() {
            let Some((sha, subject)) = line.split_once('\u{1f}') else {
                continue;
            };
            if sha == to_sha && self.is_branch_commit_reflog_action(sha, subject)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns true only when `to_sha` was merged into `from_sha` via a non-fast-forward merge or
    /// fast-forwarded after `to_ref` actually authored commits, NOT when `to_ref` is an untouched
    /// branch whose recorded base lags behind `from_sha` or that was fast-forwarded onto mainline.
    fn is_branch_merged(&self, from_sha: &str, to_ref: &str, to_sha: &str) -> ApiResult<bool> {
        if !self.test(&["merge-base", "--is-ancestor", to_sha, from_sha])? {
            return Ok(false);
        }
        let branch_name = if to_ref == "HEAD" {
            self.may(&["symbolic-ref", "--short", "-q", "HEAD"])?
                .unwrap_or_else(|| "HEAD".to_string())
        } else {
            to_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(to_ref)
                .to_string()
        };
        if branch_name != "HEAD" {
            let key = format!(
                "branch.{branch_name}.{}",
                crate::workspace::BRANCH_BASE_CONFIG_SUFFIX
            );
            if let Some(base_ref) = self.may(&["config", "--local", "--get", &key])?
                && let Some(orig_sha) = self.commit(&base_ref)?
                && to_sha == orig_sha
            {
                return Ok(false);
            }
        }
        // Non-fast-forward merge check: an untouched branch pointing at an older mainline commit has
        // `oldest^1 == to_sha` along `--first-parent --ancestry-path to_sha..from_sha`, whereas a
        // side branch merged via `--no-ff` enters `from_sha` through a non-first parent.
        if to_sha != from_sha {
            let span = format!("{to_sha}..{from_sha}");
            let (out, more) = self.out(
                &["rev-list", "--first-parent", "--ancestry-path", &span],
                OUT_CAP,
            )?;
            if !more
                && let Some(oldest) = String::from_utf8_lossy(&out)
                    .lines()
                    .rfind(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_string())
                && self.commit(&format!("{oldest}^1"))?.as_deref() != Some(to_sha)
            {
                return Ok(true);
            }
        }
        // Fast-forward merge check: distinguish branches that actually authored/replayed commits
        // from untouched branches fast-forwarded onto mainline (e.g. agent `git pull --ff-only`
        // or 0-commit `git rebase origin/main`).
        self.branch_authored_commit(&branch_name, to_sha)
    }
    /// Stat and patch of `cmd … spec` (`show --format= <sha>`, `diff <a>...<b>`) with paths as they
    /// are (`docs/对话.md`), both stat and patch bounded within the wire frame budget.
    fn stat_patch(&self, cmd: &[&str], spec: &str, max: u32) -> ApiResult<(String, String, bool)> {
        fn with<'a>(cmd: &[&'a str], extra: &[&'a str], spec: &'a str) -> Vec<&'a str> {
            let mut all = vec!["-c", "core.quotePath=false"];
            all.extend_from_slice(cmd);
            all.extend_from_slice(extra);
            all.push(spec);
            all
        }
        let (stat_bytes, stat_more) = self.out(
            &with(cmd, &["--stat=120"], spec),
            DIFF_STAT_MAX_BYTES + SLACK,
        )?;
        let (stat, stat_cut) = cut(text(&stat_bytes), DIFF_STAT_MAX_BYTES, stat_more);
        let eff_max = (max as usize).min(DIFF_PATCH_MAX_BYTES);
        let (patch, patch_more) = self.out(
            &with(cmd, &["--patch", "--no-color"], spec),
            (eff_max + SLACK).min(OUT_CAP),
        )?;
        let (patch, patch_cut) = cut(text(&patch), eff_max, patch_more);
        Ok((stat, patch, stat_cut || patch_cut))
    }

    /// The repository's default branch name (`origin/<name>` when `origin` tracks it and local is
    /// not strictly ahead, else local `<name>`), resolved deterministically from `origin/HEAD`,
    /// `init.defaultBranch`, or `main`/`master`.
    fn default_branch(&self) -> ApiResult<Option<String>> {
        let resolve_candidate = |name: &str| -> ApiResult<Option<String>> {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.starts_with('-') {
                return Ok(None);
            }
            let remote_sha = self.commit(&format!("refs/remotes/origin/{trimmed}"))?;
            let local_sha = self.commit(&format!("refs/heads/{trimmed}"))?;
            match (remote_sha, local_sha) {
                (Some(r), Some(l)) => {
                    if l != r && self.test(&["merge-base", "--is-ancestor", &r, &l])? {
                        Ok(Some(trimmed.to_string()))
                    } else {
                        Ok(Some(format!("origin/{trimmed}")))
                    }
                }
                (Some(_), None) => Ok(Some(format!("origin/{trimmed}"))),
                (None, Some(_)) => Ok(Some(trimmed.to_string())),
                (None, None) => Ok(None),
            }
        };
        if let Some(sym) =
            self.may(&["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"])?
        {
            let short = sym.strip_prefix("origin/").unwrap_or(&sym);
            if let Some(found) = resolve_candidate(short)? {
                return Ok(Some(found));
            }
        }
        if let Some(cfg) = self.may(&["config", "--get", "init.defaultBranch"])?
            && let Some(found) = resolve_candidate(&cfg)?
        {
            return Ok(Some(found));
        }
        for fallback in ["main", "master"] {
            if let Some(found) = resolve_candidate(fallback)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    fn answer(
        &self,
        r: &GitRead,
        observed_head: &str,
        observed_status: Option<(&[u8], bool)>,
    ) -> ApiResult<(String, GitAnswer)> {
        Ok(match r {
            GitRead::Show {
                rev: at,
                path: Some(path),
                max,
            } => self.answer_blob(at, path, *max)?,
            GitRead::Show {
                rev: at,
                path: None,
                max,
            } => self.answer_commit(at, *max)?,
            GitRead::Log { range, max } => self.answer_log(range, *max)?,
            GitRead::Diff { range, max } => self.answer_diff(range, *max)?,
            GitRead::DiffSummary { range, max_files } => {
                self.answer_diff_summary(range, *max_files)?
            }
            GitRead::FileDiff {
                range,
                path,
                old_path,
                max,
            } => self.answer_file_diff(range, path, old_path.as_ref(), *max)?,
            GitRead::IsAncestor { ancestor, of } => {
                let a = self.must(ancestor)?;
                let of = self.must(of)?;
                let yes = self.test(&["merge-base", "--is-ancestor", &a, &of])?;
                (of, GitAnswer::IsAncestor { yes })
            }
            GitRead::Status => {
                let (entries, more) = match observed_status {
                    Some((bytes, status_more)) => (porcelain(bytes), status_more),
                    None => self.status()?,
                };
                let total = (!more).then(|| u32::try_from(entries.len()).unwrap_or(u32::MAX));
                (
                    observed_head.to_string(),
                    GitAnswer::Status {
                        entries,
                        truncated: more,
                        total,
                    },
                )
            }
            GitRead::Fingerprint => {
                let head = self.must("HEAD")?;
                let a = self.fingerprint(&head)?;
                (head, a)
            }
            GitRead::ChangedPaths { from, to, max } => {
                let (from, to) = (rev(from)?, rev(to)?);
                let (out, more) = self.out(&["diff", "--name-only", "-z", from, to], OUT_CAP)?;
                let mut paths: Vec<String> = out
                    .split(|b| *b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| String::from_utf8_lossy(p).to_string())
                    .collect();
                let truncated = more || paths.len() > *max as usize;
                paths.truncate(*max as usize);
                (to.to_string(), GitAnswer::ChangedPaths { paths, truncated })
            }
            GitRead::Landed { commit, onto } => {
                let commit = self.must(commit)?;
                let up = self.must(onto)?;
                let landed = self.landed(&commit, &up)?;
                (up, GitAnswer::Landed { commit: landed })
            }
            GitRead::RemoteTags { remote } => {
                let remote = rev(remote)?;
                let r = self
                    .c
                    .ls_remote_tags(self.dir, remote, OUT_CAP, NET_DEADLINE)?;
                if r.code != Some(0) {
                    return Err(invalid(r.stderr));
                }
                (
                    String::new(),
                    GitAnswer::RemoteTags {
                        tags: remote_tags(&String::from_utf8_lossy(&r.stdout)),
                    },
                )
            }
            GitRead::RemoteUrl { remote } => {
                let key = format!("remote.{}.url", rev(remote)?);
                let url = self
                    .may(&["config", "--get", &key])?
                    .map(|u| no_credentials(&u));
                (String::new(), GitAnswer::RemoteUrl { url })
            }
            GitRead::DefaultBranch => (
                String::new(),
                GitAnswer::DefaultBranch {
                    branch: self.default_branch()?,
                },
            ),
            GitRead::BranchUnpushed {
                branch,
                max_commits,
                default_branch,
            } => self.answer_branch_unpushed(branch, *max_commits, default_branch.as_deref())?,
            GitRead::TrackedIgnored { .. } => {
                return Err(Error::new(
                    Code::Unsupported,
                    "this git read is not served here yet",
                ));
            }
        })
    }

    /// A bounded file at a commit; a missing revision or path stays a not-found answer.
    fn answer_blob(&self, at: &str, path: &RelPath, max: u32) -> ApiResult<(String, GitAnswer)> {
        let Some(sha) = self.commit(at)? else {
            return Ok((String::new(), not_found()));
        };
        let spec = format!("{sha}:{}", path.as_str());
        let eff_max = (max as usize).min(BLOB_WIRE_MAX_BYTES);
        Ok(match self.out(&["show", &spec], eff_max) {
            Ok((bytes, truncated)) => (
                sha,
                GitAnswer::Blob {
                    found: true,
                    bytes,
                    truncated,
                },
            ),
            Err(e) if e.code == Code::Invalid => (sha, not_found()),
            Err(e) => return Err(e),
        })
    }

    /// A commit's metadata, stat and bounded patch at its resolved SHA.
    fn answer_commit(&self, at: &str, max: u32) -> ApiResult<(String, GitAnswer)> {
        let Some(sha) = self.commit(at)? else {
            return Ok((String::new(), not_found()));
        };
        let meta = self.line(&[
            "show",
            "-s",
            "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct%x1f%B",
            &sha,
        ])?;
        let f: Vec<&str> = meta.splitn(6, '\u{1f}').collect();
        let (stat, patch, truncated) = self.stat_patch(&["show", "--format="], &sha, max)?;
        let commit = CommitInfo {
            sha: f.first().copied().unwrap_or(&sha).to_string(),
            abbrev: f.get(1).map(|h| h.to_string()),
            subject: f.get(2).copied().unwrap_or_default().to_string(),
            author: f.get(3).copied().unwrap_or_default().to_string(),
            time: Timestamp(f.get(4).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0) * 1000),
            body: Some(f.get(5).copied().unwrap_or_default().to_string()),
        };
        Ok((
            sha,
            GitAnswer::Commit {
                commit,
                stat,
                patch,
                truncated,
            },
        ))
    }

    /// Read one extra log entry to preserve the original truncation signal and exact commit total.
    fn answer_log(&self, range: &RevRange, max: u32) -> ApiResult<(String, GitAnswer)> {
        let to = self.must(&range.to)?;
        let span = match &range.from {
            Some(from) => format!("{}..{to}", self.must(from)?),
            None => to.clone(),
        };
        let eff_max = max.min(GIT_LOG_MAX_COMMITS);
        // one more than asked: whether there are more
        let n = (u64::from(eff_max) + 1).to_string();
        let log = self.line(&[
            "log",
            "--no-color",
            "-n",
            &n,
            "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct",
            &span,
        ])?;
        let mut commits = parse_log_commits(&log);
        let truncated = commits.len() > eff_max as usize;
        commits.truncate(eff_max as usize);
        let total = Some(if truncated {
            self.count(&span)?
        } else {
            commits.len() as u32
        });
        Ok((
            to,
            GitAnswer::Log {
                commits,
                truncated,
                total,
            },
        ))
    }

    /// Diff the resolved three-dot range, requiring its starting side.
    fn answer_diff(&self, range: &RevRange, max: u32) -> ApiResult<(String, GitAnswer)> {
        let Some(from) = &range.from else {
            return Err(Error::new(
                Code::Unsupported,
                "a diff needs the side it is from",
            ));
        };
        let to = self.must(&range.to)?;
        // what `to` changed since it left `from` (its commits of the log above)
        let span = format!("{}...{to}", self.must(from)?);
        let (stat, patch, truncated) = self.stat_patch(&["diff"], &span, max)?;
        Ok((
            to,
            GitAnswer::Diff {
                stat,
                patch,
                truncated,
            },
        ))
    }

    /// Per-file summary (status, line counts, binary flag) across `from...to`, bounded to `max_files`.
    fn answer_diff_summary(
        &self,
        range: &RevRange,
        max_files: u32,
    ) -> ApiResult<(String, GitAnswer)> {
        self.answer_diff_summary_with_cap(range, max_files, OUT_CAP)
    }

    fn answer_diff_summary_with_cap(
        &self,
        range: &RevRange,
        max_files: u32,
        raw_cap: usize,
    ) -> ApiResult<(String, GitAnswer)> {
        let Some(from) = &range.from else {
            return Err(Error::new(
                Code::Unsupported,
                "a diff needs the side it is from",
            ));
        };
        let from_sha = self.must(from)?;
        let to_sha = self.must(&range.to)?;
        let span = format!("{from_sha}...{to_sha}");
        let (out, more) = self.out(
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "-M",
                "--raw",
                "--numstat",
                "-z",
                &span,
            ],
            raw_cap,
        )?;
        let mut files = parse_raw_numstat(&out, more);
        let mut total_files = u32::try_from(files.len()).unwrap_or(u32::MAX);
        let mut total_added = 0u64;
        let mut total_removed = 0u64;
        for f in &files {
            total_added = total_added.saturating_add(u64::from(f.added));
            total_removed = total_removed.saturating_add(u64::from(f.removed));
        }
        if more {
            let short = self.ran(
                &[
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "-M",
                    "--shortstat",
                    &span,
                ],
                &[("LC_ALL", "C")],
                &[],
                SHORTSTAT_OUT_CAP,
                READ_DEADLINE,
            )?;
            if short.code == Some(0)
                && let Some((ss_files, ss_added, ss_removed)) =
                    parse_shortstat(&String::from_utf8_lossy(&short.stdout))
            {
                total_files = total_files.max(ss_files);
                total_added = total_added.max(ss_added);
                total_removed = total_removed.max(ss_removed);
            }
        }
        let cap = (max_files as usize).min(GIT_DIFF_SUMMARY_MAX_FILES as usize);
        files.truncate(cap);
        let omitted_files = total_files.saturating_sub(files.len() as u32);
        let truncated = more || omitted_files > 0;
        let merged = self.is_branch_merged(&from_sha, &range.to, &to_sha)?;
        Ok((
            to_sha,
            GitAnswer::DiffSummary {
                files,
                total_files,
                omitted_files,
                total_added,
                total_removed,
                truncated,
                merged,
            },
        ))
    }

    /// Single-file unified diff across `from...to`, bounded within the wire frame budget.
    fn answer_file_diff(
        &self,
        range: &RevRange,
        path: &RelPath,
        old_path: Option<&RelPath>,
        max: u32,
    ) -> ApiResult<(String, GitAnswer)> {
        let Some(from) = &range.from else {
            return Err(Error::new(
                Code::Unsupported,
                "a diff needs the side it is from",
            ));
        };
        let to = self.must(&range.to)?;
        let span = format!("{}...{to}", self.must(from)?);
        let old_filter = old_path.filter(|o| o.as_str() != path.as_str());
        let mut meta_args = vec![
            "--literal-pathspecs",
            "-c",
            "core.quotePath=false",
            "diff",
            "-M",
            "--raw",
            "--numstat",
            "-z",
            &span,
            "--",
        ];
        if let Some(old) = old_filter {
            meta_args.push(old.as_str());
        }
        meta_args.push(path.as_str());
        let (meta_out, meta_more) = self.out(&meta_args, OUT_CAP)?;
        let entries = parse_raw_numstat(&meta_out, meta_more);
        let Some(entry) = entries.iter().find(|e| e.path == path.as_str()).cloned() else {
            return Ok((
                to,
                GitAnswer::FileDiff {
                    found: false,
                    status: GitFileChangeKind::Modified,
                    old_path: None,
                    added: 0,
                    removed: 0,
                    binary: false,
                    patch: String::new(),
                    truncated: false,
                },
            ));
        };
        if entry.binary {
            return Ok((
                to,
                GitAnswer::FileDiff {
                    found: true,
                    status: entry.status,
                    old_path: entry.old_path,
                    added: entry.added,
                    removed: entry.removed,
                    binary: true,
                    patch: String::new(),
                    truncated: false,
                },
            ));
        }
        let eff_max = (max as usize).min(DIFF_PATCH_MAX_BYTES);
        let mut patch_args = vec![
            "--literal-pathspecs",
            "-c",
            "core.quotePath=false",
            "diff",
            "-M",
            "--patch",
            "--no-color",
            &span,
            "--",
        ];
        if entry.status == GitFileChangeKind::Renamed
            && entries.len() == 1
            && let Some(old) = old_filter
        {
            patch_args.push(old.as_str());
        }
        patch_args.push(path.as_str());
        let (raw_patch, more) = self.out(&patch_args, (eff_max + SLACK).min(OUT_CAP))?;
        let (patch, truncated) = cut(text(&raw_patch), eff_max, more);
        Ok((
            to,
            GitAnswer::FileDiff {
                found: true,
                status: entry.status,
                old_path: entry.old_path,
                added: entry.added,
                removed: entry.removed,
                binary: false,
                patch,
                truncated,
            },
        ))
    }

    /// What `from..to` holds each way, and where they met.
    fn range(&self, from: &str, to: &str) -> ApiResult<RangeFacts> {
        let a = self.must(from)?;
        let b = self.must(to)?;
        let merge_base = self.merge_base(&a, &b)?;
        // the paths both sides changed since they met
        let mut overlap = vec![];
        if let Some(mb) = &merge_base {
            let changed = |side: &str| -> ApiResult<Vec<RelPath>> {
                let o = self.out(
                    &["diff", "--name-only", "-z", "--no-renames", mb, side],
                    OUT_CAP,
                )?;
                Ok(names(&o.0))
            };
            let theirs = changed(&b)?;
            overlap = changed(&a)?
                .into_iter()
                .filter(|p| theirs.contains(p))
                .collect();
        }
        // exit 0: it merges cleanly; 1: the conflicted paths follow the tree
        let m = self
            .c
            .read_quarantined_objects(
                self.dir,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    "--no-messages",
                    "-z",
                    &a,
                    &b,
                ],
                &[],
                &[],
                OUT_CAP,
                READ_DEADLINE,
            )
            .map_err(|f| match f {
                Failed::Forbidden(e) => Error::new(Code::Forbidden, e),
                other => Error::new(Code::Internal, String::from(other)),
            })?;
        if m.code.is_none() {
            return Err(Error::new(Code::Internal, "git cancelled or timed out"));
        }
        let conflicts = match m.code {
            Some(0) => vec![],
            Some(1) => {
                let mut parts = m.stdout.splitn(2, |b| *b == 0);
                parts.next();
                names(parts.next().unwrap_or_default())
            }
            _ => return Err(invalid(format!("merge-tree: {}", m.stderr))),
        };
        Ok(RangeFacts {
            merge_base,
            ahead: self.count(&format!("{a}..{b}"))?,
            behind: self.count(&format!("{b}..{a}"))?,
            from: a,
            to: b,
            overlap,
            conflicts,
        })
    }

    fn resolve_local_or_origin_ref(&self, b: &str) -> ApiResult<Option<String>> {
        let trimmed = rev(b.trim())?;
        if !is_valid_branch_refname(trimmed) {
            return Err(invalid("not a valid branch name"));
        }
        let full = if let Some(rest) = trimmed.strip_prefix("origin/") {
            if !is_valid_branch_refname(rest) {
                return Err(invalid("not a valid branch name"));
            }
            format!("refs/remotes/origin/{rest}")
        } else {
            format!("refs/heads/{trimmed}")
        };
        Ok(self.commit(&full)?.map(|_| full))
    }

    fn remote_refs_list<'b>(&self, cache: &'b mut Option<String>) -> ApiResult<&'b str> {
        if cache.is_none() {
            let (out, _) = self.out(
                &["for-each-ref", "--format=%(refname)", "refs/remotes/"],
                OUT_CAP,
            )?;
            *cache = Some(String::from_utf8_lossy(&out).into_owned());
        }
        Ok(cache.as_deref().unwrap_or_default())
    }

    fn remote_default_branch(
        &self,
        preferred: Option<&str>,
    ) -> ApiResult<Option<(String, String)>> {
        let mut refs_cache: Option<String> = None;
        if let Some(raw_pref) = preferred {
            let pref = normalize_preferred_branch(raw_pref)?;
            let origin_full = format!("refs/remotes/origin/{pref}");
            if self.commit(&origin_full)?.is_some() {
                return Ok(Some((format!("origin/{pref}"), origin_full)));
            }
            for full in self
                .remote_refs_list(&mut refs_cache)?
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                if let Some(short) = full.strip_prefix("refs/remotes/")
                    && !short.ends_with("/HEAD")
                    && short.split_once('/').is_some_and(|(_, br)| br == pref)
                    && self.commit(full)?.is_some()
                {
                    return Ok(Some((short.to_string(), full.to_string())));
                }
            }
        }
        if let Some(sym) =
            self.may(&["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"])?
        {
            let short = sym.strip_prefix("origin/").unwrap_or(&sym);
            let full = format!("refs/remotes/origin/{short}");
            if self.commit(&full)?.is_some() {
                return Ok(Some((format!("origin/{short}"), full)));
            }
        }
        for candidate in ["origin/main", "origin/master"] {
            let full = format!("refs/remotes/{candidate}");
            if self.commit(&full)?.is_some() {
                return Ok(Some((candidate.to_string(), full)));
            }
        }
        let list = self.remote_refs_list(&mut refs_cache)?;
        for full in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(remote) = full
                .strip_prefix("refs/remotes/")
                .and_then(|r| r.strip_suffix("/HEAD"))
                && !remote.is_empty()
                && !remote.contains('/')
                && let Some(sym) = self.may(&[
                    "symbolic-ref",
                    "--short",
                    "-q",
                    &format!("refs/remotes/{remote}/HEAD"),
                ])?
            {
                let full_target = format!("refs/remotes/{sym}");
                if self.commit(&full_target)?.is_some() {
                    return Ok(Some((sym, full_target)));
                }
            }
        }
        for full in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(short) = full.strip_prefix("refs/remotes/")
                && !short.ends_with("/HEAD")
                && short
                    .split_once('/')
                    .is_some_and(|(_, br)| matches!(br, "main" | "master"))
                && self.commit(full)?.is_some()
            {
                return Ok(Some((short.to_string(), full.to_string())));
            }
        }
        Ok(None)
    }

    fn branch_landed_on(
        &self,
        head_sha: &str,
        onto_ref: &str,
        mb: Option<&str>,
    ) -> ApiResult<bool> {
        // 1. Direct ancestor (fast-forward or merge commit).
        if self.test(&["merge-base", "--is-ancestor", head_sha, onto_ref])? {
            return Ok(true);
        }
        // Exact fast path when `onto_ref` is an ancestor of `head_sha` (`mb == onto_sha`):
        // `mb..onto_ref` is empty and `merge-tree` always produces `head_sha^{tree}`, so
        // compare `head_sha^{tree}` vs `onto_ref^{tree}` directly without patch-id/merge-tree spawns.
        if let Some(mb_sha) = mb
            && self.commit(onto_ref)?.as_deref() == Some(mb_sha)
        {
            let head_tree = self.may(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{head_sha}^{{tree}}"),
            ])?;
            let onto_tree = self.may(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{onto_ref}^{{tree}}"),
            ])?;
            return Ok(head_tree.is_some() && head_tree == onto_tree);
        }
        // 2. Patch-id equivalence (`git cherry` all `-`, or squashed single diff-tree patch).
        match self.landed(head_sha, onto_ref) {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => {}
            Err(e) if e.code == Code::Invalid => {}
            Err(e) => return Err(e),
        }
        let cherry = self.line(&["cherry", onto_ref, head_sha])?;
        if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
            return Ok(true);
        }
        // 3. Clean `merge-tree` leaving `onto_ref`'s tree untouched (for bounded branch depth).
        //    Runs with quarantined temporary objects so `.git/objects` stays strictly read-only.
        let onto_count = self
            .line(&[
                "rev-list",
                "--count",
                &format!("{onto_ref}..{head_sha}"),
                "--",
            ])?
            .parse::<u32>()
            .map_err(|_| invalid("rev-list printed no count"))?;
        if onto_count <= MAX_MERGE_TREE_LANDED_COMMITS {
            let mt = self
                .c
                .read_quarantined_objects(
                    self.dir,
                    &[
                        "merge-tree",
                        "--write-tree",
                        "--no-messages",
                        "-z",
                        onto_ref,
                        head_sha,
                    ],
                    &[],
                    &[],
                    OUT_CAP,
                    READ_DEADLINE,
                )
                .map_err(|f| match f {
                    Failed::Forbidden(e) => Error::new(Code::Forbidden, e),
                    other => Error::new(Code::Internal, String::from(other)),
                })?;
            if mt.code == Some(0)
                && let Some(onto_tree) = self.may(&[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{onto_ref}^{{tree}}"),
                ])?
            {
                let merged_tree = mt
                    .stdout
                    .split(|b| *b == 0)
                    .next()
                    .map(|b| String::from_utf8_lossy(b).trim().to_string())
                    .unwrap_or_default();
                if !merged_tree.is_empty() && merged_tree == onto_tree {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn answer_branch_unpushed(
        &self,
        branch: &str,
        max_commits: u32,
        preferred_default: Option<&str>,
    ) -> ApiResult<(String, GitAnswer)> {
        let branch = rev(branch)?;
        if !is_valid_branch_refname(branch) {
            return Err(invalid("not a valid branch name"));
        }
        let head_ref = format!("refs/heads/{branch}");
        let Some(head_sha) = self.commit(&head_ref)? else {
            return Ok((
                String::new(),
                GitAnswer::BranchUnpushed {
                    branch_exists: false,
                    head_sha: None,
                    has_remotes: false,
                    unpushed_commits: 0,
                    landed_on_default: false,
                    default_branch: None,
                    commits: vec![],
                    files_changed: 0,
                    insertions: 0,
                    deletions: 0,
                    changed_files: vec![],
                },
            ));
        };
        let has_remotes = !self.line(&["remote"])?.is_empty();
        let has_remote_refs = has_remotes
            && !self
                .line(&["for-each-ref", "--count=1", "refs/remotes/"])?
                .is_empty();
        let fallback_local = |pref: Option<&str>| -> ApiResult<(Option<String>, Option<String>)> {
            if let Some(raw_pref) = pref {
                let p = normalize_preferred_branch(raw_pref)?;
                if let Some(full) = self.resolve_local_or_origin_ref(p)? {
                    return Ok((Some(p.to_string()), Some(full)));
                }
            }
            Ok(match self.default_branch()? {
                Some(b) => {
                    let resolved = self.resolve_local_or_origin_ref(&b)?;
                    (Some(b), resolved)
                }
                None => (None, None),
            })
        };
        let (default_branch, default_ref) = if has_remotes {
            match self.remote_default_branch(preferred_default)? {
                Some((disp, full)) => (Some(disp), Some(full)),
                None => fallback_local(preferred_default)?,
            }
        } else {
            fallback_local(preferred_default)?
        };
        let same_as_default_without_remote_refs = !has_remote_refs
            && default_ref
                .as_deref()
                .and_then(|dref| self.commit(dref).ok().flatten())
                .is_some_and(|dsha| dsha == head_sha);
        let unpushed_commits = if !has_remotes {
            0
        } else if has_remote_refs {
            self.line(&["rev-list", "--count", &head_ref, "--not", "--remotes", "--"])?
                .parse::<u32>()
                .map_err(|_| invalid("rev-list printed no count"))?
        } else if same_as_default_without_remote_refs {
            self.line(&["rev-list", "--count", &head_sha, "--"])?
                .parse::<u32>()
                .map_err(|_| invalid("rev-list printed no count"))?
        } else if let Some(dref) = &default_ref {
            self.line(&["rev-list", "--count", &format!("{dref}..{head_sha}"), "--"])?
                .parse::<u32>()
                .map_err(|_| invalid("rev-list printed no count"))?
        } else {
            self.line(&["rev-list", "--count", &head_sha, "--"])?
                .parse::<u32>()
                .map_err(|_| invalid("rev-list printed no count"))?
        };
        let remote_onto_ref = default_ref
            .as_deref()
            .filter(|r| !has_remotes || r.starts_with("refs/remotes/"));
        let mut onto_mb_cache: Option<(&str, Option<String>)> = None;
        let landed_on_default = if unpushed_commits > 0 {
            match remote_onto_ref {
                Some(dref) => {
                    let mb = self.merge_base(&head_sha, dref)?;
                    let landed = self.branch_landed_on(&head_sha, dref, mb.as_deref())?;
                    onto_mb_cache = Some((dref, mb));
                    landed
                }
                None => false,
            }
        } else if let Some(dref) = remote_onto_ref {
            self.test(&["merge-base", "--is-ancestor", &head_sha, dref])?
        } else {
            false
        };

        let mut commits = vec![];
        let mut files_changed = 0u32;
        let mut insertions = 0u64;
        let mut deletions = 0u64;
        let mut changed_files = vec![];

        if unpushed_commits > 0 && !landed_on_default {
            let eff_max = max_commits.min(GIT_LOG_MAX_COMMITS);
            if eff_max > 0 {
                let n = eff_max.to_string();
                let log = if has_remote_refs {
                    self.line(&[
                        "log",
                        "--no-color",
                        "-n",
                        &n,
                        "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct",
                        &head_ref,
                        "--not",
                        "--remotes",
                        "--",
                    ])?
                } else if !same_as_default_without_remote_refs && let Some(dref) = &default_ref {
                    let span = format!("{dref}..{head_sha}");
                    self.line(&[
                        "log",
                        "--no-color",
                        "-n",
                        &n,
                        "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct",
                        &span,
                        "--",
                    ])?
                } else {
                    self.line(&[
                        "log",
                        "--no-color",
                        "-n",
                        &n,
                        "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct",
                        &head_sha,
                        "--",
                    ])?
                };
                commits = parse_log_commits(&log);
            }

            let remote_branch_ref = format!("refs/remotes/origin/{branch}");
            let remote_branch_base = if has_remote_refs
                && let Some(rsha) = self.commit(&remote_branch_ref)?
                && self.test(&["merge-base", "--is-ancestor", &rsha, &head_sha])?
            {
                Some(rsha)
            } else {
                None
            };
            let diff_base = if let Some(rb) = remote_branch_base {
                Some(rb)
            } else if !same_as_default_without_remote_refs && let Some(dref) = &default_ref {
                if let Some((cached_ref, cached_mb)) = &onto_mb_cache
                    && *cached_ref == dref.as_str()
                {
                    cached_mb.clone()
                } else {
                    self.merge_base(&head_sha, dref)?
                }
            } else {
                let rev_args: Vec<&str> = if has_remote_refs {
                    vec![
                        "rev-list",
                        "--reverse",
                        &head_ref,
                        "--not",
                        "--remotes",
                        "--",
                    ]
                } else {
                    vec!["rev-list", "--reverse", &head_sha, "--"]
                };
                if let Some(oldest) = self
                    .may(&rev_args)?
                    .and_then(|s| s.lines().next().map(str::trim).map(str::to_string))
                    .filter(|s| !s.is_empty())
                {
                    self.commit(&format!("{oldest}^"))?
                } else {
                    None
                }
            };

            if let Some(base) = diff_base {
                let span = format!("{base}..{head_sha}");
                let short = self.ran(
                    &[
                        "-c",
                        "core.quotePath=false",
                        "diff",
                        "--shortstat",
                        &span,
                        "--",
                    ],
                    &[("LC_ALL", "C")],
                    &[],
                    SHORTSTAT_OUT_CAP,
                    READ_DEADLINE,
                )?;
                if short.code == Some(0)
                    && let Some((f, a, d)) =
                        parse_shortstat(&String::from_utf8_lossy(&short.stdout))
                {
                    files_changed = f;
                    insertions = a;
                    deletions = d;
                }
                let (paths_out, _) = self.out(
                    &[
                        "-c",
                        "core.quotePath=false",
                        "diff",
                        "--name-only",
                        "-z",
                        &span,
                        "--",
                    ],
                    OUT_CAP,
                )?;
                changed_files = paths_out
                    .split(|b| *b == 0)
                    .filter(|p| !p.is_empty())
                    .take(UNPUSHED_CHANGED_FILES_CAP)
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
            } else {
                let short = self.ran(
                    &[
                        "-c",
                        "core.quotePath=false",
                        "diff-tree",
                        "--root",
                        "--no-commit-id",
                        "-r",
                        "--shortstat",
                        &head_sha,
                        "--",
                    ],
                    &[("LC_ALL", "C")],
                    &[],
                    SHORTSTAT_OUT_CAP,
                    READ_DEADLINE,
                )?;
                if short.code == Some(0)
                    && let Some((f, a, d)) =
                        parse_shortstat(&String::from_utf8_lossy(&short.stdout))
                {
                    files_changed = f;
                    insertions = a;
                    deletions = d;
                }
                let (paths_out, _) = self.out(
                    &[
                        "-c",
                        "core.quotePath=false",
                        "diff-tree",
                        "--root",
                        "--no-commit-id",
                        "-r",
                        "--name-only",
                        "-z",
                        &head_sha,
                        "--",
                    ],
                    OUT_CAP,
                )?;
                changed_files = paths_out
                    .split(|b| *b == 0)
                    .filter(|p| !p.is_empty())
                    .take(UNPUSHED_CHANGED_FILES_CAP)
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
            }
        }

        Ok((
            head_sha.clone(),
            GitAnswer::BranchUnpushed {
                branch_exists: true,
                head_sha: Some(head_sha),
                has_remotes,
                unpushed_commits,
                landed_on_default,
                default_branch,
                commits,
                files_changed,
                insertions,
                deletions,
                changed_files,
            },
        ))
    }
}

fn not_found() -> GitAnswer {
    GitAnswer::Blob {
        found: false,
        bytes: vec![],
        truncated: false,
    }
}

/// `-z` names, as relative paths (one that is no valid relative path is left out).
fn names(bytes: &[u8]) -> Vec<RelPath> {
    bytes
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .filter_map(|n| RelPath::new(String::from_utf8_lossy(n).into_owned()).ok())
        .collect()
}

/// Walk `git status --porcelain -z` entries, invoking `f(code, path)` and properly skipping the
/// secondary path token on renames/copies.
fn walk_porcelain_z(out: &[u8], mut f_cb: impl FnMut(&str, &str)) {
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        if f.len() < 4 {
            continue;
        }
        let code = String::from_utf8_lossy(&f[..2]);
        let path = String::from_utf8_lossy(&f[3..]);
        if code.contains('R') || code.contains('C') {
            fields.next();
        }
        f_cb(&code, &path);
    }
}

/// `status --porcelain -z` as entries: a rename's or copy's old path (the field after it) is
/// skipped, a directory's trailing `/` dropped; a path that is no relative path is left out.
fn porcelain(out: &[u8]) -> Vec<StatusEntry> {
    let mut entries = vec![];
    walk_porcelain_z(out, |code, path| {
        if let Ok(path) = RelPath::new(path.trim_end_matches('/')) {
            entries.push(StatusEntry {
                path,
                code: code.to_string(),
            });
        }
    });
    entries
}

/// Count `(tracked, untracked)` entries from `git status --porcelain -z`.
pub(crate) fn parse_porcelain_dirty_counts(out: &[u8]) -> (u32, u32) {
    let mut tracked = 0u32;
    let mut untracked = 0u32;
    walk_porcelain_z(out, |code, _| {
        if code == "??" {
            untracked = untracked.saturating_add(1);
        } else if code != "!!" {
            tracked = tracked.saturating_add(1);
        }
    });
    (tracked, untracked)
}

/// Parse `%H\x1f%h\x1f%s\x1f%an\x1f%ct` commit log lines.
fn parse_log_commits(out: &str) -> Vec<CommitInfo> {
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.splitn(5, '\u{1f}').collect();
            CommitInfo {
                sha: f.first().copied().unwrap_or_default().to_string(),
                abbrev: f.get(1).map(|h| h.to_string()),
                subject: f.get(2).copied().unwrap_or_default().to_string(),
                author: f.get(3).copied().unwrap_or_default().to_string(),
                time: Timestamp(f.get(4).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0) * 1000),
                body: None,
            }
        })
        .collect()
}

/// `ls-remote --tags` as `(name, commit)`: the peeled line (`^{}`) of an annotated tag names its
/// commit.
fn remote_tags(out: &str) -> Vec<(String, String)> {
    let mut tags: Vec<(String, String)> = vec![];
    for l in out.lines() {
        let Some((sha, r)) = l.split_once('\t') else {
            continue;
        };
        let Some(name) = r.strip_prefix("refs/tags/") else {
            continue;
        };
        let (name, peeled) = match name.strip_suffix("^{}") {
            Some(n) => (n, true),
            None => (name, false),
        };
        match tags.iter_mut().find(|(n, _)| n == name) {
            Some(t) if peeled => t.1 = sha.into(),
            Some(_) => {}
            None => tags.push((name.into(), sha.into())),
        }
    }
    tags
}

/// A remote URL without what may be a credential in it (`https://user:token@host/…`).
fn no_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (auth, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match auth.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{path}"),
        None => url.to_string(),
    }
}

/// Recognize explicit Git/SSH auth evidence, not general permission, network or transport
/// errors. Helpers need not identify their credential store; don't infer Keychain from a 401.
pub(crate) fn authentication_error(stderr: &str) -> Option<Error> {
    let lower = stderr.to_ascii_lowercase();
    let detail = if lower.contains("user interaction is not allowed")
        || lower.contains("errsecinteractionnotallowed")
    {
        "Git's credential provider needs interaction unavailable to this Node; configure non-interactive credentials"
    } else if lower.contains("terminal prompts disabled")
        || lower.contains("authentication failed for")
        || lower.contains("permission denied (publickey")
        || lower.contains("permission denied (keyboard-interactive")
    {
        "Git could not authenticate; configure non-interactive credentials for this operation"
    } else {
        return None;
    };
    Some(Error::new(Code::Forbidden, detail))
}

/// The facts `q` asks for in the checkout at `dir`, after fetching `origin` (with its tags) when it
/// asks for that. A `dir` that is no checkout with a commit, or a read git refuses, is `invalid`; a
/// fetch the remote refuses is `invalid` with git's words; git not finishing (its deadline) is
/// `internal`.
pub(crate) fn facts(c: &Commands, dir: &Path, q: &GitQuery) -> ApiResult<GitFacts> {
    let g = Git { c, dir };
    if q.fetch {
        let r = c.fetch_remote(dir, "origin", true, NET_DEADLINE)?;
        match r.code {
            Some(0) => {}
            Some(_) => {
                return Err(authentication_error(&r.stderr)
                    .unwrap_or_else(|| invalid(format!("fetch: {}", r.stderr))));
            }
            None => return Err(Error::new(Code::Internal, "fetch timed out")),
        }
    }
    let (head, branch, status, status_more, revision) = observe(&g, q.heads_only)?;
    let mut refs = vec![];
    for r in &q.refs {
        refs.push((r.clone(), g.commit(r)?));
    }
    let mut ranges = vec![];
    for (from, to) in &q.ranges {
        ranges.push(g.range(from, to)?);
    }
    let observed_status = (!q.heads_only).then_some((status.as_slice(), status_more));
    let mut reads = vec![];
    for r in &q.reads {
        let (observed, answer) = g.answer(r, &head, observed_status)?;
        reads.push(GitReadFact {
            read: r.clone(),
            observed,
            answer,
        });
    }
    let mut facts = GitFacts {
        revision,
        head,
        branch,
        dirty: !status.is_empty(),
        refs,
        ranges,
        reads,
    };
    bound_facts_to_wire_budget(&mut facts)?;
    Ok(facts)
}

/// Parses `LC_ALL=C git diff --shortstat` summary lines (`N file(s) changed[, X insertion(s)(+)][, Y deletion(s)(-)]`).
pub(crate) fn parse_shortstat(line: &str) -> Option<(u32, u64, u64)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut files = None;
    let mut added = 0u64;
    let mut removed = 0u64;
    for part in trimmed.split(',') {
        let part = part.trim();
        let Some(num_str) = part.split_whitespace().next() else {
            continue;
        };
        if part.contains("file changed") || part.contains("files changed") {
            files = num_str.parse::<u32>().ok();
        } else if part.contains("insertion") {
            added = num_str.parse::<u64>().unwrap_or(0);
        } else if part.contains("deletion") {
            removed = num_str.parse::<u64>().unwrap_or(0);
        }
    }
    files.map(|f| (f, added, removed))
}

/// Parses `git diff -M --raw --numstat -z` output into typed per-file summaries.
/// When `cut` is true, discards any incomplete trailing token past the final NUL byte and appends
/// any parsed `--raw` entries whose `--numstat` entries were truncated away.
fn parse_raw_numstat(bytes: &[u8], cut: bool) -> Vec<GitDiffFileSummary> {
    let usable = if cut {
        match bytes.iter().rposition(|b| *b == 0) {
            Some(last_nul) => &bytes[..=last_nul],
            None => &[],
        }
    } else {
        bytes
    };
    let trimmed = usable.strip_suffix(&[0]).unwrap_or(usable);
    let tokens: Vec<&[u8]> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split(|b| *b == 0).collect()
    };
    let mut status_by_path: std::collections::HashMap<String, (GitFileChangeKind, Option<String>)> =
        std::collections::HashMap::new();
    let mut raw_order: Vec<(String, GitFileChangeKind, Option<String>)> = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.is_empty() {
            i += 1;
            continue;
        }
        if !tok.starts_with(b":") {
            break;
        }
        let code = tok.rsplit(|b| *b == b' ').next().unwrap_or_default();
        if code.starts_with(b"R") || code.starts_with(b"C") {
            if i + 2 >= tokens.len() {
                i = tokens.len();
                break;
            }
            let old = String::from_utf8_lossy(tokens[i + 1]).into_owned();
            let new = String::from_utf8_lossy(tokens[i + 2]).into_owned();
            let (kind, old_path) = if code.starts_with(b"R") {
                (GitFileChangeKind::Renamed, Some(old))
            } else {
                (GitFileChangeKind::Added, None)
            };
            status_by_path.insert(new.clone(), (kind, old_path.clone()));
            raw_order.push((new, kind, old_path));
            i += 3;
        } else {
            if i + 1 >= tokens.len() {
                i = tokens.len();
                break;
            }
            let path = String::from_utf8_lossy(tokens[i + 1]).into_owned();
            let kind = match code.first().copied() {
                Some(b'A') => GitFileChangeKind::Added,
                Some(b'D') => GitFileChangeKind::Deleted,
                _ => GitFileChangeKind::Modified,
            };
            status_by_path.insert(path.clone(), (kind, None));
            raw_order.push((path, kind, None));
            i += 2;
        }
    }

    let mut out = Vec::new();
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.is_empty() {
            i += 1;
            continue;
        }
        let mut parts = tok.splitn(3, |b| *b == b'\t');
        let (Some(add_b), Some(del_b), Some(rest_b)) = (parts.next(), parts.next(), parts.next())
        else {
            i += 1;
            continue;
        };
        let binary = add_b == b"-" && del_b == b"-";
        let added = if binary {
            0
        } else {
            std::str::from_utf8(add_b)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        };
        let removed = if binary {
            0
        } else {
            std::str::from_utf8(del_b)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        };
        let (path, numstat_old) = if rest_b.is_empty() {
            if i + 2 >= tokens.len() {
                break;
            }
            let old = String::from_utf8_lossy(tokens[i + 1]).into_owned();
            let new = String::from_utf8_lossy(tokens[i + 2]).into_owned();
            i += 3;
            (new, Some(old))
        } else {
            i += 1;
            (String::from_utf8_lossy(rest_b).into_owned(), None)
        };
        let (status, old_path) = status_by_path
            .remove(&path)
            .unwrap_or((GitFileChangeKind::Modified, numstat_old));
        out.push(GitDiffFileSummary {
            path,
            old_path,
            status,
            added,
            removed,
            binary,
        });
    }

    // If `--raw --numstat` output was truncated before or mid-way through the numstat section,
    // keep any remaining parsed `--raw` entries with zeroed line counts rather than dropping them.
    for (path, status, old_path) in raw_order {
        if status_by_path.remove(&path).is_some() {
            out.push(GitDiffFileSummary {
                path,
                old_path,
                status,
                added: 0,
                removed: 0,
                binary: false,
            });
        }
    }
    out
}

fn shrinkable_weight(answer: &GitAnswer) -> usize {
    match answer {
        GitAnswer::Diff { patch, .. } | GitAnswer::FileDiff { patch, .. } if !patch.is_empty() => {
            patch.len()
        }
        GitAnswer::Diff { stat, .. } if !stat.is_empty() => stat.len(),
        GitAnswer::Commit {
            commit,
            stat,
            patch,
            ..
        } => {
            if !patch.is_empty() {
                patch.len()
            } else if !stat.is_empty() {
                stat.len()
            } else {
                commit.body.as_ref().map_or(0, String::len)
            }
        }
        GitAnswer::DiffSummary { files, .. } if !files.is_empty() => files
            .iter()
            .map(|f| {
                DIFF_SUMMARY_ENTRY_JSON_OVERHEAD
                    + f.path.len()
                    + f.old_path.as_ref().map_or(0, String::len)
            })
            .sum(),
        GitAnswer::Log { commits, .. } if !commits.is_empty() => commits
            .iter()
            .map(|c| {
                LOG_COMMIT_JSON_OVERHEAD
                    + c.sha.len()
                    + c.subject.len()
                    + c.author.len()
                    + c.body.as_ref().map_or(0, String::len)
            })
            .sum(),
        GitAnswer::ChangedPaths { paths, .. } if !paths.is_empty() => paths
            .iter()
            .map(|p| p.len() + CHANGED_PATH_JSON_OVERHEAD)
            .sum(),
        GitAnswer::Blob { bytes, .. } if !bytes.is_empty() => {
            bytes.len() * BLOB_HEX_ENCODING_FACTOR
        }
        GitAnswer::Status { entries, .. } if !entries.is_empty() => entries
            .iter()
            .map(|e| e.path.as_str().len() + STATUS_ENTRY_JSON_OVERHEAD)
            .sum(),
        GitAnswer::BranchUnpushed {
            commits,
            changed_files,
            ..
        } if !commits.is_empty() || !changed_files.is_empty() => {
            commits
                .iter()
                .map(|c| LOG_COMMIT_JSON_OVERHEAD + c.sha.len() + c.subject.len() + c.author.len())
                .sum::<usize>()
                + changed_files
                    .iter()
                    .map(|p| p.len() + CHANGED_PATH_JSON_OVERHEAD)
                    .sum::<usize>()
        }
        _ => 0,
    }
}

fn shrink_answer(answer: &mut GitAnswer) -> bool {
    match answer {
        GitAnswer::Diff {
            stat,
            patch,
            truncated,
        } => {
            if !patch.is_empty() {
                let target = patch.len() / 2;
                let (next, _) = cut(std::mem::take(patch), target, true);
                *patch = next;
                *truncated = true;
                return true;
            }
            if !stat.is_empty() {
                let target = stat.len() / 2;
                let (next, _) = cut(std::mem::take(stat), target, true);
                *stat = next;
                *truncated = true;
                return true;
            }
            false
        }
        GitAnswer::FileDiff {
            patch, truncated, ..
        } => {
            if patch.is_empty() {
                return false;
            }
            let target = patch.len() / 2;
            let (next, _) = cut(std::mem::take(patch), target, true);
            *patch = next;
            *truncated = true;
            true
        }
        GitAnswer::Commit {
            commit,
            stat,
            patch,
            truncated,
        } => {
            if !patch.is_empty() {
                let target = patch.len() / 2;
                let (next, _) = cut(std::mem::take(patch), target, true);
                *patch = next;
                *truncated = true;
                return true;
            }
            if !stat.is_empty() {
                let target = stat.len() / 2;
                let (next, _) = cut(std::mem::take(stat), target, true);
                *stat = next;
                *truncated = true;
                return true;
            }
            if let Some(body) = commit.body.take()
                && !body.is_empty()
            {
                let target = body.len() / 2;
                let (next, _) = cut(body, target, true);
                if !next.is_empty() {
                    commit.body = Some(next);
                }
                *truncated = true;
                return true;
            }
            false
        }
        GitAnswer::DiffSummary {
            files,
            omitted_files,
            truncated,
            ..
        } => {
            if files.is_empty() {
                return false;
            }
            let keep = files.len() / 2;
            let dropped = files.len() - keep;
            files.truncate(keep);
            *omitted_files = omitted_files.saturating_add(dropped as u32);
            *truncated = true;
            true
        }
        GitAnswer::Log {
            commits, truncated, ..
        } => {
            if commits.is_empty() {
                return false;
            }
            commits.truncate(commits.len() / 2);
            *truncated = true;
            true
        }
        GitAnswer::ChangedPaths { paths, truncated } => {
            if paths.is_empty() {
                return false;
            }
            paths.truncate(paths.len() / 2);
            *truncated = true;
            true
        }
        GitAnswer::Blob {
            bytes, truncated, ..
        } => {
            if bytes.is_empty() {
                return false;
            }
            bytes.truncate(bytes.len() / 2);
            *truncated = true;
            true
        }
        GitAnswer::Status {
            entries,
            truncated,
            total,
        } => {
            if entries.is_empty() {
                return false;
            }
            // Preserve the exact pre-shrink entry count unless git stdout itself already hit OUT_CAP.
            if total.is_none() && !*truncated {
                *total = Some(u32::try_from(entries.len()).unwrap_or(u32::MAX));
            }
            entries.truncate(entries.len() / 2);
            *truncated = true;
            true
        }
        GitAnswer::BranchUnpushed {
            commits,
            changed_files,
            ..
        } => {
            if commits.len() > 1 {
                commits.truncate(commits.len() / 2);
                return true;
            }
            if !changed_files.is_empty() {
                changed_files.truncate(changed_files.len() / 2);
                return true;
            }
            false
        }
        _ => false,
    }
}

/// Guarantees that the serialized `GitFacts` response fits inside [`GIT_FACTS_WIRE_BUDGET`]
/// (derived from [`MAX_FRAME`]) so the Node never triggers a wire-level `Exhausted` failure.
fn bound_facts_to_wire_budget(facts: &mut GitFacts) -> ApiResult<()> {
    let mut trimmed = false;
    loop {
        let len = serde_json::to_vec(facts)
            .map(|v| v.len())
            .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
        if len <= GIT_FACTS_WIRE_BUDGET {
            break;
        }
        let best = facts
            .reads
            .iter()
            .enumerate()
            .map(|(idx, r)| (idx, shrinkable_weight(&r.answer)))
            .filter(|(_, w)| *w > 0)
            .max_by_key(|(_, w)| *w)
            .map(|(idx, _)| idx);
        let Some(idx) = best else {
            break;
        };
        if !shrink_answer(&mut facts.reads[idx].answer) {
            break;
        }
        trimmed = true;
    }
    if trimmed {
        metrics::counter!("steve_node_git_wire_truncations_total").increment(1);
    }
    Ok(())
}

/// HEAD, the branch, the working tree's status, whether status stdout hit [`OUT_CAP`],
/// and the revision they make (what a decision made on them checks again).
fn observe(
    g: &Git,
    heads_only: bool,
) -> ApiResult<(String, Option<String>, Vec<u8>, bool, Revision)> {
    let head = g
        .commit("HEAD")?
        .ok_or_else(|| invalid("not a git checkout with a commit"))?;
    let branch = g
        .may(&["symbolic-ref", "--short", "-q", "HEAD"])?
        .filter(|b| !b.is_empty());
    // a preview reads no working tree: no untracked-file scan for it
    let (status, status_more) = match heads_only {
        true => (vec![], false),
        false => g.out(
            &["status", "--porcelain", "-z", "--ignore-submodules=all"],
            OUT_CAP,
        )?,
    };
    let mut h = sha2::Sha256::new();
    h.update(head.as_bytes());
    h.update([0]);
    h.update(branch.as_deref().unwrap_or_default().as_bytes());
    h.update([0]);
    h.update(&status);
    let kind = if heads_only { "h" } else { "g" };
    let revision = Revision::new(format!("{kind}{}", &hex::encode(h.finalize())[..32]))
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
    Ok((head, branch, status, status_more, revision))
}

/// The facts of the checkout at `dir` with nothing asked beyond them (what an apply checks).
pub(crate) fn now(c: &Commands, dir: &Path) -> ApiResult<GitFacts> {
    let (head, branch, status, _, revision) = observe(&Git { c, dir }, false)?;
    Ok(GitFacts {
        revision,
        head,
        branch,
        dirty: !status.is_empty(),
        refs: vec![],
        ranges: vec![],
        reads: vec![],
    })
}

/// How long a rebase may take (its hooks included).
const REBASE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// Rebases the branch checked out at `dir` onto `onto`, if the checkout is still at `expected`
/// and `expected_head` (`stale` otherwise). Uncommitted changes to tracked files are `busy`; a
/// conflict is backed out and is `conflict` with the paths, one per line; `onto` already under
/// HEAD changes nothing. The facts after it.
pub(crate) fn rebase(
    c: &Commands,
    dir: &Path,
    onto: &str,
    expected: &Revision,
    expected_head: &str,
) -> ApiResult<GitFacts> {
    let g = Git { c, dir };
    let before = now(c, dir)?;
    if before.revision != *expected || before.head != expected_head {
        return Err(Error::new(Code::Stale, "changed since"));
    }
    let onto = g.must(onto)?;
    let (tracked_bytes, tracked_more) = g.out(
        &[
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--ignore-submodules=all",
        ],
        OUT_CAP,
    )?;
    let tracked = text(&tracked_bytes);
    if !tracked.is_empty() || tracked_more {
        let lines: Vec<&str> = tracked.lines().take(10).collect();
        // Uncommitted tracked changes need user or agent cleanup; retrying rebase blindly will not clear them.
        return Err(Error::new(Code::Busy, lines.join("\n")).retry(Retry::Never));
    }
    if g.test(&["merge-base", "--is-ancestor", &onto, "HEAD"])? {
        return Ok(before);
    }
    let base_before = before.branch.as_deref().and_then(|br| {
        let key = format!(
            "branch.{br}.{}",
            crate::workspace::BRANCH_BASE_CONFIG_SUFFIX
        );
        g.may(&["config", "--local", "--get", &key])
            .ok()
            .flatten()
            .and_then(|v| g.commit(&v).ok().flatten())
            .map(|orig_sha| (br, orig_sha))
    });
    let shadow = crate::workspace::AuditedShadowGitDir::build_for_repo_with_options(
        dir,
        c.host_git_homes(),
        c.user_home(),
        crate::workspace::ShadowBuildOptions {
            include_user_identity: true,
            ..Default::default()
        },
    )?;
    let writable = vec![
        shadow.work_tree.clone(),
        shadow.real_gitdir.clone(),
        shadow.common_dir.clone(),
    ];
    let r = c.write_audited_on_shadow(
        dir,
        &shadow,
        writable.clone(),
        &["rebase", &onto],
        &[],
        OUT_CAP,
        REBASE_DEADLINE,
    )?;
    if r.code == Some(0) {
        crate::workspace::sync_regular_file_atomic(
            &shadow.shadow_dir.join("HEAD"),
            &shadow.real_gitdir.join("HEAD"),
        )
        .map_err(|e| Error::new(Code::Internal, e))?;
        // Note: `AuditedShadowGitDir` links existing `sharedindex.<hash>` files read-only without
        // enabling `core.splitIndex` and syncs back only `HEAD`, `index`, and `packed-refs`.
        let shadow_index = shadow.shadow_dir.join("index");
        if let Ok(m) = std::fs::symlink_metadata(&shadow_index)
            && !m.file_type().is_symlink()
            && m.is_file()
        {
            crate::workspace::sync_regular_file_atomic(
                &shadow_index,
                &shadow.real_gitdir.join("index"),
            )
            .map_err(|e| Error::new(Code::Internal, e))?;
        }
        crate::workspace::sync_shadow_packed_refs(&shadow)
            .map_err(|e| Error::new(Code::Internal, e))?;
        let after = now(c, dir)?;
        if let Some((branch_name, orig_sha)) = base_before
            && orig_sha == before.head
            && after.head != before.head
            && let Err(err) = c.set_branch_base_config(dir, branch_name, &after.head)
        {
            tracing::warn!(error = %err, "failed to advance branch cut-off base on fast-forward rebase");
        }
        return Ok(after);
    }
    let files = c
        .write_audited_on_shadow(
            dir,
            &shadow,
            writable.clone(),
            &["diff", "--name-only", "--diff-filter=U"],
            &[],
            OUT_CAP,
            READ_DEADLINE,
        )
        .map(|r| text(&r.stdout))
        .unwrap_or_default();
    let abort = c.write_audited_on_shadow(
        dir,
        &shadow,
        writable,
        &["rebase", "--abort"],
        &[],
        OUT_CAP,
        READ_DEADLINE,
    )?;
    let _ = crate::workspace::sync_shadow_packed_refs(&shadow);
    if abort.code != Some(0)
        && (shadow.dir().join("rebase-merge").exists()
            || shadow.dir().join("rebase-apply").exists())
    {
        return Err(Error::new(
            Code::Internal,
            format!("the rebase could not be backed out: {}", abort.stderr),
        ));
    }
    Err(match (r.code, files.is_empty()) {
        (None, _) => Error::new(Code::Internal, "the rebase timed out and was backed out"),
        (_, false) => Error::new(Code::Conflict, files),
        (_, true) => invalid(r.stderr),
    })
}

// ── the push ──

/// How long one read may take.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// What one read may print.
const READ_CAP: usize = 4 << 20;
/// How long a push may take by default ([`crate::LocalNode::set_push_timeout`]). git also gives
/// up by itself on a stalled transfer (`http.lowSpeed*`).
pub(crate) const PUSH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// What a push's output keeps.
const PUSH_OUTPUT: usize = 16 * 1024;
/// What of git's complaint goes into an error.
const ERROR_CHARS: usize = 300;

/// Stable git push refusal detail strings (defined in `steve-node-api`).
pub use steve_node_api::{
    GIT_BRANCH_MOVED as BRANCH_MOVED, GIT_HOST_FORBIDDEN as HOST_FORBIDDEN,
    GIT_NO_BRANCH as NO_BRANCH, GIT_WRONG_REMOTE as WRONG_REMOTE,
};

/// The process environment git must not take from the Node (or the Hub it runs in).
const UNSET: [&str; 14] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_NAMESPACE",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_PROXY_COMMAND",
];

/// The push command: its URL, refspec and lease come in as variables, never as text of it.
const PUSH_SH: &str = "exec git -c core.hooksPath=/dev/null push --quiet --no-verify \
                       ${STEVE_PUSH_LEASE:+\"--force-with-lease=$STEVE_PUSH_LEASE\"} \
                       -- \"$STEVE_PUSH_URL\" \"$STEVE_PUSH_REFSPEC\"";

/// `git -C dir` with the system and global config off and no prompts.
fn git(dir: &Path) -> std::process::Command {
    let mut c = std::process::Command::new("git");
    for k in UNSET {
        c.env_remove(k);
    }
    for k in [
        "STEVE_UPGRADE_CONTROL_TOKEN",
        "STEVE_SUPERVISOR_PID",
        "STEVE_UPGRADE_ID",
    ] {
        c.env_remove(k);
    }
    c.arg("-C")
        .arg(dir)
        // reads take no lock and run no repository-configured monitor
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    c
}

struct Out {
    code: Option<i32>,
    stderr: Vec<u8>,
}

impl Out {
    fn complaint(&self) -> String {
        String::from_utf8_lossy(&self.stderr)
            .trim()
            .chars()
            .take(ERROR_CHARS)
            .collect()
    }
}

/// Runs a git read in `dir`, bounded; its group is killed before reaping.
fn read(dir: &Path, args: &[&str]) -> ApiResult<Out> {
    let mut c = git(dir);
    c.args(args);
    let out = steve_runtime::process::run_bounded(
        &mut c,
        "git",
        steve_runtime::process::BoundedOptions {
            max_output_bytes: READ_CAP,
            kill_group_after_exit: true,
            ..steve_runtime::process::BoundedOptions::capture("node_git_read", READ_TIMEOUT)
        },
    )
    .map_err(|err| match err {
        steve_runtime::process::CommandError::TimedOut { .. }
        | steve_runtime::process::CommandError::PipeDrainTimedOut { .. } => {
            Error::new(Code::Stale, "git took too long")
        }
        steve_runtime::process::CommandError::OutputLimitExceeded { .. } => {
            // Output exceeds fixed READ_CAP; repeating the same git read on the same state fails identically.
            Error::new(Code::Exhausted, "git printed too much").retry(Retry::Never)
        }
        other => Error::new(Code::Internal, format!("git: {other}")),
    })?;
    Ok(Out {
        code: out.status.code(),
        stderr: out.stderr,
    })
}

/// Branch names a push takes: `steve/st-12` and the like (as the Hub's own push did).
pub(crate) fn branch_ok(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 200
        && !b.starts_with('-')
        && !b.starts_with('/')
        && !b.ends_with('/')
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("//")
        && b.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
}

fn remote_ok(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= 64
        && !r.starts_with('-')
        && r.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn sha_ok(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The test guard's flag, as the Hub reads it: on only for `1`.
fn forbid_real_hosts() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("STEVE_FORBID_REAL_HOSTS")
            .ok()
            .is_some_and(|v| v.trim() == "1")
    })
}

/// Whether a push may go to `url`: a local path or `file:` URI always; any other URL only on a
/// loopback host while `forbid` (the test guard) is on.
pub(crate) fn target_allowed(forbid: bool, url: &str) -> bool {
    if !forbid
        || url.starts_with('/')
        || url
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:/"))
    {
        return true;
    }
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map_or(host, |(h, _)| h)
    };
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// A push, checked: where it goes, what it pushes, and from which objects.
pub(crate) struct PushPlan {
    pub url: String,
    pub branch: String,
    /// The branch at `url` it goes to.
    pub to: String,
    pub sha: String,
    pub lease: Option<String>,
    pub objects: PathBuf,
    /// The header's name, when it carries a credential.
    pub header: Option<String>,
}

/// What a push's fields must be, before anything is read.
pub(crate) fn check_push_shape(a: &GitAction) -> ApiResult<()> {
    let GitAction::Push {
        remote,
        branch,
        expected_remote,
        url,
        origin_must_be,
        expected_local,
        auth,
        remote_branch,
    } = a
    else {
        return Err(Error::new(
            Code::Unsupported,
            "this node applies no merge yet",
        ));
    };
    if !branch_ok(branch) || remote_branch.as_deref().is_some_and(|b| !branch_ok(b)) {
        return Err(invalid("not a branch Steve pushes"));
    }
    if !remote_ok(remote) {
        return Err(invalid("not a remote name"));
    }
    if !sha_ok(expected_local) || expected_remote.as_deref().is_some_and(|s| !sha_ok(s)) {
        return Err(invalid("not a commit id"));
    }
    if url.is_empty()
        || url.len() > 2048
        || url.starts_with('-')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
        || !(url.starts_with('/') || url.contains("://"))
    {
        return Err(invalid("not a push URL"));
    }
    if origin_must_be
        .as_deref()
        .is_some_and(|o| github_repo(&format!("https://github.com/{o}")).is_none())
    {
        return Err(invalid("not owner/name"));
    }
    if let Some(a) = auth {
        let SecretDelivery::Header { name } = &a.how else {
            return Err(invalid("a push credential goes as a header"));
        };
        if a.id.is_empty()
            || a.id.len() > 256
            || name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(invalid("a bad push header"));
        }
    }
    if !target_allowed(forbid_real_hosts(), url) {
        return Err(Error::new(Code::Forbidden, HOST_FORBIDDEN));
    }
    Ok(())
}

/// The push's preconditions in `dir`, now: the remote, the branch, HEAD and the revision, read
/// through the workspace's pipe as [`facts`] reads them. The revision is compared the way the Hub
/// read it: heads only (`h…`, [`GitQuery::heads_only`]) or with the working tree.
pub(crate) fn check_push(c: &Commands, dir: &Path, apply: &GitApply) -> ApiResult<PushPlan> {
    check_push_shape(&apply.action)?;
    let GitAction::Push {
        remote,
        branch,
        expected_remote,
        url,
        origin_must_be,
        expected_local,
        auth,
        remote_branch,
    } = &apply.action
    else {
        unreachable!("checked above");
    };
    let g = Git { c, dir };
    if let Some(want) = origin_must_be {
        let at = g.may(&["config", "--get", &format!("remote.{remote}.url")])?;
        if at.as_deref().and_then(github_repo) != Some(want.to_lowercase()) {
            return Err(Error::new(Code::Forbidden, WRONG_REMOTE));
        }
    }
    match g.commit(&format!("refs/heads/{branch}"))? {
        None => return Err(Error::new(Code::Stale, NO_BRANCH)),
        Some(sha) if sha != *expected_local => {
            return Err(Error::new(Code::Stale, BRANCH_MOVED));
        }
        Some(_) => {}
    }
    let heads_only = apply.expected.as_str().starts_with('h');
    let (head, _, _, _, revision) = observe(&g, heads_only)?;
    if revision != apply.expected || head != apply.expected_head {
        return Err(Error::new(Code::Stale, "changed since"));
    }
    let homes = c.host_git_homes();
    let roots = c.inner.roots();
    let repo_root = crate::workspace::discover_git_root_within(dir, Some(&roots), Some(homes))?
        .ok_or_else(|| invalid("not a git repository"))?;
    let (_, _, common) =
        crate::workspace::resolve_audited_repo_dirs(&repo_root, homes, c.user_home())?;
    let to = remote_branch.clone().unwrap_or_else(|| branch.clone());
    Ok(PushPlan {
        url: url.clone(),
        branch: branch.clone(),
        to: to.clone(),
        sha: expected_local.clone(),
        lease: expected_remote
            .as_ref()
            .map(|s| format!("refs/heads/{to}:{s}")),
        objects: common.join("objects"),
        header: auth.as_ref().map(|a| match &a.how {
            SecretDelivery::Header { name } => name.clone(),
            _ => unreachable!("checked above"),
        }),
    })
}

/// `<home>/push`.
fn root(home: &Path) -> PathBuf {
    home.join("push")
}

/// Removes the bare repositories a crash left (at open: nothing runs yet).
pub(crate) fn cleanup(home: &Path) {
    let r = root(home);
    if r.exists()
        && let Err(e) = std::fs::remove_dir_all(&r)
    {
        tracing::warn!("node: could not remove leftover push repositories: {e}");
    }
}

/// The throwaway repository of one push; removed on drop.
pub(crate) struct Bare(PathBuf);

impl Drop for Bare {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("node: could not remove a push repository: {e}");
        }
    }
}

/// A bare repository for `op` that has the plan's branch at its commit, from the workspace's
/// objects.
pub(crate) fn bare(home: &Path, op: &OperationId, plan: &PushPlan) -> Result<Bare, String> {
    let name = hex::encode(sha2::Sha256::digest(op.as_str().as_bytes()));
    let dir = root(home).join(&name[..24]);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let b = Bare(dir);
    let run = |args: &[&str]| -> Result<(), String> {
        let o = read(&b.0, args).map_err(|e| e.safe_detail)?;
        if o.code != Some(0) {
            let cmd = if args.first().copied() == Some("-c") {
                args.get(2).copied().unwrap_or("init")
            } else {
                args.first().copied().unwrap_or("git")
            };
            return Err(format!("git {cmd}: {}", o.complaint()));
        }
        Ok(())
    };
    run(&[
        "-c",
        "core.hooksPath=/dev/null",
        "init",
        "--bare",
        "--quiet",
        "--template=",
    ])?;
    std::fs::write(
        b.0.join("objects/info/alternates"),
        format!("{}\n", plan.objects.display()),
    )
    .map_err(|e| e.to_string())?;
    run(&[
        "update-ref",
        &format!("refs/heads/{}", plan.branch),
        &plan.sha,
    ])?;
    Ok(b)
}

/// The command that pushes `plan` from `bare`: environment only, the header's value a secret.
pub(crate) fn push_run(
    bare: &Bare,
    plan: &PushPlan,
    header: Option<Zeroizing<Vec<u8>>>,
    deadline: i64,
) -> crate::exec::Run {
    let mut env: Vec<(String, String)> = vec![
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("STEVE_PUSH_URL".into(), plan.url.clone()),
        (
            "STEVE_PUSH_REFSPEC".into(),
            format!("refs/heads/{}:refs/heads/{}", plan.branch, plan.to),
        ),
    ];
    if let Some(l) = &plan.lease {
        env.push(("STEVE_PUSH_LEASE".into(), l.clone()));
    }
    // a transfer slower than 1 byte/s for 60 s is given up by git itself
    let mut config: Vec<(String, String)> = vec![
        ("http.lowSpeedLimit".into(), "1".into()),
        ("http.lowSpeedTime".into(), "60".into()),
    ];
    let mut secret_env = vec![];
    if let Some(h) = header {
        let at = config.len();
        config.push((format!("http.{}.extraheader", plan.url), String::new()));
        secret_env.push((format!("GIT_CONFIG_VALUE_{at}"), h));
    }
    env.push(("GIT_CONFIG_COUNT".into(), config.len().to_string()));
    for (i, (k, v)) in config.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}"), k));
        if !secret_env
            .iter()
            .any(|(n, _)| *n == format!("GIT_CONFIG_VALUE_{i}"))
        {
            env.push((format!("GIT_CONFIG_VALUE_{i}"), v));
        }
    }
    let unset = UNSET
        .iter()
        .filter(|k| **k != "GIT_CONFIG_COUNT")
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    crate::exec::Run {
        dir: bare.0.clone(),
        command: format!("unset {unset}; {PUSH_SH}"),
        env,
        deadline,
        cap: PUSH_OUTPUT,
        secret_env,
        stdin: None,
        confined: false,
        readonly: false,
        env_mode: steve_node_api::ExecEnvMode::Inherit,
        readable: vec![],
    }
}

/// git's complaint about a push, cut, as an error's detail.
pub(crate) fn complaint(stderr: &str) -> String {
    stderr.trim().chars().take(ERROR_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_git_auth_errors_do_not_forward_helper_or_remote_output() {
        for stderr in [
            "fatal: could not read Username for 'https://fixture.invalid': terminal prompts disabled",
            "git-credential-osxkeychain: User interaction is not allowed. private-fixture",
            "fixture@fixture.invalid: Permission denied (publickey).",
        ] {
            let error = authentication_error(stderr).unwrap();
            assert_eq!(error.code, Code::Forbidden);
            assert!(error.safe_detail.contains("non-interactive"));
            assert!(!error.safe_detail.contains("fixture"));
        }
        assert!(authentication_error("Could not resolve host: fixture.invalid").is_none());
        assert!(authentication_error("permission denied while opening .git/config").is_none());
    }

    #[test]
    fn a_revision_is_never_an_option() {
        assert!(rev("main").is_ok());
        assert!(rev("steve/st-1").is_ok());
        for bad in ["", "-n", "--output=/tmp/x", "a b", "a\0b"] {
            assert_eq!(rev(bad).unwrap_err().code, Code::Invalid, "{bad:?}");
        }
    }

    #[test]
    fn a_remote_url_never_carries_a_credential() {
        assert_eq!(
            no_credentials("https://x:tok@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(no_credentials("ssh://git@host:22/o/r"), "ssh://host:22/o/r");
        assert_eq!(
            no_credentials("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
        assert_eq!(no_credentials("/tmp/origin.git"), "/tmp/origin.git");
    }

    #[test]
    fn porcelain_entries_skip_a_rename_source_and_a_trailing_slash() {
        let e = porcelain(b" M a.rs\0R  new.rs\0old.rs\0?? dir/\0");
        let got: Vec<(&str, &str)> = e
            .iter()
            .map(|e| (e.code.as_str(), e.path.as_str()))
            .collect();
        assert_eq!(got, [(" M", "a.rs"), ("R ", "new.rs"), ("??", "dir")]);
    }

    #[test]
    fn remote_tags_take_the_peeled_commit() {
        let t = remote_tags("a1\trefs/tags/v1\nb2\trefs/tags/v2\nc3\trefs/tags/v2^{}\n");
        assert_eq!(t, [("v1".into(), "a1".into()), ("v2".into(), "c3".into())]);
    }

    #[test]
    fn a_patch_is_cut_at_a_character() {
        let (s, more) = cut("ab中".into(), 3, false);
        assert_eq!((s.as_str(), more), ("ab", true));
        assert_eq!(cut("abc".into(), 3, false), ("abc".into(), false));
        assert_eq!(cut("abc".into(), 3, true), ("abc".into(), true));
    }

    #[test]
    fn the_guard_allows_local_and_loopback_targets_only() {
        for u in [
            "/tmp/remotes/o/r.git",
            "file:///tmp/r.git",
            "http://127.0.0.1:9/o/r.git",
            "http://localhost/o/r.git",
            "https://x@[::1]:8/o/r.git",
        ] {
            assert!(target_allowed(true, u), "{u}");
        }
        for u in [
            "https://github.com/o/r.git",
            "https://127.0.0.1.evil.com/o/r.git",
            "https://localhost@github.com/o/r.git",
            "github.com:o/r",
        ] {
            assert!(!target_allowed(true, u), "{u}");
            assert!(target_allowed(false, u), "{u}");
        }
    }

    #[test]
    fn names_a_push_takes() {
        for b in ["steve/st-12", "main", "fix_1.2"] {
            assert!(branch_ok(b), "{b}");
        }
        for b in [
            "", "-x", "a..b", "a b", "a:b", "+main", "a/", "/a", "x.lock", "a~1",
        ] {
            assert!(!branch_ok(b), "{b}");
        }
    }

    fn test_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn test_commands(tmp: &Path) -> (crate::LocalNode, Commands) {
        let cfg = crate::NodeConfig {
            ceiling: crate::PolicyCeiling::unlimited(),
            node: NodeId::new("n1").unwrap(),
            home: tmp.join("node-home"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: Default::default(),
                node: "node".into(),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: tmp.join("steve"),
                codex_home: tmp.join("codex"),
                user_home: tmp.to_path_buf(),
                version: "0.0.0".into(),
            },
            roots: vec![],
            capacity: Capacity {
                sessions: Capacity::SESSIONS_DEFAULT,
                jobs: 0,
                execs: 4,
            },
            storage: crate::Storage::default(),
        };
        let node = crate::LocalNode::open(cfg).unwrap();
        let commands = Commands {
            inner: node.0.clone(),
            op: OperationId::new("op_git_unit").unwrap(),
        };
        (node, commands)
    }

    #[test]
    fn status_wire_shrink_sets_truncated_and_preserves_exact_total() {
        let entries: Vec<StatusEntry> = (0..5_000)
            .map(|i| StatusEntry {
                path: RelPath::new(format!("dir/sub_{i:04}_with_a_long_filename_payload.rs"))
                    .unwrap(),
                code: " M".into(),
            })
            .collect();
        let mut facts = GitFacts {
            revision: Revision::new("g1").unwrap(),
            head: "a".repeat(40),
            branch: Some("main".into()),
            dirty: true,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitReadFact {
                read: GitRead::Status,
                observed: "a".repeat(40),
                answer: GitAnswer::Status {
                    entries: entries.clone(),
                    truncated: false,
                    total: None,
                },
            }],
        };
        bound_facts_to_wire_budget(&mut facts).unwrap();
        let wire_len = serde_json::to_vec(&facts).unwrap().len();
        assert!(
            wire_len <= GIT_FACTS_WIRE_BUDGET,
            "shrunk wire len {wire_len} exceeded budget {GIT_FACTS_WIRE_BUDGET}"
        );
        match &facts.reads[0].answer {
            GitAnswer::Status {
                entries: shrunk,
                truncated,
                total,
            } => {
                assert!(shrunk.len() < 5_000);
                assert!(*truncated);
                assert_eq!(*total, Some(5_000));
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // If git stdout itself hit OUT_CAP (`truncated: true, total: None`), wire shrinking must
        // keep `total == None` instead of promoting the partial entry count to an exact total.
        let mut partial_facts = GitFacts {
            revision: Revision::new("g2").unwrap(),
            head: "a".repeat(40),
            branch: Some("main".into()),
            dirty: true,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitReadFact {
                read: GitRead::Status,
                observed: "a".repeat(40),
                answer: GitAnswer::Status {
                    entries,
                    truncated: true,
                    total: None,
                },
            }],
        };
        bound_facts_to_wire_budget(&mut partial_facts).unwrap();
        match &partial_facts.reads[0].answer {
            GitAnswer::Status {
                truncated, total, ..
            } => {
                assert!(*truncated);
                assert_eq!(*total, None);
            }
            other => panic!("unexpected answer: {other:?}"),
        }
    }

    #[test]
    fn parse_shortstat_and_partial_raw_numstat_handle_truncation_cleanly() {
        assert_eq!(parse_shortstat(""), None);
        assert_eq!(
            parse_shortstat(" 1 file changed, 3 insertions(+)"),
            Some((1, 3, 0))
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 2 deletions(-)"),
            Some((1, 0, 2))
        );
        assert_eq!(
            parse_shortstat(" 20 files changed, 140 insertions(+), 35 deletions(-)"),
            Some((20, 140, 35))
        );
        assert_eq!(parse_shortstat(" 2 files changed"), Some((2, 0, 0)));

        // Cut mid-way through a `--raw` rename entry (missing destination NUL terminator):
        let mid_raw =
            b":100644 100644 111 222 M\0ok.rs\0:100644 100644 333 444 R080\0old.rs\0partial_new";
        let parsed_mid_raw = parse_raw_numstat(mid_raw, true);
        assert_eq!(parsed_mid_raw.len(), 1);
        assert_eq!(parsed_mid_raw[0].path, "ok.rs");

        // Cut mid-way through `--numstat` after `--raw` completed both entries:
        let mid_numstat =
            b":100644 100644 111 222 A\0first.rs\0:100644 100644 333 444 M\0second.rs\0\
            12\t3\tfirst.rs\x005\t2\tsec";
        let parsed_mid_numstat = parse_raw_numstat(mid_numstat, true);
        assert_eq!(parsed_mid_numstat.len(), 2);
        assert_eq!(parsed_mid_numstat[0].path, "first.rs");
        assert_eq!(
            (parsed_mid_numstat[0].added, parsed_mid_numstat[0].removed),
            (12, 3)
        );
        assert_eq!(parsed_mid_numstat[1].path, "second.rs");
        assert_eq!(
            (parsed_mid_numstat[1].added, parsed_mid_numstat[1].removed),
            (0, 0)
        );
    }

    #[test]
    fn answer_diff_summary_with_small_cap_recovers_exact_totals_via_shortstat() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        test_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "base"]);

        test_git(&repo, &["checkout", "-q", "-b", "feat"]);
        for i in 0..20 {
            let body = (0..5)
                .map(|l| format!("file {i:02} line {l}\n"))
                .collect::<String>();
            std::fs::write(
                repo.join(format!("long_file_name_{i:02}_payload.txt")),
                body,
            )
            .unwrap();
        }
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "add 20 files"]);

        let (_node, commands) = test_commands(tmp.path());
        let g = Git {
            c: &commands,
            dir: &repo,
        };
        let range = RevRange {
            from: Some("main".into()),
            to: "feat".into(),
        };

        // 1. Cut inside `--raw` so few or 0 files parse, yet shortstat supplies exact totals.
        let (_, ans_raw_cut) = g.answer_diff_summary_with_cap(&range, 500, 128).unwrap();
        match ans_raw_cut {
            GitAnswer::DiffSummary {
                files,
                total_files,
                omitted_files,
                total_added,
                total_removed,
                truncated,
                merged,
            } => {
                assert!(truncated);
                assert!(!merged);
                assert_eq!(total_files, 20);
                assert_eq!(omitted_files, total_files - files.len() as u32);
                assert_eq!(total_added, 100);
                assert_eq!(total_removed, 0);
                assert!(files.iter().all(|f| f.path.ends_with("_payload.txt")));
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 2. Cut mid-way through `--numstat` after `--raw` finishes: all 20 files keep clean paths
        //    and `--shortstat` supplies exact added/removed totals.
        let (_, ans_numstat_cut) = g.answer_diff_summary_with_cap(&range, 500, 1850).unwrap();
        match ans_numstat_cut {
            GitAnswer::DiffSummary {
                files,
                total_files,
                omitted_files,
                total_added,
                total_removed,
                truncated,
                merged,
            } => {
                assert!(truncated);
                assert!(!merged);
                assert_eq!(files.len(), 20);
                assert_eq!(total_files, 20);
                assert_eq!(omitted_files, 0);
                assert_eq!(total_added, 100);
                assert_eq!(total_removed, 0);
            }
            other => panic!("unexpected answer: {other:?}"),
        }
    }

    #[test]
    fn answer_file_diff_treats_glob_metacharacters_literally() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("app/[id]")).unwrap();
        std::fs::create_dir_all(repo.join("app/i")).unwrap();
        std::fs::create_dir_all(repo.join("glob")).unwrap();

        test_git(&repo, &["init", "-q", "-b", "main"]);
        let old_lines = (1..=10)
            .map(|i| format!("export const line_{i} = {i};\n"))
            .collect::<String>();
        std::fs::write(repo.join("app/[id]/old.tsx"), &old_lines).unwrap();
        std::fs::write(repo.join("app/i/page.tsx"), "decoy_base\n").unwrap();
        std::fs::write(repo.join("glob/a*b?c.txt"), "star_base\n").unwrap();
        std::fs::write(repo.join("glob/axbyc.txt"), "axbyc_base\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "base"]);

        test_git(&repo, &["checkout", "-q", "-b", "feat"]);
        test_git(&repo, &["mv", "app/[id]/old.tsx", "app/[id]/page.tsx"]);
        std::fs::write(
            repo.join("app/[id]/page.tsx"),
            format!("{old_lines}export const extra = 11;\n"),
        )
        .unwrap();
        std::fs::write(repo.join("app/i/page.tsx"), "decoy_i_changed\n").unwrap();
        std::fs::write(repo.join("glob/a*b?c.txt"), "literal_star_changed\n").unwrap();
        std::fs::write(repo.join("glob/axbyc.txt"), "decoy_axbyc_changed\n").unwrap();
        test_git(&repo, &["add", "-A"]);
        test_git(&repo, &["commit", "-q", "-m", "literal metachar changes"]);

        let (_node, commands) = test_commands(tmp.path());
        let g = Git {
            c: &commands,
            dir: &repo,
        };
        let range = RevRange {
            from: Some("main".into()),
            to: "feat".into(),
        };

        // Brackets `[id]` must NOT match `app/i/page.tsx`, and rename must stay `Renamed`.
        let (_, renamed) = g
            .answer_file_diff(
                &range,
                &RelPath::new("app/[id]/page.tsx").unwrap(),
                Some(&RelPath::new("app/[id]/old.tsx").unwrap()),
                u32::MAX,
            )
            .unwrap();
        match renamed {
            GitAnswer::FileDiff {
                found,
                status,
                old_path,
                added,
                removed,
                patch,
                ..
            } => {
                assert!(found);
                assert_eq!(status, GitFileChangeKind::Renamed);
                assert_eq!(old_path.as_deref(), Some("app/[id]/old.tsx"));
                assert_eq!((added, removed), (1, 0));
                assert!(patch.contains("export const extra = 11;"), "{patch}");
                assert!(!patch.contains("decoy_i_changed"), "{patch}");
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // `*` and `?` must NOT match `glob/axbyc.txt`.
        let (_, glob_file) = g
            .answer_file_diff(
                &range,
                &RelPath::new("glob/a*b?c.txt").unwrap(),
                None,
                u32::MAX,
            )
            .unwrap();
        match glob_file {
            GitAnswer::FileDiff {
                found,
                status,
                added,
                removed,
                patch,
                ..
            } => {
                assert!(found);
                assert_eq!(status, GitFileChangeKind::Modified);
                assert_eq!((added, removed), (1, 1));
                assert!(patch.contains("literal_star_changed"), "{patch}");
                assert!(!patch.contains("decoy_axbyc_changed"), "{patch}");
            }
            other => panic!("unexpected answer: {other:?}"),
        }
    }

    #[test]
    fn default_branch_handles_local_strictly_ahead_and_diverged_from_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&bare).unwrap();
        test_git(&bare, &["init", "--bare", "-q"]);
        test_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        std::fs::create_dir_all(&seed).unwrap();
        test_git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("README.md"), "init\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "init"]);
        test_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        test_git(&seed, &["push", "-q", "-u", "origin", "main"]);

        let cloned = std::process::Command::new("git")
            .args([
                "clone",
                "-q",
                bare.to_str().unwrap(),
                clone.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(cloned.status.success());

        let (_node, commands) = test_commands(tmp.path());
        let g = Git {
            c: &commands,
            dir: &clone,
        };

        // 1. Local `main` strictly ahead of `origin/main` -> resolves `"main"`.
        std::fs::write(clone.join("local.txt"), "ahead\n").unwrap();
        test_git(&clone, &["add", "."]);
        test_git(&clone, &["commit", "-q", "-m", "local ahead"]);
        assert_eq!(g.default_branch().unwrap().as_deref(), Some("main"));

        // 2. Diverged: `origin/main` also advances independently -> resolves `"origin/main"`.
        std::fs::write(seed.join("remote.txt"), "diverged\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "remote advance"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&clone, &["fetch", "-q", "origin"]);
        assert_eq!(g.default_branch().unwrap().as_deref(), Some("origin/main"));
    }

    #[test]
    fn is_branch_merged_distinguishes_untouched_behind_branch_from_merged_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        test_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "m0\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "m0"]);
        let m0 = test_git(&repo, &["rev-parse", "main"]);

        // Untouched branch pointing at m0 (without steveBase config).
        test_git(&repo, &["branch", "untouched-no-cfg", "main"]);

        // Side branch with its own commit merged via --no-ff into main.
        test_git(&repo, &["checkout", "-q", "-b", "side-noff"]);
        std::fs::write(repo.join("side.txt"), "side\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "side commit"]);
        let side_sha = test_git(&repo, &["rev-parse", "HEAD"]);

        test_git(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("m1.txt"), "m1\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "m1"]);
        test_git(
            &repo,
            &["merge", "--no-ff", "-q", "side-noff", "-m", "merge side"],
        );
        std::fs::write(repo.join("m2.txt"), "m2\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "m2"]);

        let (_node, commands) = test_commands(tmp.path());
        let g = Git {
            c: &commands,
            dir: &repo,
        };
        let main_sha = test_git(&repo, &["rev-parse", "main"]);

        // Untouched branch behind `main` MUST NOT be reported as merged.
        assert!(
            !g.is_branch_merged(&main_sha, "untouched-no-cfg", &m0)
                .unwrap(),
            "untouched branch behind main must not be marked merged"
        );
        // Side branch merged via `--no-ff` IS reported as merged.
        assert!(
            g.is_branch_merged(&main_sha, "side-noff", &side_sha)
                .unwrap(),
            "merged side branch must be marked merged"
        );

        // Worktree branch created via `add_worktree` records `steveBase`:
        // 1) Untouched worktree branch stays unmerged even after `main` advances (and after a
        //    no-commit fast-forward rebase onto newer `main`).
        let wt_untouched = tmp.path().join("wt-untouched");
        let b_untouched = crate::workspace::add_worktree(
            &commands,
            &repo,
            &wt_untouched,
            "steve/st-untouched",
            Some("main"),
        )
        .unwrap();
        assert_eq!(b_untouched, "steve/st-untouched");

        let wt_ff = tmp.path().join("wt-ff");
        let b_ff =
            crate::workspace::add_worktree(&commands, &repo, &wt_ff, "steve/st-ff", Some("main"))
                .unwrap();
        assert_eq!(b_ff, "steve/st-ff");
        std::fs::write(wt_ff.join("ff.txt"), "ff work\n").unwrap();
        test_git(&wt_ff, &["add", "."]);
        test_git(&wt_ff, &["commit", "-q", "-m", "ff work"]);
        let ff_sha = test_git(&wt_ff, &["rev-parse", "HEAD"]);

        // Fast-forward `main` to include `ff_sha`, then advance `main` one step further.
        test_git(&repo, &["merge", "--ff-only", &ff_sha]);
        std::fs::write(repo.join("m3.txt"), "m3\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "m3"]);
        let main_after = test_git(&repo, &["rev-parse", "main"]);

        assert!(
            !g.is_branch_merged(&main_after, "steve/st-untouched", &main_sha)
                .unwrap(),
            "untouched worktree branch behind moved main must not be marked merged"
        );
        assert!(
            g.is_branch_merged(&main_after, "steve/st-ff", &ff_sha)
                .unwrap(),
            "worktree branch with own commit fast-forwarded into main must be marked merged"
        );

        // Rebase the untouched worktree branch onto `main_after`; `steveBase` updates too, so it
        // remains non-merged (not falsely merged if `main` moves again later).
        let before = now(&commands, &wt_untouched).unwrap();
        let after = rebase(
            &commands,
            &wt_untouched,
            "main",
            &before.revision,
            &before.head,
        )
        .unwrap();
        assert_eq!(after.head, main_after);
        std::fs::write(repo.join("m4.txt"), "m4\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "m4"]);
        let main_m4 = test_git(&repo, &["rev-parse", "main"]);
        assert!(
            !g.is_branch_merged(&main_m4, "steve/st-untouched", &after.head)
                .unwrap(),
            "rebased empty worktree branch must still not be marked merged"
        );
    }

    #[test]
    fn is_branch_merged_ignores_agent_fast_forward_without_own_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let repo = tmp.path().join("repo");

        std::fs::create_dir_all(&bare).unwrap();
        test_git(&bare, &["init", "--bare", "-q"]);
        test_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        std::fs::create_dir_all(&seed).unwrap();
        test_git(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("README.md"), "m0\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m0"]);
        test_git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
        test_git(&seed, &["push", "-q", "-u", "origin", "main"]);

        let clone = std::process::Command::new("git")
            .args([
                "clone",
                "-q",
                &bare.to_string_lossy(),
                &repo.to_string_lossy(),
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("clone repo");
        assert!(clone.status.success());

        // Create worktree branches while `main` is at `m0` so `branch.<b>.steveBase = m0`.
        let wt_pull = tmp.path().join("wt-pull-ff");
        let wt_rebase = tmp.path().join("wt-rebase-empty");
        let wt_merge = tmp.path().join("wt-merge-ff");
        let wt_reset = tmp.path().join("wt-reset-main");
        let wt_own = tmp.path().join("wt-own-rebase");

        for (wt, br) in [
            (&wt_pull, "steve/st-pull-ff"),
            (&wt_rebase, "steve/st-rebase-empty"),
            (&wt_merge, "steve/st-merge-ff"),
            (&wt_reset, "steve/st-reset-main"),
            (&wt_own, "steve/st-own-rebase"),
        ] {
            let actual = crate::workspace::add_worktree(
                &test_commands(tmp.path()).1,
                &repo,
                wt,
                br,
                Some("main"),
            )
            .unwrap();
            assert_eq!(actual, br);
        }

        let (_node, commands) = test_commands(tmp.path());
        let g = Git {
            c: &commands,
            dir: &repo,
        };

        // Advance `origin/main` to `m1`.
        std::fs::write(seed.join("m1.txt"), "m1\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m1"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        let m1 = test_git(&repo, &["rev-parse", "origin/main"]);

        // 1) Agent fast-forwards commit-less branch directly via `git pull --ff-only origin main`.
        test_git(&wt_pull, &["pull", "-q", "--ff-only", "origin", "main"]);
        let pull_tip = test_git(&wt_pull, &["rev-parse", "HEAD"]);
        assert_eq!(pull_tip, m1);
        assert!(
            !g.is_branch_merged(&m1, "steve/st-pull-ff", &pull_tip)
                .unwrap(),
            "commit-less branch after agent pull --ff-only must not be marked merged at tip"
        );

        // Advance `origin/main` to `m2`.
        std::fs::write(seed.join("m2.txt"), "m2\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m2"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        let m2 = test_git(&repo, &["rev-parse", "origin/main"]);

        assert!(
            !g.is_branch_merged(&m2, "steve/st-pull-ff", &pull_tip)
                .unwrap(),
            "commit-less branch fast-forwarded via agent pull --ff-only must stay unmerged after origin/main moves ahead"
        );

        // 2) Agent fast-forwards commit-less branch directly via `git rebase origin/main` (not Steve's rebase).
        test_git(&wt_rebase, &["rebase", "-q", "origin/main"]);
        let rebase_tip = test_git(&wt_rebase, &["rev-parse", "HEAD"]);
        assert_eq!(rebase_tip, m2);
        assert!(
            !g.is_branch_merged(&m2, "steve/st-rebase-empty", &rebase_tip)
                .unwrap(),
            "commit-less branch after agent rebase must not be marked merged at tip"
        );

        // Advance `origin/main` to `m3`.
        std::fs::write(seed.join("m3.txt"), "m3\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m3"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        let m3 = test_git(&repo, &["rev-parse", "origin/main"]);

        assert!(
            !g.is_branch_merged(&m3, "steve/st-rebase-empty", &rebase_tip)
                .unwrap(),
            "commit-less branch after agent rebase must stay unmerged after origin/main moves ahead"
        );

        // 3) Agent fast-forwards commit-less branch directly via `git merge --ff-only origin/main`.
        test_git(&wt_merge, &["merge", "-q", "--ff-only", "origin/main"]);
        let merge_tip = test_git(&wt_merge, &["rev-parse", "HEAD"]);
        assert_eq!(merge_tip, m3);

        // 4) Agent commits then discards with `git reset --hard origin/main`.
        std::fs::write(wt_reset.join("discard.txt"), "discard\n").unwrap();
        test_git(&wt_reset, &["add", "."]);
        test_git(&wt_reset, &["commit", "-q", "-m", "discarded work"]);
        test_git(&wt_reset, &["reset", "-q", "--hard", "origin/main"]);
        let reset_tip = test_git(&wt_reset, &["rev-parse", "HEAD"]);
        assert_eq!(reset_tip, m3);

        // Advance `origin/main` to `m4`.
        std::fs::write(seed.join("m4.txt"), "m4\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m4"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        let m4 = test_git(&repo, &["rev-parse", "origin/main"]);

        assert!(
            !g.is_branch_merged(&m4, "steve/st-merge-ff", &merge_tip)
                .unwrap(),
            "commit-less branch after agent merge --ff-only must not be marked merged"
        );
        assert!(
            !g.is_branch_merged(&m4, "steve/st-reset-main", &reset_tip)
                .unwrap(),
            "branch reset to origin/main must not be marked merged"
        );

        // 5) Positive case: branch commits its own work, agent rebases onto `origin/main`, then
        // `origin/main` fast-forwards to include that rebased commit and moves ahead.
        std::fs::write(wt_own.join("own.txt"), "own work\n").unwrap();
        test_git(&wt_own, &["add", "."]);
        test_git(&wt_own, &["commit", "-q", "-m", "own work"]);
        test_git(&wt_own, &["rebase", "-q", "origin/main"]);
        let own_rebased_tip = test_git(&wt_own, &["rev-parse", "HEAD"]);
        assert_ne!(own_rebased_tip, m4);

        test_git(&repo, &["merge", "-q", "--ff-only", &own_rebased_tip]);
        test_git(&repo, &["push", "-q", "origin", "main"]);
        test_git(&seed, &["pull", "-q", "--ff-only", "origin", "main"]);
        std::fs::write(seed.join("m5.txt"), "m5\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m5"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        let m5 = test_git(&repo, &["rev-parse", "origin/main"]);

        assert!(
            g.is_branch_merged(&m5, "steve/st-own-rebase", &own_rebased_tip)
                .unwrap(),
            "branch whose own rebased commit was fast-forwarded into origin/main must be marked merged"
        );
    }

    #[test]
    fn branch_unpushed_reports_pushed_unpushed_landed_and_local_only() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let repo = tmp.path().join("repo");

        std::fs::create_dir_all(&bare).unwrap();
        test_git(&bare, &["init", "--bare", "-q"]);
        test_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        std::fs::create_dir_all(&seed).unwrap();
        test_git(&seed, &["init", "-q", "-b", "main"]);
        test_git(&seed, &["config", "user.name", "Test"]);
        test_git(&seed, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(seed.join("README.md"), "m0\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "m0"]);
        test_git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
        test_git(&seed, &["push", "-q", "-u", "origin", "main"]);

        let clone = std::process::Command::new("git")
            .args([
                "clone",
                "-q",
                &bare.to_string_lossy(),
                &repo.to_string_lossy(),
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("clone repo");
        assert!(clone.status.success());
        test_git(&repo, &["config", "user.name", "Test"]);
        test_git(&repo, &["config", "user.email", "test@example.invalid"]);

        let (_node, commands) = test_commands(tmp.path());
        let g = Git {
            c: &commands,
            dir: &repo,
        };

        // 1. Unpushed commits on a branch with remote -> reported with diff stats & commits.
        test_git(&repo, &["checkout", "-q", "-b", "steve/st-unpushed"]);
        std::fs::write(repo.join("a.txt"), "line1\nline2\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "feat: first part"]);
        std::fs::write(repo.join("b.txt"), "b1\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "fix: second part"]);
        let unpushed_head = test_git(&repo, &["rev-parse", "HEAD"]);

        let (_, ans) = g
            .answer_branch_unpushed("steve/st-unpushed", 5, None)
            .unwrap();
        match ans {
            GitAnswer::BranchUnpushed {
                branch_exists,
                head_sha,
                has_remotes,
                unpushed_commits,
                landed_on_default,
                default_branch,
                commits,
                files_changed,
                insertions,
                deletions,
                changed_files,
            } => {
                assert!(branch_exists);
                assert_eq!(head_sha.as_deref(), Some(unpushed_head.as_str()));
                assert!(has_remotes);
                assert_eq!(unpushed_commits, 2);
                assert!(!landed_on_default);
                assert_eq!(default_branch.as_deref(), Some("origin/main"));
                assert_eq!(commits.len(), 2);
                assert_eq!(files_changed, 2);
                assert_eq!(insertions, 3);
                assert_eq!(deletions, 0);
                assert_eq!(changed_files, vec!["a.txt", "b.txt"]);
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 2. After pushing the branch, unpushed_commits drops to 0.
        test_git(&repo, &["push", "-q", "-u", "origin", "steve/st-unpushed"]);
        let (_, ans_pushed) = g
            .answer_branch_unpushed("steve/st-unpushed", 5, None)
            .unwrap();
        match ans_pushed {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                landed_on_default,
                ..
            } => {
                assert_eq!(unpushed_commits, 0);
                assert!(!landed_on_default);
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 3. Rebased branch whose commit was cherry-picked onto a moved origin/main -> landed_on_default = true.
        test_git(&repo, &["checkout", "-q", "main"]);
        test_git(&repo, &["checkout", "-q", "-b", "steve/st-rebased"]);
        std::fs::write(repo.join("rebase.txt"), "rebased payload\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "feat: rebased payload"]);
        let rebase_sha = test_git(&repo, &["rev-parse", "HEAD"]);

        std::fs::write(seed.join("other.txt"), "upstream move\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "chore: upstream move"]);
        test_git(
            &seed,
            &["fetch", "-q", &repo.to_string_lossy(), &rebase_sha],
        );
        test_git(&seed, &["cherry-pick", &rebase_sha]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);

        let (_, ans_rebased) = g
            .answer_branch_unpushed("steve/st-rebased", 5, None)
            .unwrap();
        match ans_rebased {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                landed_on_default,
                commits,
                ..
            } => {
                assert_eq!(unpushed_commits, 1);
                assert!(landed_on_default);
                assert!(commits.is_empty());
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 4. Squashed branch merged into origin/main -> landed_on_default = true.
        test_git(
            &repo,
            &["checkout", "-q", "-b", "steve/st-squashed", "origin/main"],
        );
        std::fs::write(repo.join("sq1.txt"), "one\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "wip 1"]);
        std::fs::write(repo.join("sq2.txt"), "two\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "wip 2"]);
        let sq_head = test_git(&repo, &["rev-parse", "HEAD"]);

        test_git(&seed, &["pull", "-q", "--ff-only", "origin", "main"]);
        test_git(&seed, &["fetch", "-q", &repo.to_string_lossy(), &sq_head]);
        test_git(&seed, &["merge", "-q", "--squash", "FETCH_HEAD"]);
        test_git(&seed, &["commit", "-q", "-m", "feat: squashed landing"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);

        let (_, ans_sq) = g
            .answer_branch_unpushed("steve/st-squashed", 5, None)
            .unwrap();
        match ans_sq {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                landed_on_default,
                ..
            } => {
                assert_eq!(unpushed_commits, 2);
                assert!(landed_on_default);
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 5. Commit subject matching a remote merge commit WITHOUT matching tree/patch must NOT mark landed (P1-3).
        test_git(
            &repo,
            &["checkout", "-q", "-b", "steve/st-merge", "origin/main"],
        );
        std::fs::write(repo.join("pr.txt"), "initial\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "fix: tweaked commit"]);

        test_git(&seed, &["pull", "-q", "--ff-only", "origin", "main"]);
        test_git(&seed, &["checkout", "-q", "-b", "pr-head"]);
        std::fs::write(seed.join("pr.txt"), "initial\ntweaked\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "fix: tweaked commit"]);
        test_git(&seed, &["checkout", "-q", "main"]);
        test_git(
            &seed,
            &[
                "merge",
                "-q",
                "--no-ff",
                "pr-head",
                "-m",
                "Merge pull request #99 from org/steve/st-merge",
            ],
        );
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);

        let (_, ans_merge) = g.answer_branch_unpushed("steve/st-merge", 5, None).unwrap();
        match ans_merge {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                landed_on_default,
                ..
            } => {
                assert_eq!(unpushed_commits, 1);
                assert!(
                    !landed_on_default,
                    "subject string heuristic must never mark unlanded content as landed"
                );
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 5b. Conflict-resolved merge commit with 0 --no-merges commits ahead yet altered tree -> NOT landed (P1-3).
        test_git(&seed, &["checkout", "-q", "main"]);
        std::fs::write(seed.join("conflict.txt"), "main-side\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "chore: conflict side"]);
        test_git(&seed, &["push", "-q", "origin", "main"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        test_git(
            &repo,
            &[
                "checkout",
                "-q",
                "-b",
                "steve/st-merge-only",
                "origin/main^",
            ],
        );
        test_git(
            &repo,
            &["merge", "-q", "--no-ff", "--no-commit", "origin/main"],
        );
        std::fs::write(repo.join("conflict.txt"), "unpushed-override\n").unwrap();
        test_git(&repo, &["add", "conflict.txt"]);
        test_git(
            &repo,
            &["commit", "-q", "-m", "Merge origin/main with extra edit"],
        );

        let (_, ans_merge_only) = g
            .answer_branch_unpushed("steve/st-merge-only", 5, None)
            .unwrap();
        match ans_merge_only {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                landed_on_default,
                ..
            } => {
                assert_eq!(unpushed_commits, 1);
                assert!(
                    !landed_on_default,
                    "merge commit with diff relative to origin/main must not be marked landed"
                );
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 5c. Project-configured preferred integration branch (`pre-online`) overrides `origin/main` (P1-2).
        test_git(&seed, &["checkout", "-q", "-b", "pre-online", "main"]);
        std::fs::write(seed.join("pre.txt"), "release train\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "feat: pre-online base"]);
        test_git(&seed, &["push", "-q", "-u", "origin", "pre-online"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        test_git(
            &repo,
            &[
                "checkout",
                "-q",
                "-b",
                "steve/st-pre-online",
                "origin/pre-online",
            ],
        );
        std::fs::write(repo.join("pre_work.txt"), "work\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-q", "-m", "feat: pre-online work"]);
        let pre_work_sha = test_git(&repo, &["rev-parse", "HEAD"]);
        // Landed onto `pre-online` only (NOT `main`), after an advancing commit so cherry-pick has a new SHA:
        std::fs::write(seed.join("pre_advance.txt"), "adv\n").unwrap();
        test_git(&seed, &["add", "."]);
        test_git(&seed, &["commit", "-q", "-m", "chore: advance pre-online"]);
        test_git(
            &seed,
            &["fetch", "-q", &repo.to_string_lossy(), &pre_work_sha],
        );
        test_git(&seed, &["cherry-pick", &pre_work_sha]);
        test_git(&seed, &["push", "-q", "origin", "pre-online"]);
        test_git(&repo, &["fetch", "-q", "origin"]);
        let (_, ans_pre) = g
            .answer_branch_unpushed("steve/st-pre-online", 5, Some("pre-online"))
            .unwrap();
        match ans_pre {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                landed_on_default,
                default_branch,
                ..
            } => {
                assert_eq!(unpushed_commits, 1);
                assert_eq!(default_branch.as_deref(), Some("origin/pre-online"));
                assert!(landed_on_default);
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 6. Local-only repo without remotes -> has_remotes = false, unpushed_commits = 0.
        let local_repo = tmp.path().join("local-only");
        std::fs::create_dir_all(&local_repo).unwrap();
        test_git(&local_repo, &["init", "-q", "-b", "main"]);
        test_git(&local_repo, &["config", "user.name", "Test"]);
        test_git(
            &local_repo,
            &["config", "user.email", "test@example.invalid"],
        );
        std::fs::write(local_repo.join("README.md"), "local\n").unwrap();
        test_git(&local_repo, &["add", "."]);
        test_git(&local_repo, &["commit", "-q", "-m", "init"]);
        test_git(&local_repo, &["checkout", "-q", "-b", "steve/st-local"]);
        std::fs::write(local_repo.join("w.txt"), "work\n").unwrap();
        test_git(&local_repo, &["add", "."]);
        test_git(&local_repo, &["commit", "-q", "-m", "local work"]);

        let g_local = Git {
            c: &commands,
            dir: &local_repo,
        };
        let (_, ans_local) = g_local
            .answer_branch_unpushed("steve/st-local", 5, None)
            .unwrap();
        match ans_local {
            GitAnswer::BranchUnpushed {
                branch_exists,
                has_remotes,
                unpushed_commits,
                ..
            } => {
                assert!(branch_exists);
                assert!(!has_remotes);
                assert_eq!(unpushed_commits, 0);
            }
            other => panic!("unexpected answer: {other:?}"),
        }

        // 7. Remote configured (`upstream`) with zero remote-tracking refs fetched yet:
        //    branch at same commit as local `main` must still report unpushed_commits > 0 and !landed_on_default (P1-2),
        //    and non-origin remote `upstream/HEAD -> upstream/pre-online` resolves once fetched.
        let un_bare = tmp.path().join("upstream.git");
        let un_local = tmp.path().join("upstream-local");
        std::fs::create_dir_all(&un_bare).unwrap();
        test_git(&un_bare, &["init", "--bare", "-q"]);
        test_git(&un_bare, &["symbolic-ref", "HEAD", "refs/heads/pre-online"]);
        std::fs::create_dir_all(&un_local).unwrap();
        test_git(&un_local, &["init", "-q", "-b", "main"]);
        test_git(&un_local, &["config", "user.name", "Test"]);
        test_git(&un_local, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(un_local.join("README.md"), "up\n").unwrap();
        test_git(&un_local, &["add", "."]);
        test_git(&un_local, &["commit", "-q", "-m", "initial commit"]);
        test_git(
            &un_local,
            &["remote", "add", "upstream", &un_bare.to_string_lossy()],
        );

        let g_un = Git {
            c: &commands,
            dir: &un_local,
        };
        let (_, ans_unfetched) = g_un.answer_branch_unpushed("main", 5, None).unwrap();
        match ans_unfetched {
            GitAnswer::BranchUnpushed {
                has_remotes,
                unpushed_commits,
                landed_on_default,
                ..
            } => {
                assert!(has_remotes);
                assert_eq!(unpushed_commits, 1);
                assert!(!landed_on_default);
            }
            other => panic!("unexpected answer: {other:?}"),
        }
        test_git(&un_local, &["checkout", "-q", "-b", "pre-online"]);
        std::fs::write(un_local.join("rel.txt"), "up2\n").unwrap();
        test_git(&un_local, &["add", "."]);
        test_git(&un_local, &["commit", "-q", "-m", "pre-online commit"]);
        test_git(&un_local, &["push", "-q", "-u", "upstream", "pre-online"]);
        test_git(&un_local, &["remote", "set-head", "upstream", "pre-online"]);
        test_git(
            &un_local,
            &["checkout", "-q", "-b", "steve/st-up", "upstream/pre-online"],
        );
        std::fs::write(un_local.join("feat.txt"), "x\n").unwrap();
        test_git(&un_local, &["add", "."]);
        test_git(&un_local, &["commit", "-q", "-m", "feat: upstream"]);
        let (_, ans_up) = g_un.answer_branch_unpushed("steve/st-up", 5, None).unwrap();
        match ans_up {
            GitAnswer::BranchUnpushed {
                unpushed_commits,
                default_branch,
                landed_on_default,
                ..
            } => {
                assert_eq!(unpushed_commits, 1);
                assert_eq!(default_branch.as_deref(), Some("upstream/pre-online"));
                assert!(!landed_on_default);
            }
            other => panic!("unexpected answer: {other:?}"),
        }
    }
}
