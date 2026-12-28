use crate::i18n::{gettext, gettext_f};
use git2::{
    Commit, Delta, Diff, DiffDelta, DiffFile, DiffFindOptions, DiffFormat, DiffLineType,
    DiffOptions, Error, FileMode, ObjectType, Oid, Pathspec, Repository, Signature, StatusOptions,
    Time,
};
use jiff::Timestamp;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Kind of change for one file in a commit/range diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    Typechange,
    Unreadable,
    Conflicted,
    Unmodified,
    Ignored,
    Untracked,
}

/// One file's change within a commit or commit-range diff.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub kind: FileChangeKind,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    /// Blob id of the old side, or `None` when that side is absent or not a
    /// regular file (e.g. a submodule or symlink).
    pub old_oid: Option<Oid>,
    /// Blob id of the new side; `None` under the same conditions as `old_oid`.
    pub new_oid: Option<Oid>,
    /// Mode of the old side (`Unreadable` when that side is absent).
    pub old_mode: FileMode,
    /// Mode of the new side (`Unreadable` when that side is absent).
    pub new_mode: FileMode,
    /// libgit2 treated the content as binary, so `patch` holds only a
    /// "Binary files … differ" line.
    pub binary: bool,
    /// Content / hunk lines only (no `diff --git` / rename headers).
    pub patch: String,
}

impl FileChange {
    /// Returns `(additions, deletions)` counted from the patch lines. File
    /// headers (`---`/`+++`) are already stripped from `patch`, so every line
    /// starting with `+`/`-` is a content change.
    pub fn line_stats(&self) -> (usize, usize) {
        self.patch
            .lines()
            .fold((0, 0), |(adds, dels), line| match line.as_bytes().first() {
                Some(b'+') => (adds + 1, dels),
                Some(b'-') => (adds, dels + 1),
                _ => (adds, dels),
            })
    }
}

/// Structured diff for a single commit or a commit range.
#[derive(Debug, Clone)]
pub struct CommitDiff {
    /// Optional notice shown above the file list (e.g. merge-commit note).
    pub preamble: Option<String>,
    pub files: Vec<FileChange>,
    /// The new side is the working tree rather than a commit, so its
    /// `new_oid`s may not exist in the object database.
    pub worktree: bool,
}

fn file_change_kind(status: Delta) -> FileChangeKind {
    match status {
        Delta::Added => FileChangeKind::Added,
        Delta::Deleted => FileChangeKind::Deleted,
        Delta::Modified => FileChangeKind::Modified,
        Delta::Renamed => FileChangeKind::Renamed,
        Delta::Copied => FileChangeKind::Copied,
        Delta::Typechange => FileChangeKind::Typechange,
        Delta::Unreadable => FileChangeKind::Unreadable,
        Delta::Conflicted => FileChangeKind::Conflicted,
        Delta::Unmodified => FileChangeKind::Unmodified,
        Delta::Ignored => FileChangeKind::Ignored,
        Delta::Untracked => FileChangeKind::Untracked,
    }
}

fn diff_path(path: Option<&Path>) -> Option<String> {
    path.map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

/// Blob id of a regular file on one side of a delta.
fn blob_oid(file: &DiffFile<'_>) -> Option<Oid> {
    matches!(file.mode(), FileMode::Blob | FileMode::BlobExecutable)
        .then(|| file.id())
        .filter(|id| !id.is_zero())
}

fn file_change_from_delta(delta: &DiffDelta<'_>) -> FileChange {
    FileChange {
        kind: file_change_kind(delta.status()),
        old_path: diff_path(delta.old_file().path()),
        new_path: diff_path(delta.new_file().path()),
        old_oid: blob_oid(&delta.old_file()),
        new_oid: blob_oid(&delta.new_file()),
        old_mode: delta.old_file().mode(),
        new_mode: delta.new_file().mode(),
        binary: false,
        patch: String::new(),
    }
}

fn delta_matches_file(delta: &DiffDelta<'_>, file: &FileChange) -> bool {
    file.kind == file_change_kind(delta.status())
        && file.old_path == diff_path(delta.old_file().path())
        && file.new_path == diff_path(delta.new_file().path())
}

fn append_patch_line(patch: &mut String, line: &git2::DiffLine<'_>) {
    match line.origin_value() {
        DiffLineType::FileHeader => {
            // Status/paths live on FileChange; skip rename/index/---/+++ headers.
        }
        DiffLineType::Context | DiffLineType::Addition | DiffLineType::Deletion => {
            patch.push(line.origin());
            if let Ok(content) = str::from_utf8(line.content()) {
                patch.push_str(content);
            }
        }
        DiffLineType::HunkHeader
        | DiffLineType::Binary
        | DiffLineType::ContextEOFNL
        | DiffLineType::AddEOFNL
        | DiffLineType::DeleteEOFNL => {
            if let Ok(content) = str::from_utf8(line.content()) {
                patch.push_str(content);
            }
        }
    }
}

fn commit_diff_from_trees(
    repo: &Repository,
    old_tree: Option<&git2::Tree<'_>>,
    new_tree: &git2::Tree<'_>,
    preamble: Option<String>,
) -> Result<CommitDiff, Error> {
    let mut diff_opts = DiffOptions::new();
    diff_opts.context_lines(3);
    diff_opts.interhunk_lines(0);
    let mut diff = repo.diff_tree_to_tree(old_tree, Some(new_tree), Some(&mut diff_opts))?;

    let mut find_opts = DiffFindOptions::new();
    find_opts.renames(true).rename_threshold(50);
    diff.find_similar(Some(&mut find_opts))?;

    Ok(CommitDiff {
        preamble,
        files: collect_file_changes(&mut diff)?,
        worktree: false,
    })
}

/// Diff from `base_tree` (or an empty tree) to the working tree, the way
/// `git diff <base>` sees it plus untracked files: staged and unstaged
/// changes are combined.
fn worktree_diff_from_tree(
    repo: &Repository,
    base_tree: Option<&git2::Tree<'_>>,
) -> Result<CommitDiff, Error> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| Error::from_str("A bare repository has no working tree"))?
        .to_path_buf();

    let mut diff_opts = DiffOptions::new();
    diff_opts
        .context_lines(3)
        .interhunk_lines(0)
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);
    let mut diff = repo.diff_tree_to_workdir_with_index(base_tree, Some(&mut diff_opts))?;

    let mut find_opts = DiffFindOptions::new();
    find_opts.renames(true).rename_threshold(50);
    diff.find_similar(Some(&mut find_opts))?;

    let mut files = collect_file_changes(&mut diff)?;
    for file in &mut files {
        // Untracked files are shown with their content, i.e. as new files.
        if file.kind == FileChangeKind::Untracked {
            file.kind = FileChangeKind::Added;
        }
        // libgit2 only hashes working-tree files it had to compare, so fill
        // in the rest; image previews and mode-only detection rely on it.
        let is_file = matches!(file.new_mode, FileMode::Blob | FileMode::BlobExecutable);
        if file.new_oid.is_none() && is_file && file.kind != FileChangeKind::Deleted {
            file.new_oid = file
                .new_path
                .as_ref()
                .and_then(|p| Oid::hash_file(ObjectType::Blob, workdir.join(p)).ok());
        }
    }

    Ok(CommitDiff {
        preamble: None,
        files,
        worktree: true,
    })
}

fn collect_file_changes(diff: &mut Diff<'_>) -> Result<Vec<FileChange>, Error> {
    let mut files: Vec<FileChange> = diff.deltas().map(|d| file_change_from_delta(&d)).collect();
    let mut file_idx = 0usize;

    diff.print(DiffFormat::Patch, |delta, _hunk, line| {
        if file_idx >= files.len() {
            return true;
        }
        if !delta_matches_file(&delta, &files[file_idx]) {
            while file_idx < files.len() && !delta_matches_file(&delta, &files[file_idx]) {
                file_idx += 1;
            }
            if file_idx >= files.len() {
                return true;
            }
        }
        append_patch_line(&mut files[file_idx].patch, &line);
        true
    })?;

    // libgit2 only detects binary content while generating the patch, flagging
    // the diff's own deltas, so read it back once printing is done.
    for (file, delta) in files.iter_mut().zip(diff.deltas()) {
        file.binary = delta.flags().is_binary();
    }

    Ok(files)
}

/// Determines which ref the UI should open by default for the repository at `path`.
///
/// Policy:
/// - Prefer the currently checked-out branch (HEAD) if it exists and can be resolved.
/// - Otherwise fall back to `main` if it exists.
/// - Otherwise fall back to `HEAD` (detached/unborn/etc).
///
/// Returned string is suitable for `repo.revparse_single(...)` / `repo.revparse(...)`.
pub fn default_branch_ref(path: &Path) -> String {
    let Ok(repo) = Repository::open(path) else {
        return "HEAD".to_string();
    };

    let resolve = |name: &str| repo.revparse_single(name).is_ok();

    let head = repo.head().ok();
    let head_branch_name = head
        .as_ref()
        .filter(|h| h.is_branch())
        .and_then(|h| h.shorthand().ok())
        .map(|s| s.to_string());

    if let Some(current) = head_branch_name.as_deref()
        && resolve(current)
    {
        return current.to_string();
    }

    if resolve("main") {
        return "main".to_string();
    }

    "HEAD".to_string()
}

pub struct GitCommit {
    pub id: String,
    pub author: String,
    pub message: String,
    pub date: String,
}

impl GitCommit {
    /// The "Uncommitted changes" entry shown above the newest commit.
    pub fn worktree_placeholder() -> Self {
        GitCommit {
            id: WORKTREE_ID.to_string(),
            author: String::new(),
            message: gettext("Uncommitted changes"),
            date: String::new(),
        }
    }

    pub fn is_worktree(&self) -> bool {
        is_worktree_id(&self.id)
    }
}

impl fmt::Debug for GitCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitCommit")
            .field("id", &self.id)
            .field("message", &self.message)
            .field("author", &self.author)
            .field("date", &self.date)
            .finish()
    }
}

/// Commit revwalk ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommitSort {
    /// Default libgit2 order (typically reverse chronological on the selected ref).
    #[default]
    None,
    /// Topological order.
    Topological,
    /// Commit time order.
    Time,
}

/// Explicit options for listing commits from a repository.
#[derive(Debug, Clone)]
pub struct CommitQueryOptions {
    /// One or more revspecs to push/hide (e.g. `["main"]`, `["HEAD"]`, `["^deadbeef", "main"]`).
    pub revspecs: Vec<String>,
    /// Optional pathspec filters (only include commits touching these paths).
    pub pathspecs: Vec<String>,
    pub sort: CommitSort,
    pub reverse: bool,
    pub author_contains: Option<String>,
    pub committer_contains: Option<String>,
    pub message_contains: Option<String>,
    /// Minimum number of parents required (inclusive).
    pub min_parents: usize,
    /// Maximum number of parents allowed. NOTE: kept as "exclusive" to preserve existing behavior.
    /// (Old code filtered out commits where `parents >= max_parents_exclusive`.)
    pub max_parents_exclusive: Option<usize>,
    /// Follow only first parents. Used for stashes so their internal index and
    /// untracked-files commits don't appear in the history.
    pub first_parent: bool,
}

impl CommitQueryOptions {
    pub fn for_branch(branch_ref: &str) -> Self {
        Self {
            revspecs: vec![branch_ref.to_string()],
            pathspecs: Vec::new(),
            sort: CommitSort::None,
            reverse: false,
            author_contains: None,
            committer_contains: None,
            message_contains: None,
            min_parents: 0,
            max_parents_exclusive: None,
            first_parent: is_stash_ref(branch_ref),
        }
    }
}

/// Shared commit-walking core used by both the UI commit list pager and search.
///
/// The walker owns the `Repository` and `Revwalk`, so it can efficiently produce pages
/// without re-initializing the revwalk each time.
pub struct CommitWalker<'repo> {
    repo: &'repo Repository,
    revwalk: git2::Revwalk<'repo>,
    opts: CommitQueryOptions,
    pathspec: Option<Pathspec>,
    diffopts: DiffOptions,
}

impl<'repo> CommitWalker<'repo> {
    pub fn new(repo: &'repo Repository, opts: CommitQueryOptions) -> Result<Self, Error> {
        let mut revwalk = repo.revwalk()?;

        // Prepare the revwalk based on options
        let base = if opts.reverse {
            git2::Sort::REVERSE
        } else {
            git2::Sort::NONE
        };
        revwalk.set_sorting(
            base | if opts.sort == CommitSort::Topological {
                git2::Sort::TOPOLOGICAL
            } else if opts.sort == CommitSort::Time {
                git2::Sort::TIME
            } else {
                git2::Sort::NONE
            },
        )?;

        for spec in &opts.revspecs {
            if let Some(hidden) = spec.strip_prefix('^') {
                let obj = repo.revparse_single(hidden)?;
                revwalk.hide(obj.id())?;
                continue;
            }
            if spec == "HEAD" && head_is_unborn(repo) {
                // No commits yet: an empty history, not an error.
                continue;
            }
            let revspec = repo.revparse(spec)?;
            if revspec.mode().contains(git2::RevparseMode::SINGLE) {
                revwalk.push(revspec.from().unwrap().id())?;
            } else {
                let from = revspec.from().unwrap().id();
                let to = revspec.to().unwrap().id();
                revwalk.push(to)?;
                if revspec.mode().contains(git2::RevparseMode::MERGE_BASE) {
                    let base = repo.merge_base(from, to)?;
                    let o = repo.find_object(base, Some(ObjectType::Commit))?;
                    revwalk.push(o.id())?;
                }
                revwalk.hide(from)?;
            }
        }
        if opts.revspecs.is_empty() {
            revwalk.push_head()?;
        }
        if opts.first_parent {
            revwalk.simplify_first_parent()?;
        }

        let mut diffopts = DiffOptions::new();
        if !opts.pathspecs.is_empty() {
            for spec in &opts.pathspecs {
                diffopts.pathspec(spec);
            }
        }
        let pathspec = if opts.pathspecs.is_empty() {
            None
        } else {
            Some(Pathspec::new(opts.pathspecs.iter())?)
        };

        Ok(Self {
            repo,
            revwalk,
            opts,
            pathspec,
            diffopts,
        })
    }

    fn commit_passes_filters(&mut self, commit: &Commit) -> Result<bool, Error> {
        let parents = commit.parents().len();
        if parents < self.opts.min_parents {
            return Ok(false);
        }
        if let Some(n) = self.opts.max_parents_exclusive
            && parents >= n
        {
            return Ok(false);
        }

        if let Some(ps) = &self.pathspec {
            match commit.parents().len() {
                0 => {
                    let tree = commit.tree()?;
                    let flags = git2::PathspecFlags::NO_MATCH_ERROR;
                    if ps.match_tree(&tree, flags).is_err() {
                        return Ok(false);
                    }
                }
                _ => {
                    let matches = commit.parents().all(|parent| {
                        match_with_parent(self.repo, commit, &parent, &mut self.diffopts)
                            .unwrap_or(false)
                    });
                    if !matches {
                        return Ok(false);
                    }
                }
            }
        }

        if !sig_matches(&commit.author(), self.opts.author_contains.as_deref()) {
            return Ok(false);
        }
        if !sig_matches(&commit.committer(), self.opts.committer_contains.as_deref()) {
            return Ok(false);
        }
        if !log_message_matches(commit.message().ok(), self.opts.message_contains.as_deref()) {
            return Ok(false);
        }

        Ok(true)
    }

    fn to_git_commit(commit: &Commit) -> GitCommit {
        GitCommit {
            message: String::from_utf8_lossy(commit.message_bytes()).to_string(),
            author: commit.author().name().unwrap_or("").to_string(),
            date: format_datetime(&commit.author().when()),
            id: commit.id().to_string(),
        }
    }

    /// Returns the next matching commit, or `None` if the revwalk is exhausted.
    pub fn next(&mut self, cancel: Option<&Arc<AtomicBool>>) -> Option<Result<GitCommit, Error>> {
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Some(Err(Error::from_str("Cancelled")));
            }

            let oid = match self.revwalk.next()? {
                Ok(oid) => oid,
                Err(e) => return Some(Err(e)),
            };

            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Some(Err(Error::from_str("Cancelled")));
            }

            let commit = match self.repo.find_commit(oid) {
                Ok(c) => c,
                Err(e) => return Some(Err(e)),
            };

            match self.commit_passes_filters(&commit) {
                Ok(true) => return Some(Ok(Self::to_git_commit(&commit))),
                Ok(false) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    /// Return up to `page_size` commits plus a `done` flag (true iff no more commits exist).
    pub fn next_page(
        &mut self,
        page_size: usize,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(Vec<GitCommit>, bool), Error> {
        let mut out = Vec::with_capacity(page_size);
        for _ in 0..page_size {
            match self.next(cancel) {
                Some(Ok(c)) => out.push(c),
                Some(Err(e)) => return Err(e),
                None => return Ok((out, true)),
            }
        }
        Ok((out, false))
    }
}

fn sig_matches(sig: &Signature, contains: Option<&str>) -> bool {
    let Some(s) = contains else { return true };
    sig.name().map(|n| n.contains(s)).unwrap_or(false)
        || sig.email().map(|n| n.contains(s)).unwrap_or(false)
}

fn log_message_matches(msg: Option<&str>, contains: Option<&str>) -> bool {
    match (contains, msg) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(s), Some(msg)) => msg.contains(s),
    }
}

fn match_with_parent(
    repo: &Repository,
    commit: &Commit,
    parent: &Commit,
    opts: &mut DiffOptions,
) -> Result<bool, Error> {
    let a = parent.tree()?;
    let b = commit.tree()?;
    let diff = repo.diff_tree_to_tree(Some(&a), Some(&b), Some(opts))?;
    Ok(diff.deltas().len() > 0)
}

fn format_datetime(time: &Time) -> String {
    // Translators: date and time of a commit, e.g. "Aug 23, 2026 17:02". See
    // https://docs.gtk.org/glib/method.DateTime.format.html for the codes.
    format_local_time(*time, &gettext("%b %d, %Y %H:%M"))
}

/// Compact date used in the commit header subtitle, e.g. `Aug 23, 17:02`.
fn format_datetime_short(time: &Time) -> String {
    // Translators: short date and time of a commit, e.g. "Aug 23, 17:02". See
    // https://docs.gtk.org/glib/method.DateTime.format.html for the codes.
    format_local_time(*time, &gettext("%b %d, %H:%M"))
}

/// The commit's instant in the user's time zone, with month names in their
/// language. The offset stored with the commit is ignored, so every date is
/// shown in the viewer's local time.
fn format_local_time(time: Time, format: &str) -> String {
    let timestamp = git_time_to_timestamp(time);
    gtk::glib::DateTime::from_unix_local(timestamp.as_second())
        .and_then(|local| local.format(format))
        .map(String::from)
        // GLib only handles the years 1 to 9999.
        .unwrap_or_else(|_| timestamp.to_string())
}

/// Git stores commit times as an arbitrary i64, so a corrupt or crafted
/// commit can lie outside jiff's year -9999..=9999 range. Clamp rather than
/// panic so one bad commit can't take down the commit list or ref panel.
fn git_time_to_timestamp(time: Time) -> Timestamp {
    let seconds = time.seconds();
    Timestamp::from_second(seconds).unwrap_or(if seconds < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}

#[derive(Clone)]
pub struct BranchInfo {
    pub name: String,
    pub latest_commit_time: Timestamp,
}

pub fn get_local_branches(path: &str) -> Result<Vec<BranchInfo>, Error> {
    let repo = Repository::open(path)?;
    let branches = repo.branches(Some(git2::BranchType::Local))?;

    let mut branch_infos = Vec::new();
    for branch in branches {
        let (branch, _) = branch?;
        if let Some(name) = branch.name()? {
            // Get latest commit time for this branch
            if let Ok(commit) = branch.get().peel_to_commit() {
                let commit_time = git_time_to_timestamp(commit.time());

                branch_infos.push(BranchInfo {
                    name: name.to_string(),
                    latest_commit_time: commit_time,
                });
            }
        }
    }

    Ok(branch_infos)
}

pub fn get_remote_branches(path: &str) -> Result<Vec<BranchInfo>, Error> {
    let repo = Repository::open(path)?;
    let branches = repo.branches(Some(git2::BranchType::Remote))?;

    let mut branch_infos = Vec::new();
    for branch in branches {
        let (branch, _) = branch?;
        if let Some(name) = branch.name()? {
            // Skip symbolic refs like origin/HEAD
            if name.ends_with("/HEAD") {
                continue;
            }
            if let Ok(commit) = branch.get().peel_to_commit() {
                let commit_time = git_time_to_timestamp(commit.time());

                branch_infos.push(BranchInfo {
                    name: name.to_string(),
                    latest_commit_time: commit_time,
                });
            }
        }
    }

    Ok(branch_infos)
}

/// Classification of a git ref for UI purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefClassification {
    Branch,
    Remote,
    Tag,
    Stash,
}

/// Whether `name` refers to a stash entry (e.g. `stash@{0}`).
pub fn is_stash_ref(name: &str) -> bool {
    name.starts_with("stash@{")
}

/// Classify a ref name as local branch, remote-tracking branch, or tag.
pub fn classify_ref(path: &Path, ref_name: &str) -> RefClassification {
    if is_stash_ref(ref_name) {
        return RefClassification::Stash;
    }

    let Ok(repo) = Repository::open(path) else {
        return RefClassification::Branch;
    };

    let remote_ref = format!("refs/remotes/{ref_name}");
    if repo.find_reference(&remote_ref).is_ok() {
        return RefClassification::Remote;
    }

    let local_ref = format!("refs/heads/{ref_name}");
    if repo.find_reference(&local_ref).is_ok() {
        return RefClassification::Branch;
    }

    let tag_ref = format!("refs/tags/{ref_name}");
    if repo.find_reference(&tag_ref).is_ok() {
        return RefClassification::Tag;
    }

    RefClassification::Branch
}

#[derive(Clone)]
pub struct TagInfo {
    pub name: String,
    pub commit_time: Timestamp,
}

/// Every tag in the repository, read in one pass.
pub struct RepoTags {
    /// Commit SHA to the names of the tags on it, sorted. Annotated tags are
    /// peeled to their commit; a tag that doesn't lead to a commit is keyed
    /// by its own target.
    pub by_commit: HashMap<String, Vec<String>>,
    /// The tags that lead to a commit, with that commit's time. For an
    /// annotated tag this is the tagged commit's time, not the tag's.
    pub list: Vec<TagInfo>,
}

/// Reads every tag once, for both the commit list's tag chips and the ref
/// panel's Tags section. Peeling each tag to its commit is the slow part in
/// a repository with many tags, so it is done once for both.
pub fn get_repo_tags(path: &Path) -> Result<RepoTags, Error> {
    let repo = Repository::open(path)?;
    let mut by_commit: HashMap<String, Vec<String>> = HashMap::new();
    let mut list = Vec::new();

    repo.tag_foreach(|oid, name_bytes| {
        // Tag names come as "refs/tags/tagname" - extract just the tag name
        let name = str::from_utf8(name_bytes)
            .ok()
            .and_then(|s| s.strip_prefix("refs/tags/"))
            .unwrap_or_else(|| str::from_utf8(name_bytes).unwrap_or(""))
            .to_string();

        if name.is_empty() {
            return true; // continue iteration
        }

        // A lightweight tag points at its commit; an annotated one is peeled.
        let commit = repo
            .find_object(oid, None)
            .and_then(|obj| obj.peel_to_commit())
            .ok();
        let key = commit.as_ref().map_or(oid, |commit| commit.id());
        by_commit
            .entry(key.to_string())
            .or_default()
            .push(name.clone());
        if let Some(commit) = commit {
            list.push(TagInfo {
                name,
                commit_time: git_time_to_timestamp(commit.time()),
            });
        }

        true // continue iteration
    })?;

    // Sort tags alphabetically within each commit for consistent display
    for names in by_commit.values_mut() {
        names.sort();
    }

    Ok(RepoTags { by_commit, list })
}

/// Returns a list of all tags in the repository with their commit times.
pub fn get_tag_list(path: &Path) -> Result<Vec<TagInfo>, Error> {
    get_repo_tags(path).map(|tags| tags.list)
}

#[derive(Clone)]
pub struct StashInfo {
    /// Revspec for the entry, e.g. `stash@{0}`.
    pub name: String,
    pub message: String,
    pub sha: String,
    pub time: Timestamp,
}

/// Returns the repository's stash entries, newest first.
pub fn get_stash_list(path: &Path) -> Result<Vec<StashInfo>, Error> {
    let mut repo = Repository::open(path)?;
    let mut entries = Vec::new();
    repo.stash_foreach(|index, message, oid| {
        entries.push((index, message.to_string(), *oid));
        true
    })?;

    let stashes = entries
        .into_iter()
        .filter_map(|(index, message, oid)| {
            // Skip unreadable entries rather than hiding every stash.
            let commit = repo.find_commit(oid).ok()?;
            Some(StashInfo {
                name: format!("stash@{{{index}}}"),
                message,
                sha: oid.to_string(),
                time: git_time_to_timestamp(commit.time()),
            })
        })
        .collect();
    Ok(stashes)
}

/// Resolves `ref_name` to the SHA of the commit it points to.
pub fn resolve_ref_sha(path: &Path, ref_name: &str) -> Option<String> {
    let repo = Repository::open(path).ok()?;
    let commit = repo.revparse_single(ref_name).ok()?.peel_to_commit().ok()?;
    Some(commit.id().to_string())
}

fn is_stash_commit(repo: &mut Repository, oid: git2::Oid) -> Result<bool, Error> {
    let mut found = false;
    repo.stash_foreach(|_, _, stash_oid| {
        found = *stash_oid == oid;
        !found
    })?;
    Ok(found)
}

/// Diff of a stash entry: the stashed working-tree changes against the commit
/// the stash was made from, plus any untracked files it saved.
fn stash_diff(repo: &Repository, stash: &Commit) -> Result<CommitDiff, Error> {
    let base_tree = stash.parent(0)?.tree()?;
    let mut diff = commit_diff_from_trees(repo, Some(&base_tree), &stash.tree()?, None)?;

    // `git stash -u` records untracked files as a third, parentless commit.
    if stash.parents().len() > 2 {
        let untracked_tree = stash.parent(2)?.tree()?;
        let untracked = commit_diff_from_trees(repo, None, &untracked_tree, None)?;
        diff.files.extend(untracked.files);
    }
    Ok(diff)
}

pub struct CommitMetadata {
    pub author_name: String,
    pub author_email: String,
    pub date_time: String,
    /// Committer date, only set when it differs from the author date.
    pub commit_date_time: Option<String>,
    pub commit_message: String,
    pub git_sha: String,
}

pub fn get_commit_metadata(path: &str, commit_sha: &str) -> Result<CommitMetadata, Error> {
    let repo = Repository::open(path)?;
    let commit_oid = git2::Oid::from_str(commit_sha)?;
    let commit = repo.find_commit(commit_oid)?;

    let author = commit.author();
    let author_name = author.name().unwrap_or("").to_string();
    let author_email = author.email().unwrap_or("").to_string();
    let date_time = format_datetime_short(&author.when());
    let committer_date_time = format_datetime_short(&commit.committer().when());
    let commit_date_time = if committer_date_time != date_time {
        Some(committer_date_time)
    } else {
        None
    };
    let commit_message = String::from_utf8_lossy(commit.message_bytes()).to_string();
    let git_sha = commit_sha.to_string();

    Ok(CommitMetadata {
        author_name,
        author_email,
        date_time,
        commit_date_time,
        commit_message,
        git_sha,
    })
}

pub fn get_commit_diff(path: &str, commit_sha: &str) -> Result<CommitDiff, Error> {
    let mut repo = Repository::open(path)?;
    let commit_oid = git2::Oid::from_str(commit_sha)?;

    if is_stash_commit(&mut repo, commit_oid)? {
        let commit = repo.find_commit(commit_oid)?;
        return stash_diff(&repo, &commit);
    }

    let commit = repo.find_commit(commit_oid)?;

    let preamble = if commit.parents().len() > 1 {
        Some(gettext("Merge commit - showing diff against first parent"))
    } else {
        None
    };

    let parent_tree = if commit.parents().len() >= 1 {
        let parent = commit.parent(0)?;
        Some(parent.tree()?)
    } else {
        None
    };

    let commit_tree = commit.tree()?;
    commit_diff_from_trees(&repo, parent_tree.as_ref(), &commit_tree, preamble)
}

pub fn get_range_diff(path: &str, oldest_sha: &str, newest_sha: &str) -> Result<CommitDiff, Error> {
    let repo = Repository::open(path)?;

    let oldest_oid = git2::Oid::from_str(oldest_sha)?;
    let oldest_commit = repo.find_commit(oldest_oid)?;

    let base_tree = if oldest_commit.parents().len() >= 1 {
        let parent = oldest_commit.parent(0)?;
        Some(parent.tree()?)
    } else {
        None
    };

    if is_worktree_id(newest_sha) {
        return worktree_diff_from_tree(&repo, base_tree.as_ref());
    }

    let newest_oid = git2::Oid::from_str(newest_sha)?;
    let newest_commit = repo.find_commit(newest_oid)?;
    let newest_tree = newest_commit.tree()?;
    commit_diff_from_trees(&repo, base_tree.as_ref(), &newest_tree, None)
}

/// Stand-in commit id for the "uncommitted changes" entry at the top of the
/// commit list. Not hex, so it can never collide with a real SHA.
pub const WORKTREE_ID: &str = "worktree";

pub fn is_worktree_id(id: &str) -> bool {
    id == WORKTREE_ID
}

/// Whether HEAD names a branch without any commits, as in a new repository.
pub fn head_is_unborn(repo: &Repository) -> bool {
    matches!(repo.head(), Err(e) if e.code() == git2::ErrorCode::UnbornBranch)
}

/// Whether the commit list for `ref_name` should start with the working
/// tree's uncommitted changes: `ref_name` is what is checked out, and the
/// working tree or index differs from it (untracked files included).
pub fn ref_has_worktree_changes(path: &Path, ref_name: &str) -> bool {
    let Ok(repo) = Repository::open(path) else {
        return false;
    };
    if repo.is_bare() {
        return false;
    }
    let checked_out = match repo.head() {
        Ok(head) => {
            ref_name == "HEAD" || (head.is_branch() && head.shorthand().ok() == Some(ref_name))
        }
        // An unborn branch can only be viewed as HEAD.
        Err(e) => ref_name == "HEAD" && e.code() == git2::ErrorCode::UnbornBranch,
    };
    if !checked_out {
        return false;
    }

    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(false)
        .include_ignored(false);
    repo.statuses(Some(&mut opts))
        .map(|statuses| !statuses.is_empty())
        .unwrap_or(false)
}

/// Diff of everything not yet committed: HEAD to the working tree,
/// including staged changes and untracked files.
pub fn get_worktree_diff(path: &str) -> Result<CommitDiff, Error> {
    let repo = Repository::open(path)?;
    let head_tree = match repo.head() {
        Ok(head) => Some(head.peel_to_tree()?),
        // Unborn branch: everything is new.
        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
        Err(e) => return Err(e),
    };
    worktree_diff_from_tree(&repo, head_tree.as_ref())
}

/// Reads a working-tree file's contents, or `Ok(None)` when it is larger
/// than `max_bytes`. `rel_path` is relative to the repository's working tree.
pub fn read_worktree_file(
    path: &Path,
    rel_path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let repo = Repository::open(path)?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| Error::from_str("A bare repository has no working tree"))?;
    let full = workdir.join(rel_path);
    let io_err = |e: std::io::Error| Error::from_str(&e.to_string());
    // Diff paths are regular files; don't follow a symlink swapped in since.
    let meta = std::fs::symlink_metadata(&full).map_err(io_err)?;
    if !meta.is_file() {
        return Err(Error::from_str("Not a regular file"));
    }
    if meta.len() > max_bytes as u64 {
        return Ok(None);
    }
    std::fs::read(&full).map(Some).map_err(io_err)
}

/// Reads a blob's raw contents. Returns `Ok(None)` when the object is not a
/// blob or is larger than `max_bytes`, without loading it.
pub fn read_blob(path: &Path, oid: Oid, max_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
    let repo = Repository::open(path)?;
    let (size, kind) = repo.odb()?.read_header(oid)?;
    if kind != ObjectType::Blob || size > max_bytes {
        return Ok(None);
    }
    Ok(Some(repo.find_blob(oid)?.content().to_vec()))
}

pub fn validate_repository(path: &Path) -> Result<(), git2::Error> {
    Repository::open(path).map(|_| ())
}

/// The repository's git directory (holding `HEAD`) and common directory
/// (holding `refs/`, `packed-refs` and `logs/refs/`). They differ only for
/// linked worktrees.
pub fn git_dirs(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let repo = Repository::open(path).ok()?;
    Some((repo.path().to_path_buf(), repo.commondir().to_path_buf()))
}

/// A hash of everything the repository view shows that can change on disk:
/// HEAD, every reference, and the stash list. Equal fingerprints mean a
/// reload would show the same refs and commits.
pub fn repo_state_fingerprint(path: &Path) -> Result<u64, Error> {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let target = reference_target;
    let repo = Repository::open(path)?;
    let mut hasher = DefaultHasher::new();

    target(&repo.find_reference("HEAD")?).hash(&mut hasher);

    // Sorted, since iteration order changes when loose refs get packed.
    let mut refs = Vec::new();
    for reference in repo.references()? {
        let reference = reference?;
        refs.push((reference.name_bytes().to_vec(), target(&reference)));
    }
    refs.sort();
    refs.hash(&mut hasher);

    // `refs/stash` only names the newest stash; the reflog holds the rest.
    for entry in repo.reflog("refs/stash")?.iter() {
        entry.id_new().as_bytes().hash(&mut hasher);
    }

    Ok(hasher.finish())
}

/// What a reference points at: the name of the reference for a symbolic one,
/// else the object id.
fn reference_target(reference: &git2::Reference) -> Vec<u8> {
    match reference.symbolic_target_bytes() {
        Some(name) => name.to_vec(),
        None => reference
            .target()
            .map(|oid| oid.as_bytes().to_vec())
            .unwrap_or_default(),
    }
}

/// A hash of what the commit list and diff of `ref_name` are drawn from: the
/// commit it resolves to, and HEAD, which decides whether the list starts
/// with the uncommitted changes. Unlike `repo_state_fingerprint`, changes to
/// other refs leave it alone, so when only this stays equal the refs can be
/// updated without reloading the commits. A renumbered stash keeps its
/// fingerprint, since it is hashed by commit, not by name.
pub fn view_fingerprint(path: &Path, ref_name: &str) -> Result<u64, Error> {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let repo = Repository::open(path)?;
    let mut hasher = DefaultHasher::new();
    reference_target(&repo.find_reference("HEAD")?).hash(&mut hasher);
    let commit = repo.revparse_single(ref_name)?.peel_to_commit()?;
    commit.id().as_bytes().hash(&mut hasher);
    Ok(hasher.finish())
}

/// If `path` is inside a git worktree (or is a bare repo), return the best path
/// to open in the UI:
/// - worktree root for normal repositories
/// - repo directory for bare repositories
pub fn discover_repository_root(path: &Path) -> Option<PathBuf> {
    let repo = Repository::discover(path).ok()?;
    let raw = if let Some(workdir) = repo.workdir() {
        workdir.to_path_buf()
    } else {
        // Bare repository
        repo.path().to_path_buf()
    };
    // git2 often returns a trailing slash on workdirs; normalize so callers
    // can strip prefixes and compare paths reliably.
    Some(raw.components().collect())
}

pub fn branch_exists(path: &Path, branch_name: &str) -> bool {
    let Ok(repo) = Repository::open(path) else {
        return false;
    };
    repo.revparse_single(branch_name).is_ok()
}

/// Returns the currently checked-out branch name for the repository at `path`.
/// If HEAD is detached (or can't be read), returns `None`.
pub fn checked_out_branch_name(path: &Path) -> Option<String> {
    let repo = Repository::open(path).ok()?;
    let head = repo.head().ok()?;
    if !head.is_branch() {
        return None;
    }
    head.shorthand().ok().map(|s| s.to_string())
}

/// Returns the name and HEAD commit SHA of the repository's primary branch
/// (`main` or `master`), but only when `current_ref` is a *different* branch.
/// Used to show a "main" chip on the commit where the primary branch sits.
pub fn get_main_branch_head(path: &Path, current_ref: &str) -> Option<(String, String)> {
    let repo = Repository::open(path).ok()?;

    for branch_name in &["main", "master"] {
        if *branch_name == current_ref {
            return None;
        }
        let ref_name = format!("refs/heads/{}", branch_name);
        if let Ok(reference) = repo.find_reference(&ref_name)
            && let Ok(commit) = reference.peel_to_commit()
        {
            return Some((branch_name.to_string(), commit.id().to_string()));
        }
    }
    None
}

/// If the given branch has an upstream remote (e.g. `origin/main`), returns
/// `Some((upstream_ref_name, commit_sha))` so the UI can show a chip on that commit.
/// Returns `None` if the ref is not a local branch or has no upstream.
pub fn get_branch_upstream(path: &Path, branch_ref: &str) -> Option<(String, String)> {
    let repo = Repository::open(path).ok()?;

    // If viewing HEAD, resolve to branch name so we can look up upstream
    let branch_name = if branch_ref == "HEAD" {
        let head = repo.head().ok()?;
        if !head.is_branch() {
            return None;
        }
        head.shorthand().ok().map(|s| s.to_string())?
    } else {
        branch_ref.to_string()
    };

    let ref_name = format!("refs/heads/{}", branch_name);
    let reference = repo.find_reference(&ref_name).ok()?;
    let branch = git2::Branch::wrap(reference);
    let upstream = branch.upstream().ok()?;
    let upstream_name = upstream.name().ok().flatten()?.to_string();
    let commit = upstream.get().peel_to_commit().ok()?;
    let sha = commit.id().to_string();

    Some((upstream_name, sha))
}

/// Kind of ref the user can create from the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewRefKind {
    Branch,
    Tag,
}

impl NewRefKind {
    fn ref_prefix(self) -> &'static str {
        match self {
            NewRefKind::Branch => "refs/heads/",
            NewRefKind::Tag => "refs/tags/",
        }
    }
}

/// Check that `name` can be used for a new branch or tag. The error is a
/// user-facing message suitable for showing in the create dialog.
pub fn validate_new_ref_name(path: &Path, kind: NewRefKind, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(gettext("Name is required"));
    }
    let full_name = format!("{}{name}", kind.ref_prefix());
    if !git2::Reference::is_valid_name(&full_name) {
        let args = [("name", name)];
        return Err(match kind {
            NewRefKind::Branch => gettext_f("“{name}” is not a valid branch name", &args),
            NewRefKind::Tag => gettext_f("“{name}” is not a valid tag name", &args),
        });
    }
    // Match the exact ref; `branch_exists` uses revparse and would also match SHAs.
    let exists = Repository::open(path)
        .map(|repo| repo.find_reference(&full_name).is_ok())
        .unwrap_or(false);
    if exists {
        let args = [("name", name)];
        return Err(match kind {
            NewRefKind::Branch => gettext_f("A branch named “{name}” already exists", &args),
            NewRefKind::Tag => gettext_f("A tag named “{name}” already exists", &args),
        });
    }
    Ok(())
}

/// Create local branch `name` pointing at the commit `target_sha`.
pub fn create_branch(path: &Path, name: &str, target_sha: &str) -> Result<(), Error> {
    let repo = Repository::open(path)?;
    let commit = repo.find_commit(Oid::from_str(target_sha)?)?;
    repo.branch(name, &commit, false)?;
    Ok(())
}

/// Create tag `name` pointing at `target_sha`. With a message the tag is
/// annotated (tagger taken from the git config); otherwise it is lightweight.
pub fn create_tag(
    path: &Path,
    name: &str,
    target_sha: &str,
    message: Option<&str>,
) -> Result<(), Error> {
    let repo = Repository::open(path)?;
    let target = repo.find_object(Oid::from_str(target_sha)?, None)?;
    match message {
        Some(message) => {
            let tagger = repo.signature()?;
            repo.tag(name, &target, &tagger, message, false)?;
        }
        None => {
            repo.tag_lightweight(name, &target, false)?;
        }
    }
    Ok(())
}

/// Delete local branch `name`. Fails for the checked-out branch.
pub fn delete_branch(path: &Path, name: &str) -> Result<(), Error> {
    let repo = Repository::open(path)?;
    repo.find_branch(name, git2::BranchType::Local)?.delete()
}

/// Delete tag `name` (lightweight or annotated).
pub fn delete_tag(path: &Path, name: &str) -> Result<(), Error> {
    let repo = Repository::open(path)?;
    repo.tag_delete(name)
}

/// Drop the stash entry whose commit is `sha`. Stash indices shift as entries
/// are pushed and dropped, so the entry is found by SHA rather than `stash@{N}`.
pub fn delete_stash(path: &Path, sha: &str) -> Result<(), Error> {
    let mut repo = Repository::open(path)?;
    let oid = Oid::from_str(sha)?;
    let mut found = None;
    repo.stash_foreach(|index, _, stash_oid| {
        if *stash_oid == oid {
            found = Some(index);
            return false;
        }
        true
    })?;
    match found {
        Some(index) => repo.stash_drop(index),
        None => Err(Error::from_str(&gettext("The stash no longer exists"))),
    }
}

/// Whether local branch `name` is fully merged into HEAD, i.e. deleting it
/// would not lose any commits. Returns `false` when it cannot be determined,
/// so callers err on the side of warning.
pub fn is_branch_merged_into_head(path: &Path, name: &str) -> bool {
    let Ok(repo) = Repository::open(path) else {
        return false;
    };
    let tip = repo
        .find_branch(name, git2::BranchType::Local)
        .ok()
        .and_then(|b| b.get().peel_to_commit().ok());
    let head = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
    match (tip, head) {
        (Some(tip), Some(head)) => {
            tip.id() == head.id()
                || repo
                    .graph_descendant_of(head.id(), tip.id())
                    .unwrap_or(false)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_change_with_patch(patch: &str) -> FileChange {
        FileChange {
            kind: FileChangeKind::Modified,
            old_path: Some("a.txt".to_string()),
            new_path: Some("a.txt".to_string()),
            old_oid: None,
            new_oid: None,
            old_mode: FileMode::Blob,
            new_mode: FileMode::Blob,
            binary: false,
            patch: patch.to_string(),
        }
    }

    #[test]
    fn line_stats_counts_additions_and_deletions() {
        let change = file_change_with_patch("@@ -1,3 +1,3 @@\n context\n-old\n+new\n+newer\n");
        assert_eq!(change.line_stats(), (2, 1));
    }

    #[test]
    fn line_stats_counts_content_that_looks_like_headers() {
        let change = file_change_with_patch("@@ -1 +1 @@\n--- removed dashes\n+++ added pluses\n");
        assert_eq!(change.line_stats(), (1, 1));
    }

    #[test]
    fn line_stats_empty_patch_is_zero() {
        assert_eq!(file_change_with_patch("").line_stats(), (0, 0));
    }

    #[test]
    fn commit_display_time_uses_viewer_local_timezone_not_author_offset() {
        let same_instant_utc = Time::new(1_700_000_000, 0);
        let same_instant_plus_five = Time::new(1_700_000_000, 300);

        assert_eq!(
            format_datetime(&same_instant_utc),
            format_datetime(&same_instant_plus_five)
        );
    }

    #[test]
    fn commit_instants_ignore_stored_author_offset() {
        let time = Time::new(1_700_000_000, -420);

        assert_eq!(
            git_time_to_timestamp(time),
            Timestamp::from_second(1_700_000_000).unwrap()
        );
    }

    #[test]
    fn out_of_range_commit_times_clamp_instead_of_panicking() {
        // Beyond jiff's range but within chrono's, which previously displayed.
        let far_future = Time::new(300_000_000_000, 0);
        assert_eq!(git_time_to_timestamp(far_future), Timestamp::MAX);
        assert_eq!(
            git_time_to_timestamp(Time::new(i64::MAX, 0)),
            Timestamp::MAX
        );
        assert_eq!(
            git_time_to_timestamp(Time::new(i64::MIN, 0)),
            Timestamp::MIN
        );
        assert!(format_datetime(&far_future).contains(", 9999 "));
        assert!(!format_datetime(&Time::new(i64::MIN, 0)).is_empty());
    }

    use crate::test_support::TestRepo;

    fn opts_with(revspecs: Vec<String>) -> CommitQueryOptions {
        let mut o = CommitQueryOptions::for_branch("main");
        o.revspecs = revspecs;
        o
    }

    fn collect(repo: &Repository, opts: CommitQueryOptions) -> Vec<GitCommit> {
        let mut walker = CommitWalker::new(repo, opts).expect("create walker");
        let (commits, done) = walker.next_page(1000, None).expect("walk page");
        assert!(done, "expected to exhaust the revwalk in one page");
        commits
    }

    fn messages(commits: &[GitCommit]) -> Vec<String> {
        commits
            .iter()
            .map(|c| c.message.trim().to_string())
            .collect()
    }

    #[test]
    fn commit_metadata_includes_author_email() {
        let mut tr = TestRepo::new();
        let oid = tr.commit("only commit");

        let meta =
            get_commit_metadata(tr.path().to_str().unwrap(), &oid.to_string()).expect("metadata");
        assert!(!meta.author_email.is_empty());
    }

    #[test]
    fn commit_metadata_omits_commit_date_when_equal_to_author_date() {
        let mut tr = TestRepo::new();
        let oid = tr.commit("only commit");

        let meta =
            get_commit_metadata(tr.path().to_str().unwrap(), &oid.to_string()).expect("metadata");
        assert!(meta.commit_date_time.is_none());
    }

    #[test]
    fn commit_metadata_includes_commit_date_when_different_from_author_date() {
        let mut tr = TestRepo::new();
        // Author and committer timestamps a day apart (e.g. a rebased commit).
        let oid = tr.commit_with_times("main", "rebased", 1_700_000_000, 1_700_086_400);

        let meta =
            get_commit_metadata(tr.path().to_str().unwrap(), &oid.to_string()).expect("metadata");
        let commit_date_time = meta.commit_date_time.expect("commit date present");
        assert_ne!(commit_date_time, meta.date_time);
        assert_eq!(
            commit_date_time,
            format_datetime_short(&Time::new(1_700_086_400, 0))
        );
    }

    #[test]
    fn discover_repository_root_finds_worktree_from_subdirectory() {
        let mut tr = TestRepo::new();
        tr.commit("initial");
        let nested = tr.path().join("src").join("nested");
        std::fs::create_dir_all(&nested).unwrap();

        let discovered = discover_repository_root(&nested).expect("nested path is inside a repo");
        assert_eq!(
            discovered.canonicalize().unwrap(),
            tr.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn discover_repository_root_returns_none_outside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(discover_repository_root(dir.path()).is_none());
    }

    #[test]
    fn default_branch_ref_returns_head_for_non_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(default_branch_ref(dir.path()), "HEAD");
    }

    #[test]
    fn default_branch_ref_falls_back_to_main_when_head_unborn() {
        // Commit only on `main`; HEAD remains on the unborn default branch.
        let mut tr = TestRepo::new();
        tr.commit("initial");
        assert_eq!(default_branch_ref(tr.path()), "main");
    }

    #[test]
    fn default_branch_ref_prefers_checked_out_branch() {
        let mut tr = TestRepo::new();
        tr.commit("initial");
        tr.create_branch("feature", "main");
        tr.commit_on("feature", "feature work");
        tr.checkout("feature");
        assert_eq!(default_branch_ref(tr.path()), "feature");
    }

    #[test]
    fn commit_walker_lists_newest_first() {
        let mut tr = TestRepo::new();
        tr.commit("first");
        tr.commit("second");
        tr.commit("third");

        let commits = collect(tr.repo(), CommitQueryOptions::for_branch("main"));
        assert_eq!(messages(&commits), vec!["third", "second", "first"]);
    }

    #[test]
    fn commit_walker_paginates() {
        let mut tr = TestRepo::new();
        for i in 0..5 {
            tr.commit(&format!("commit {i}"));
        }

        let mut walker =
            CommitWalker::new(tr.repo(), CommitQueryOptions::for_branch("main")).unwrap();

        let (page1, done1) = walker.next_page(2, None).unwrap();
        assert_eq!(page1.len(), 2);
        assert!(!done1);

        let (page2, done2) = walker.next_page(2, None).unwrap();
        assert_eq!(page2.len(), 2);
        assert!(!done2);

        let (page3, done3) = walker.next_page(2, None).unwrap();
        assert_eq!(page3.len(), 1);
        assert!(done3);
    }

    #[test]
    fn commit_walker_filters_by_message() {
        let mut tr = TestRepo::new();
        tr.commit("add feature x");
        tr.commit("fix bug");
        tr.commit("add feature y");

        let mut opts = CommitQueryOptions::for_branch("main");
        opts.message_contains = Some("feature".to_string());

        let commits = collect(tr.repo(), opts);
        assert_eq!(messages(&commits), vec!["add feature y", "add feature x"]);
    }

    #[test]
    fn commit_walker_filters_by_author() {
        let mut tr = TestRepo::new();
        tr.commit_by("main", "by alice", "Alice", "alice@example.com");
        tr.commit_by("main", "by bob", "Bob", "bob@example.com");
        tr.commit_by("main", "also alice", "Alice", "alice@example.com");

        let mut opts = CommitQueryOptions::for_branch("main");
        opts.author_contains = Some("Alice".to_string());

        let commits = collect(tr.repo(), opts);
        assert_eq!(messages(&commits), vec!["also alice", "by alice"]);
    }

    #[test]
    fn commit_walker_min_parents_selects_only_merge() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        tr.create_branch("feature", "main");
        tr.commit_on("feature", "feature work");
        tr.commit("main work");
        tr.merge_commit("main", "feature", "merge feature");

        let mut opts = CommitQueryOptions::for_branch("main");
        opts.min_parents = 2;

        let commits = collect(tr.repo(), opts);
        assert_eq!(messages(&commits), vec!["merge feature"]);
    }

    #[test]
    fn commit_walker_max_parents_exclusive_drops_merge() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        tr.create_branch("feature", "main");
        tr.commit_on("feature", "feature work");
        tr.commit("main work");
        tr.merge_commit("main", "feature", "merge feature");

        let mut opts = CommitQueryOptions::for_branch("main");
        opts.max_parents_exclusive = Some(2);

        let commits = collect(tr.repo(), opts);
        assert!(
            !messages(&commits).contains(&"merge feature".to_string()),
            "merge commit should be excluded, got {:?}",
            messages(&commits)
        );
    }

    #[test]
    fn commit_walker_handles_revspec_range() {
        let mut tr = TestRepo::new();
        let first = tr.commit("first");
        tr.commit("second");
        tr.commit("third");

        let commits = collect(tr.repo(), opts_with(vec![format!("{first}..main")]));
        assert_eq!(messages(&commits), vec!["third", "second"]);
    }

    #[test]
    fn commit_walker_hides_excluded_ref() {
        let mut tr = TestRepo::new();
        let first = tr.commit("first");
        tr.commit("second");

        let commits = collect(
            tr.repo(),
            opts_with(vec!["main".to_string(), format!("^{first}")]),
        );
        assert_eq!(messages(&commits), vec!["second"]);
    }

    #[test]
    fn get_commit_diff_detects_rename_with_edits() {
        let mut tr = TestRepo::new();
        let mut original = String::new();
        for i in 0..40 {
            original.push_str(&format!("line {i} shared content\n"));
        }
        tr.commit_file("main", "brew.sh", &original, "add brew");

        let mut modified = original.clone();
        modified.push_str("line extra after rename\n");
        let workdir = tr.path().to_path_buf();
        std::fs::remove_file(workdir.join("brew.sh")).unwrap();
        std::fs::create_dir_all(workdir.join("macos")).unwrap();
        std::fs::write(workdir.join("macos/packages.sh"), &modified).unwrap();

        let mut index = tr.repo().index().unwrap();
        index.remove_path(Path::new("brew.sh")).unwrap();
        index.add_path(Path::new("macos/packages.sh")).unwrap();
        let tree_oid = index.write_tree().unwrap();
        index.write().unwrap();

        let parent = tr.repo().find_commit(tr.tip("main")).unwrap();
        let tree = tr.repo().find_tree(tree_oid).unwrap();
        let sig = Signature::now("Tester", "tester@example.com").unwrap();
        let rename_oid = tr
            .repo()
            .commit(
                Some("refs/heads/main"),
                &sig,
                &sig,
                "rename brew to packages",
                &tree,
                &[&parent],
            )
            .unwrap();

        let diff = get_commit_diff(tr.path().to_str().unwrap(), &rename_oid.to_string()).unwrap();
        assert_eq!(
            diff.files.len(),
            1,
            "expected single rename delta, got {:?}",
            diff.files
        );
        let file = &diff.files[0];
        assert_eq!(file.kind, FileChangeKind::Renamed);
        assert_eq!(file.old_path.as_deref(), Some("brew.sh"));
        assert_eq!(file.new_path.as_deref(), Some("macos/packages.sh"));
        assert!(
            file.patch.contains("+line extra after rename"),
            "expected edit hunk in patch, got:\n{}",
            file.patch
        );
        assert!(
            !file.patch.contains("diff --git"),
            "patch should not include file headers"
        );
    }

    #[test]
    fn get_stash_list_returns_newest_first() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.stash("a.txt", "two\n", "first stash", None);
        tr.stash("a.txt", "three\n", "second stash", None);

        let stashes = get_stash_list(tr.path()).unwrap();
        let names: Vec<&str> = stashes.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["stash@{0}", "stash@{1}"]);
        assert_eq!(
            stashes[0].sha,
            tr.repo()
                .revparse_single("stash@{0}")
                .unwrap()
                .id()
                .to_string()
        );
        assert!(stashes[0].message.contains("second stash"));
        assert!(stashes[1].message.contains("first stash"));
    }

    #[test]
    fn classify_ref_recognizes_stash() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.stash("a.txt", "two\n", "wip", None);
        assert_eq!(
            classify_ref(tr.path(), "stash@{0}"),
            RefClassification::Stash
        );
    }

    #[test]
    fn commit_walker_on_stash_skips_internal_commits() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.commit_file("main", "a.txt", "two\n", "second");
        let stash_oid = tr.stash("a.txt", "three\n", "wip", Some(("new.txt", "hi\n")));

        let commits = collect(tr.repo(), CommitQueryOptions::for_branch("stash@{0}"));
        assert_eq!(commits[0].id, stash_oid.to_string());
        assert_eq!(messages(&commits[1..]), vec!["second", "base"]);
    }

    #[test]
    fn get_commit_diff_on_stash_includes_untracked_files() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        let stash_oid = tr.stash("a.txt", "two\n", "wip", Some(("new.txt", "hi\n")));

        let diff = get_commit_diff(tr.path().to_str().unwrap(), &stash_oid.to_string()).unwrap();
        assert!(diff.preamble.is_none());
        let paths: Vec<&str> = diff
            .files
            .iter()
            .filter_map(|f| f.new_path.as_deref())
            .collect();
        assert_eq!(paths, vec!["a.txt", "new.txt"]);
        assert_eq!(diff.files[1].kind, FileChangeKind::Added);
    }

    /// PNG signature plus the start of an IHDR chunk; the NUL bytes are enough
    /// for libgit2 to treat it as binary.
    fn png_bytes(width: u8) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0".to_vec();
        bytes.extend_from_slice(&[width, 0, 0, 0, 1]);
        bytes
    }

    fn single_file_diff(tr: &TestRepo, commit: Oid) -> FileChange {
        let diff = get_commit_diff(tr.path().to_str().unwrap(), &commit.to_string()).unwrap();
        assert_eq!(diff.files.len(), 1, "unexpected files: {:?}", diff.files);
        diff.files.into_iter().next().unwrap()
    }

    #[test]
    fn get_commit_diff_records_added_binary_image() {
        let mut tr = TestRepo::new();
        let commit = tr.commit_file("main", "logo.png", png_bytes(1), "add logo");

        let file = single_file_diff(&tr, commit);
        assert_eq!(file.kind, FileChangeKind::Added);
        assert!(file.binary);
        assert_eq!(file.old_oid, None);
        let blob = tr.repo().find_blob(file.new_oid.unwrap()).unwrap();
        assert_eq!(blob.content(), png_bytes(1).as_slice());
    }

    #[test]
    fn get_commit_diff_records_both_sides_of_modified_image() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "logo.png", png_bytes(1), "add logo");
        let commit = tr.commit_file("main", "logo.png", png_bytes(2), "resize logo");

        let file = single_file_diff(&tr, commit);
        assert_eq!(file.kind, FileChangeKind::Modified);
        assert!(file.binary);
        let (old, new) = (file.old_oid.unwrap(), file.new_oid.unwrap());
        assert_ne!(old, new);
        assert_eq!(tr.repo().find_blob(old).unwrap().content(), png_bytes(1));
        assert_eq!(tr.repo().find_blob(new).unwrap().content(), png_bytes(2));
    }

    #[test]
    fn get_commit_diff_pure_rename_keeps_same_blob() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "logo.png", png_bytes(1), "add logo");
        let commit = tr.rename_file("main", "logo.png", "brand.png", "rename logo");

        let file = single_file_diff(&tr, commit);
        assert_eq!(file.kind, FileChangeKind::Renamed);
        assert!(file.old_oid.is_some());
        assert_eq!(file.old_oid, file.new_oid);
    }

    #[test]
    fn get_commit_diff_treats_svg_as_text() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "icon.svg", "<svg width=\"1\"/>\n", "add icon");
        let commit = tr.commit_file("main", "icon.svg", "<svg width=\"2\"/>\n", "widen icon");

        let file = single_file_diff(&tr, commit);
        assert!(!file.binary);
        assert!(file.old_oid.is_some() && file.new_oid.is_some());
        assert!(file.patch.contains("+<svg width=\"2\"/>"), "{}", file.patch);
    }

    #[cfg(unix)]
    #[test]
    fn get_commit_diff_mode_change_keeps_same_blob() {
        use std::os::unix::fs::PermissionsExt;

        let mut tr = TestRepo::new();
        tr.commit_file("main", "logo.png", png_bytes(1), "add logo");
        let full = tr.path().join("logo.png");
        std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o755)).unwrap();
        let commit = tr.commit_file("main", "logo.png", png_bytes(1), "make logo executable");

        let file = single_file_diff(&tr, commit);
        assert_eq!(file.kind, FileChangeKind::Modified);
        assert!(file.old_oid.is_some());
        assert_eq!(file.old_oid, file.new_oid);
        assert_eq!(file.old_mode, FileMode::Blob);
        assert_eq!(file.new_mode, FileMode::BlobExecutable);
        // libgit2 still reports the unchanged content as differing binaries.
        assert!(file.binary);
        assert!(file.patch.starts_with("Binary files"), "{}", file.patch);
    }

    #[test]
    fn read_blob_returns_contents_within_limit() {
        let mut tr = TestRepo::new();
        let commit = tr.commit_file("main", "logo.png", png_bytes(1), "add logo");
        let oid = single_file_diff(&tr, commit).new_oid.unwrap();
        let size = png_bytes(1).len();

        assert_eq!(read_blob(tr.path(), oid, size).unwrap(), Some(png_bytes(1)));
        assert_eq!(read_blob(tr.path(), oid, size - 1).unwrap(), None);
    }

    #[test]
    fn validate_new_ref_name_rejects_empty_invalid_and_existing() {
        let mut tr = TestRepo::new();
        let tip = tr.commit("base");
        tr.lightweight_tag("v1", tip);

        assert!(validate_new_ref_name(tr.path(), NewRefKind::Branch, "").is_err());
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Branch, "a..b").is_err());
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Tag, "foo.lock").is_err());
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Branch, "main").is_err());
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Tag, "v1").is_err());
        // A tag name does not clash with a branch of the same name, and vice versa.
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Branch, "v1").is_ok());
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Tag, "main").is_ok());
        assert!(validate_new_ref_name(tr.path(), NewRefKind::Branch, "feature/x").is_ok());
    }

    #[test]
    fn create_branch_points_at_target_and_rejects_duplicates() {
        let mut tr = TestRepo::new();
        let first = tr.commit("first");
        tr.commit("second");

        create_branch(tr.path(), "topic", &first.to_string()).unwrap();
        assert_eq!(resolve_ref_sha(tr.path(), "topic"), Some(first.to_string()));
        assert!(create_branch(tr.path(), "topic", &first.to_string()).is_err());
    }

    #[test]
    fn create_tag_lightweight_and_annotated() {
        let mut tr = TestRepo::new();
        let tip = tr.commit("base");
        let mut config = tr.repo().config().unwrap();
        config.set_str("user.name", "Tester").unwrap();
        config.set_str("user.email", "tester@example.com").unwrap();

        create_tag(tr.path(), "light", &tip.to_string(), None).unwrap();
        create_tag(tr.path(), "annotated", &tip.to_string(), Some("Release")).unwrap();

        let light = tr.repo().find_reference("refs/tags/light").unwrap();
        assert_eq!(light.target(), Some(tip));
        let annotated = tr.repo().find_reference("refs/tags/annotated").unwrap();
        let tag = annotated.peel_to_tag().unwrap();
        assert_eq!(tag.message().unwrap(), Some("Release"));
        assert_eq!(tag.target_id(), tip);

        let tags = get_repo_tags(tr.path()).unwrap().by_commit;
        assert_eq!(
            tags.get(&tip.to_string()),
            Some(&vec!["annotated".to_string(), "light".to_string()])
        );
    }

    #[test]
    fn delete_branch_removes_branch_but_not_checked_out_one() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        tr.create_branch("topic", "main");
        tr.checkout("main");

        delete_branch(tr.path(), "topic").unwrap();
        assert!(tr.repo().find_reference("refs/heads/topic").is_err());
        assert!(delete_branch(tr.path(), "main").is_err());
    }

    #[test]
    fn delete_tag_removes_lightweight_and_annotated_tags() {
        let mut tr = TestRepo::new();
        let tip = tr.commit("base");
        tr.lightweight_tag("light", tip);
        tr.annotated_tag("annotated", tip, "Release");

        delete_tag(tr.path(), "light").unwrap();
        delete_tag(tr.path(), "annotated").unwrap();
        assert!(get_tag_list(tr.path()).unwrap().is_empty());
    }

    #[test]
    fn repo_tags_list_only_tags_that_lead_to_a_commit() {
        let mut tr = TestRepo::new();
        let tip = tr.commit("base");
        tr.lightweight_tag("light", tip);
        tr.annotated_tag("annotated", tip, "Release");
        let tree = tr.repo().find_commit(tip).unwrap().tree().unwrap();
        tr.repo()
            .tag_lightweight("tree", tree.as_object(), false)
            .unwrap();

        let tags = get_repo_tags(tr.path()).unwrap();
        let mut listed: Vec<&str> = tags.list.iter().map(|t| t.name.as_str()).collect();
        listed.sort();
        assert_eq!(listed, ["annotated", "light"]);
        assert_eq!(
            tags.by_commit.get(&tip.to_string()),
            Some(&vec!["annotated".to_string(), "light".to_string()])
        );
        // A tag of a tree still gets a chip entry, keyed by the tree.
        assert_eq!(
            tags.by_commit.get(&tree.id().to_string()),
            Some(&vec!["tree".to_string()])
        );
    }

    #[test]
    fn delete_stash_drops_entry_by_sha() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        let older = tr.stash("a.txt", "two\n", "first stash", None);
        let newer = tr.stash("a.txt", "three\n", "second stash", None);

        delete_stash(tr.path(), &older.to_string()).unwrap();
        let stashes = get_stash_list(tr.path()).unwrap();
        assert_eq!(stashes.len(), 1);
        assert_eq!(stashes[0].name, "stash@{0}");
        assert_eq!(stashes[0].sha, newer.to_string());
    }

    #[test]
    fn delete_stash_follows_shifted_indices() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        // `target` starts out as stash@{0} and becomes stash@{1}.
        let target = tr.stash("a.txt", "two\n", "target", None);
        let other = tr.stash("a.txt", "three\n", "pushed later", None);

        delete_stash(tr.path(), &target.to_string()).unwrap();
        let stashes = get_stash_list(tr.path()).unwrap();
        assert_eq!(stashes.len(), 1);
        assert_eq!(stashes[0].sha, other.to_string());
    }

    #[test]
    fn delete_stash_unknown_sha_is_error() {
        let mut tr = TestRepo::new();
        let tip = tr.commit_file("main", "a.txt", "one\n", "base");
        tr.stash("a.txt", "two\n", "stash", None);

        assert!(delete_stash(tr.path(), &tip.to_string()).is_err());
        assert_eq!(get_stash_list(tr.path()).unwrap().len(), 1);
    }

    #[test]
    fn is_branch_merged_into_head_detects_unmerged_commits() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        tr.create_branch("behind", "main");
        tr.commit("ahead on main");
        tr.create_branch("ahead", "main");
        tr.commit_on("ahead", "only on ahead");
        tr.checkout("main");

        assert!(is_branch_merged_into_head(tr.path(), "behind"));
        assert!(is_branch_merged_into_head(tr.path(), "main"));
        assert!(!is_branch_merged_into_head(tr.path(), "ahead"));
    }

    #[test]
    fn repo_state_fingerprint_is_stable_without_changes() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        let before = repo_state_fingerprint(tr.path()).unwrap();
        assert_eq!(repo_state_fingerprint(tr.path()).unwrap(), before);
    }

    #[test]
    fn repo_state_fingerprint_changes_with_refs() {
        let mut tr = TestRepo::new();
        let base = tr.commit_file("main", "a.txt", "one\n", "base");
        let mut last = repo_state_fingerprint(tr.path()).unwrap();
        let mut assert_changed = |tr: &TestRepo, what: &str| {
            let now = repo_state_fingerprint(tr.path()).unwrap();
            assert_ne!(now, last, "fingerprint unchanged after {what}");
            last = now;
        };

        tr.commit("next");
        assert_changed(&tr, "commit");
        tr.create_branch("feature/x", "main");
        assert_changed(&tr, "create branch");
        tr.lightweight_tag("v1", base);
        assert_changed(&tr, "create tag");
        tr.create_remote_ref("origin/main", base);
        assert_changed(&tr, "create remote ref");
        tr.checkout("feature/x");
        assert_changed(&tr, "checkout");
        tr.stash("a.txt", "two\n", "first stash", None);
        assert_changed(&tr, "stash");
        tr.stash("a.txt", "three\n", "second stash", None);
        assert_changed(&tr, "second stash");
        // Dropping an older entry leaves `refs/stash` itself untouched.
        tr.drop_stash(1);
        assert_changed(&tr, "drop older stash");
    }

    #[test]
    fn view_fingerprint_ignores_other_refs() {
        let mut tr = TestRepo::new();
        let base = tr.commit_file("main", "a.txt", "one\n", "base");
        tr.create_branch("other", "main");
        tr.checkout("main");
        let viewed = view_fingerprint(tr.path(), "main").unwrap();

        tr.create_branch("feature/x", "main");
        tr.lightweight_tag("v1", base);
        tr.create_remote_ref("origin/other", base);
        tr.stash("a.txt", "two\n", "a stash", None);
        tr.commit_file("other", "b.txt", "one\n", "on other");
        assert_eq!(view_fingerprint(tr.path(), "main").unwrap(), viewed);
    }

    #[test]
    fn view_fingerprint_changes_with_viewed_ref_and_head() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.create_branch("other", "main");
        tr.checkout("main");
        let before = view_fingerprint(tr.path(), "other").unwrap();

        tr.commit_file("other", "b.txt", "one\n", "on other");
        let moved = view_fingerprint(tr.path(), "other").unwrap();
        assert_ne!(moved, before, "viewed branch moved");

        // Checking out the viewed branch can add the uncommitted-changes row.
        tr.checkout("other");
        assert_ne!(view_fingerprint(tr.path(), "other").unwrap(), moved);
    }

    #[test]
    fn view_fingerprint_follows_renumbered_stash() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.stash("a.txt", "two\n", "viewed", None);
        let viewed = view_fingerprint(tr.path(), "stash@{0}").unwrap();

        tr.stash("a.txt", "three\n", "newer", None);
        assert_eq!(view_fingerprint(tr.path(), "stash@{1}").unwrap(), viewed);
        assert_ne!(view_fingerprint(tr.path(), "stash@{0}").unwrap(), viewed);
    }

    #[test]
    fn view_fingerprint_fails_for_missing_ref() {
        let mut tr = TestRepo::new();
        tr.commit("base");
        assert!(view_fingerprint(tr.path(), "gone").is_err());
    }

    fn worktree_file<'a>(diff: &'a CommitDiff, path: &str) -> &'a FileChange {
        diff.files
            .iter()
            .find(|f| f.new_path.as_deref() == Some(path))
            .unwrap_or_else(|| panic!("no change for {path} in {:?}", diff.files))
    }

    #[test]
    fn worktree_changes_detected_only_for_checked_out_ref() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.create_branch("other", "main");
        tr.checkout("main");
        assert!(!ref_has_worktree_changes(tr.path(), "main"), "clean tree");

        std::fs::write(tr.path().join("a.txt"), "two\n").unwrap();
        assert!(ref_has_worktree_changes(tr.path(), "main"));
        assert!(ref_has_worktree_changes(tr.path(), "HEAD"));
        assert!(!ref_has_worktree_changes(tr.path(), "other"));
    }

    #[test]
    fn worktree_changes_include_untracked_files() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.checkout("main");
        std::fs::write(tr.path().join("new.txt"), "hello\n").unwrap();
        assert!(ref_has_worktree_changes(tr.path(), "main"));
    }

    #[test]
    fn repo_without_commits_lists_no_commits() {
        let tr = TestRepo::new();
        let mut walker =
            CommitWalker::new(tr.repo(), CommitQueryOptions::for_branch("HEAD")).unwrap();
        let (commits, done) = walker.next_page(10, None).unwrap();
        assert!(commits.is_empty());
        assert!(done);
    }

    #[test]
    fn repo_without_commits_shows_worktree_changes() {
        let tr = TestRepo::new();
        assert!(!ref_has_worktree_changes(tr.path(), "HEAD"), "empty tree");

        std::fs::write(tr.path().join("staged.txt"), "one\n").unwrap();
        let mut index = tr.repo().index().unwrap();
        index.add_path(Path::new("staged.txt")).unwrap();
        index.write().unwrap();
        std::fs::write(tr.path().join("new.txt"), "two\n").unwrap();

        assert_eq!(default_branch_ref(tr.path()), "HEAD");
        assert!(ref_has_worktree_changes(tr.path(), "HEAD"));
        let diff = get_worktree_diff(tr.path().to_str().unwrap()).unwrap();
        assert_eq!(diff.files.len(), 2, "got {:?}", diff.files);
        for (file, line) in [("staged.txt", "+one"), ("new.txt", "+two")] {
            let change = worktree_file(&diff, file);
            assert_eq!(change.kind, FileChangeKind::Added);
            assert!(change.patch.contains(line), "{}", change.patch);
        }
    }

    #[test]
    fn worktree_diff_combines_staged_unstaged_and_untracked() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        tr.commit_file("main", "b.txt", "bee\n", "second");
        tr.checkout("main");

        // Unstaged edit, staged edit, and a new untracked file in a new dir.
        std::fs::write(tr.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(tr.path().join("b.txt"), "bee\nstaged\n").unwrap();
        let mut index = tr.repo().index().unwrap();
        index.add_path(Path::new("b.txt")).unwrap();
        index.write().unwrap();
        std::fs::create_dir(tr.path().join("dir")).unwrap();
        std::fs::write(tr.path().join("dir/new.txt"), "fresh\n").unwrap();

        let diff = get_worktree_diff(tr.path().to_str().unwrap()).unwrap();
        assert!(diff.worktree);
        assert_eq!(diff.files.len(), 3, "got {:?}", diff.files);

        let a = worktree_file(&diff, "a.txt");
        assert_eq!(a.kind, FileChangeKind::Modified);
        assert!(a.patch.contains("+two"), "{}", a.patch);

        let b = worktree_file(&diff, "b.txt");
        assert_eq!(b.kind, FileChangeKind::Modified);
        assert!(b.patch.contains("+staged"), "{}", b.patch);

        let new = worktree_file(&diff, "dir/new.txt");
        assert_eq!(new.kind, FileChangeKind::Added);
        assert!(new.patch.contains("+fresh"), "{}", new.patch);
        assert_eq!(
            new.new_oid,
            Some(Oid::hash_object(ObjectType::Blob, b"fresh\n").unwrap())
        );
    }

    #[test]
    fn range_diff_can_end_at_the_working_tree() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        let second = tr.commit_file("main", "a.txt", "one\ntwo\n", "second");
        tr.checkout("main");
        std::fs::write(tr.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let diff = get_range_diff(
            tr.path().to_str().unwrap(),
            &second.to_string(),
            WORKTREE_ID,
        )
        .unwrap();
        let a = worktree_file(&diff, "a.txt");
        assert!(
            a.patch.contains("+two") && a.patch.contains("+three"),
            "{}",
            a.patch
        );
        assert!(diff.worktree);
    }

    #[test]
    fn read_worktree_file_respects_size_limit() {
        let mut tr = TestRepo::new();
        tr.commit_file("main", "a.txt", "one\n", "base");
        std::fs::write(tr.path().join("img.png"), png_bytes(3)).unwrap();
        let size = png_bytes(3).len();

        assert_eq!(
            read_worktree_file(tr.path(), "img.png", size).unwrap(),
            Some(png_bytes(3))
        );
        assert_eq!(
            read_worktree_file(tr.path(), "img.png", size - 1).unwrap(),
            None
        );
        assert!(read_worktree_file(tr.path(), "missing.png", size).is_err());
    }
}
