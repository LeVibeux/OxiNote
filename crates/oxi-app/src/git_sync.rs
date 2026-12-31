//! Source control of the vault: changed files, commit graph, and exchanges
//! with an optional remote (fetch / pull / push), like the "Source control"
//! view of the "Obsidian Git" plugin.
//!
//! Built on [`crate::git_backup`] (same `git` sub-processes on background
//! threads, same message channel). No egui code here: see `ui/git_tree.rs`.
//!
//! Nothing touches the network unless the user asks for it, a push is never
//! forced, and a pull that conflicts is cancelled as a whole.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use oxi_core::NotePath;

use crate::git_backup::{
    BackupOutcome, GitError, Msg, Out, RepoInfo, backup, identity_cfg, run, run_ok,
};
use crate::state::{AppState, OpenIn};

/// Commits shown in the graph.
pub const MAX_COMMITS: usize = 300;
/// Delay between two refreshes while the panel is visible.
const REFRESH_SECS: f64 = 3.0;

// ---------------------------------------------------------------------------
// Changed files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

impl ChangeKind {
    pub fn letter(self) -> &'static str {
        match self {
            ChangeKind::Added => "A",
            ChangeKind::Modified => "M",
            ChangeKind::Deleted => "D",
            ChangeKind::Renamed => "R",
            ChangeKind::Untracked => "U",
            ChangeKind::Conflict => "!",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ChangeKind::Added => "ajouté",
            ChangeKind::Modified => "modifié",
            ChangeKind::Deleted => "supprimé",
            ChangeKind::Renamed => "renommé",
            ChangeKind::Untracked => "nouveau",
            ChangeKind::Conflict => "en conflit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Path relative to the vault, or to the repository when the file is
    /// outside the vault.
    pub path: String,
    pub kind: ChangeKind,
    pub in_vault: bool,
}

impl FileChange {
    fn new(repo_path: &str, kind: ChangeKind, prefix: &str) -> Self {
        let inside = repo_path.strip_prefix(prefix);
        Self {
            path: inside.unwrap_or(repo_path).to_string(),
            kind,
            in_vault: inside.is_some(),
        }
    }
}

/// Parse `git status --porcelain -z`.
fn parse_status(text: &str, prefix: &str) -> Vec<FileChange> {
    let mut out = Vec::new();
    let mut it = text.split('\0');
    while let Some(entry) = it.next() {
        let (Some(xy), Some(path)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        if xy.contains(['R', 'C']) {
            // The next field is the old path.
            it.next();
        }
        let kind = match xy {
            "??" => ChangeKind::Untracked,
            "AA" | "DD" => ChangeKind::Conflict,
            _ if xy.contains('U') => ChangeKind::Conflict,
            _ if xy.contains('D') => ChangeKind::Deleted,
            _ if xy.contains('R') => ChangeKind::Renamed,
            _ if xy.contains(['A', 'C']) => ChangeKind::Added,
            _ => ChangeKind::Modified,
        };
        out.push(FileChange::new(path, kind, prefix));
    }
    out
}

/// Parse `--name-status -z` (`git diff`, `git diff-tree`).
fn parse_name_status(text: &str, prefix: &str) -> Vec<FileChange> {
    let mut out = Vec::new();
    let mut it = text.split('\0').filter(|s| !s.is_empty());
    while let (Some(code), Some(path)) = (it.next(), it.next()) {
        let (kind, path) = match code.as_bytes()[0] {
            b'A' => (ChangeKind::Added, path),
            b'D' => (ChangeKind::Deleted, path),
            b'R' => (ChangeKind::Renamed, it.next().unwrap_or(path)),
            b'C' => (ChangeKind::Added, it.next().unwrap_or(path)),
            b'U' => (ChangeKind::Conflict, path),
            _ => (ChangeKind::Modified, path),
        };
        out.push(FileChange::new(path, kind, prefix));
    }
    out
}

/// A line of the file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRow {
    Dir {
        depth: usize,
        name: String,
        path: String,
        files: usize,
    },
    File {
        depth: usize,
        name: String,
        /// Index in the list given to [`file_tree`].
        index: usize,
    },
}

/// Turn a flat list of files into the visible lines of a tree: folders
/// first, without the contents of the folders for which `collapsed` is true.
pub fn file_tree(files: &[FileChange], collapsed: impl Fn(&str) -> bool) -> Vec<TreeRow> {
    #[derive(Default)]
    struct Dir {
        dirs: BTreeMap<String, Dir>,
        files: Vec<(String, usize)>,
        count: usize,
    }
    fn walk(
        dir: &Dir,
        base: &str,
        depth: usize,
        collapsed: &impl Fn(&str) -> bool,
        out: &mut Vec<TreeRow>,
    ) {
        for (name, d) in &dir.dirs {
            let path = format!("{base}{name}");
            let open = !collapsed(&path);
            let below = format!("{path}/");
            out.push(TreeRow::Dir {
                depth,
                name: name.clone(),
                path,
                files: d.count,
            });
            if open {
                walk(d, &below, depth + 1, collapsed, out);
            }
        }
        for (name, index) in &dir.files {
            out.push(TreeRow::File {
                depth,
                name: name.clone(),
                index: *index,
            });
        }
    }
    let mut root = Dir::default();
    for (i, f) in files.iter().enumerate() {
        let (folders, name) = f.path.rsplit_once('/').unwrap_or(("", &f.path));
        let mut dir = &mut root;
        for part in folders.split('/').filter(|p| !p.is_empty()) {
            dir = dir.dirs.entry(part.to_string()).or_default();
            dir.count += 1;
        }
        dir.files.push((name.to_string(), i));
    }
    let mut out = Vec::new();
    walk(&root, "", 0, &collapsed, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Commit graph
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// The checked-out branch.
    Head,
    Branch,
    Remote,
    Tag,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphCommit {
    pub sha: String,
    pub parents: Vec<String>,
    pub time: i64,
    pub author: String,
    pub subject: String,
    pub refs: Vec<(RefKind, String)>,
}

impl GraphCommit {
    pub fn short(&self) -> &str {
        self.sha.get(..7).unwrap_or(&self.sha)
    }
}

/// Parse `%D` as printed with `--decorate=full`.
fn parse_refs(text: &str) -> Vec<(RefKind, String)> {
    let mut out = Vec::new();
    for r in text.split(", ").filter(|r| !r.is_empty()) {
        let found = if let Some(b) = r.strip_prefix("HEAD -> refs/heads/") {
            (RefKind::Head, b)
        } else if r == "HEAD" {
            (RefKind::Head, "HEAD")
        } else if let Some(b) = r.strip_prefix("refs/heads/") {
            (RefKind::Branch, b)
        } else if let Some(t) = r.strip_prefix("tag: refs/tags/") {
            (RefKind::Tag, t)
        } else if let Some(b) = r.strip_prefix("refs/remotes/") {
            if b.ends_with("/HEAD") {
                continue;
            }
            (RefKind::Remote, b)
        } else {
            continue;
        };
        out.push((found.0, found.1.to_string()));
    }
    out
}

fn parse_graph_log(text: &str) -> Vec<GraphCommit> {
    text.split('\u{1e}')
        .filter_map(|record| {
            let mut f = record.trim_end().splitn(6, '\u{1f}');
            Some(GraphCommit {
                sha: f.next().filter(|s| !s.is_empty())?.to_string(),
                parents: f.next()?.split_whitespace().map(str::to_string).collect(),
                time: f.next()?.parse().unwrap_or(0),
                author: f.next()?.to_string(),
                refs: parse_refs(f.next()?),
                subject: f.next().unwrap_or("").to_string(),
            })
        })
        .collect()
}

/// Drawing of one commit: its lane, and the line segments `(from, to)`
/// between lanes in the half above the dot and in the half below it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphRow {
    pub lane: usize,
    pub above: Vec<(usize, usize)>,
    pub below: Vec<(usize, usize)>,
}

/// Assign lanes to commits listed children first (`--topo-order`).
pub fn layout(commits: &[GraphCommit]) -> Vec<GraphRow> {
    // The commit each lane is waiting for.
    let mut lanes: Vec<Option<&str>> = Vec::new();
    let mut rows = Vec::with_capacity(commits.len());
    for c in commits {
        let lane = lanes
            .iter()
            .position(|l| *l == Some(c.sha.as_str()))
            .unwrap_or_else(|| free_lane(&mut lanes));
        let mut row = GraphRow {
            lane,
            ..GraphRow::default()
        };
        for (i, slot) in lanes.iter_mut().enumerate() {
            match *slot {
                Some(sha) if sha == c.sha => {
                    row.above.push((i, lane));
                    *slot = None;
                }
                Some(_) => {
                    row.above.push((i, i));
                    row.below.push((i, i));
                }
                None => {}
            }
        }
        for (n, p) in c.parents.iter().enumerate() {
            // A branch keeps its lane down to the commit it started from.
            let to = if n == 0 {
                lane
            } else {
                lanes
                    .iter()
                    .position(|l| *l == Some(p.as_str()))
                    .unwrap_or_else(|| free_lane(&mut lanes))
            };
            lanes[to] = Some(p);
            row.below.push((lane, to));
        }
        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }
        rows.push(row);
    }
    rows
}

fn free_lane(lanes: &mut Vec<Option<&str>>) -> usize {
    lanes.iter().position(Option::is_none).unwrap_or_else(|| {
        lanes.push(None);
        lanes.len() - 1
    })
}

// ---------------------------------------------------------------------------
// Remote
// ---------------------------------------------------------------------------

/// Where the current branch is pushed to and pulled from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Remote {
    /// Current branch; `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Name of the remote (`origin`); `None` for a local-only repository.
    pub name: Option<String>,
    /// Branch on the remote.
    pub remote_branch: String,
    /// The upstream is recorded in the git config.
    pub has_upstream: bool,
    /// `refs/remotes/...`, when the remote branch is known locally.
    pub tracking: Option<String>,
}

impl Remote {
    /// `origin/main`.
    pub fn label(&self) -> Option<String> {
        let name = self.name.as_ref()?;
        Some(format!("{name}/{}", self.remote_branch))
    }
}

/// First line of the output of a successful command.
fn query(vault: &Path, args: &[&str]) -> Option<String> {
    let out = run(vault, &[], args, None).ok().filter(|o| o.ok)?;
    let line = out.text().lines().next()?.trim().to_string();
    (!line.is_empty()).then_some(line)
}

pub fn remote_of(vault: &Path) -> Result<Remote, GitError> {
    let names = run_ok(vault, &[], &["remote"])?.text();
    let names: Vec<&str> = names.lines().map(str::trim).collect();
    let Some(branch) = query(vault, &["symbolic-ref", "--short", "-q", "HEAD"]) else {
        return Ok(Remote {
            name: names.first().map(|s| s.to_string()),
            ..Remote::default()
        });
    };
    let configured = query(
        vault,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )
    .filter(|r| names.contains(&r.as_str()));
    let merge = query(
        vault,
        &["config", "--get", &format!("branch.{branch}.merge")],
    );
    let (name, remote_branch, has_upstream) = match (configured, merge) {
        (Some(r), Some(m)) => {
            let m = m.strip_prefix("refs/heads/").unwrap_or(&m).to_string();
            (Some(r), m, true)
        }
        _ => {
            let r = if names.contains(&"origin") {
                Some("origin")
            } else {
                names.first().copied()
            };
            (r.map(str::to_string), branch.clone(), false)
        }
    };
    let tracking = name
        .as_ref()
        .map(|n| format!("refs/remotes/{n}/{remote_branch}"))
        .filter(|r| query(vault, &["rev-parse", "--verify", "-q", r]).is_some());
    Ok(Remote {
        branch: Some(branch),
        name,
        remote_branch,
        has_upstream,
        tracking,
    })
}

fn has_commits(vault: &Path) -> bool {
    query(vault, &["rev-parse", "--verify", "-q", "HEAD"]).is_some()
}

fn rev_list(vault: &Path, args: &[&str]) -> Result<HashSet<String>, GitError> {
    let mut all = vec!["rev-list"];
    all.extend(args);
    let out = run_ok(vault, &[], &all)?;
    Ok(out.text().lines().map(str::to_string).collect())
}

/// Commits a push would send.
fn outgoing(vault: &Path, remote: &Remote) -> Result<HashSet<String>, GitError> {
    match (&remote.name, &remote.tracking) {
        _ if !has_commits(vault) => Ok(HashSet::new()),
        (None, _) => Ok(HashSet::new()),
        (_, Some(t)) => rev_list(vault, &["HEAD", "--not", t]),
        (Some(name), None) => rev_list(vault, &["HEAD", "--not", &format!("--remotes={name}")]),
    }
}

/// Commits a pull would bring.
fn incoming(vault: &Path, remote: &Remote) -> Result<HashSet<String>, GitError> {
    match &remote.tracking {
        None => Ok(HashSet::new()),
        Some(t) if has_commits(vault) => rev_list(vault, &[t, "--not", "HEAD"]),
        Some(t) => rev_list(vault, &[t]),
    }
}

/// Everything the panel shows, read in one go.
#[derive(Debug, Default)]
pub struct Snapshot {
    pub remote: Remote,
    /// Files changed since the last commit.
    pub changes: Vec<FileChange>,
    /// Commits to push and the files they change.
    pub outgoing: HashSet<String>,
    pub outgoing_files: Vec<FileChange>,
    /// Commits to pull (known since the last fetch) and their files.
    pub incoming: HashSet<String>,
    pub incoming_files: Vec<FileChange>,
    pub commits: Vec<GraphCommit>,
    pub rows: Vec<GraphRow>,
}

pub fn snapshot(vault: &Path, info: &RepoInfo) -> Result<Snapshot, GitError> {
    let prefix = &info.prefix;
    let status = run_ok(
        vault,
        &[],
        &["status", "--porcelain", "-z", "-uall", "--", "."],
    )?;
    let changes = parse_status(&status.text(), prefix);
    let remote = remote_of(vault)?;
    let out = outgoing(vault, &remote)?;
    let inc = incoming(vault, &remote)?;
    // `a...b`: what changed on the side of `b` since the common ancestor.
    // Fails without one (unrelated histories): no file list then.
    let side = |range: String| {
        run(
            vault,
            &[],
            &["diff", "--name-status", "-z", "-M", &range, "--"],
            None,
        )
        .ok()
        .filter(|o| o.ok)
        .map(|o| parse_name_status(&o.text(), prefix))
        .unwrap_or_default()
    };
    let (mut outgoing_files, mut incoming_files) = (Vec::new(), Vec::new());
    if let Some(t) = &remote.tracking {
        if !out.is_empty() {
            outgoing_files = side(format!("{t}...HEAD"));
        }
        if !inc.is_empty() {
            incoming_files = side(format!("HEAD...{t}"));
        }
    }
    let n = format!("-n{MAX_COMMITS}");
    let mut args = vec![
        "log",
        "--topo-order",
        "--no-show-signature",
        "--decorate=full",
        "--format=%x1e%H%x1f%P%x1f%ct%x1f%an%x1f%D%x1f%s",
        &n,
        "--branches",
        "--remotes",
        "--tags",
    ];
    if has_commits(vault) {
        args.push("HEAD");
    }
    let commits = parse_graph_log(&run_ok(vault, &[], &args)?.text());
    let rows = layout(&commits);
    Ok(Snapshot {
        remote,
        changes,
        outgoing: out,
        outgoing_files,
        incoming: inc,
        incoming_files,
        commits,
        rows,
    })
}

/// Files changed by a commit (compared with its first parent).
pub fn commit_files(
    vault: &Path,
    info: &RepoInfo,
    sha: &str,
    parent: Option<&str>,
) -> Result<Vec<FileChange>, GitError> {
    let mut args = vec!["diff-tree", "-r", "-M", "--no-commit-id", "--name-status"];
    args.push("-z");
    match parent {
        Some(p) => args.extend([p, sha]),
        None => args.extend(["--root", sha]),
    }
    let out = run_ok(vault, &[], &args)?;
    Ok(parse_name_status(&out.text(), &info.prefix))
}

// ---------------------------------------------------------------------------
// Fetch, pull, push
// ---------------------------------------------------------------------------

/// Run a command that talks to the remote. There is no terminal to answer
/// questions: it must fail instead of waiting for ever.
fn run_remote(vault: &Path, args: &[&str]) -> Result<Out, GitError> {
    let mut cfg = vec![
        "http.lowSpeedLimit=1000".to_string(),
        "http.lowSpeedTime=30".to_string(),
    ];
    let custom_ssh = ["GIT_SSH_COMMAND", "GIT_SSH", "SSH_ASKPASS"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
        || query(vault, &["config", "--get", "core.sshCommand"]).is_some();
    if !custom_ssh {
        cfg.push("core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=15".into());
    }
    let out = run(vault, &cfg, args, None)?;
    if out.ok {
        Ok(out)
    } else {
        Err(GitError::Failed(explain(&out.message())))
    }
}

/// A hint in front of the usual errors of git, which is kept below it.
fn explain(message: &str) -> String {
    let has = |needles: &[&str]| needles.iter().any(|n| message.contains(n));
    let hint = if has(&["non-fast-forward", "fetch first"]) {
        "Le distant a des commits que tu n'as pas : fais d'abord un pull."
    } else if has(&["unrelated histories"]) {
        "Le dépôt distant a un historique sans rapport avec ce vault. Utilise un dépôt distant vide."
    } else if has(&["would be overwritten by merge", "local changes"]) {
        "Des modifications locales seraient écrasées : fais d'abord un commit."
    } else if has(&["Host key verification failed"]) {
        "Serveur SSH inconnu : connecte-toi une première fois dans un terminal (ssh -T git@github.com)."
    } else if has(&[
        "could not read Username",
        "could not read Password",
        "Authentication failed",
        "Permission denied (publickey",
    ]) {
        "Authentification refusée : configure une clé SSH ou un gestionnaire d'identifiants Git."
    } else if has(&["Could not resolve host", "Could not resolve hostname"]) {
        "Serveur introuvable : vérifie la connexion et l'adresse du dépôt distant."
    } else {
        return message.to_string();
    };
    format!("{hint}\n{message}")
}

/// The current branch and its remote, or why there is nothing to talk to.
fn require_remote(vault: &Path) -> Result<(Remote, String), GitError> {
    let remote = remote_of(vault)?;
    if remote.branch.is_none() {
        return Err(GitError::Failed(
            "Aucune branche active (HEAD détachée).".into(),
        ));
    }
    let Some(name) = remote.name.clone() else {
        return Err(GitError::Failed("Aucun dépôt distant configuré.".into()));
    };
    Ok((remote, name))
}

fn merge_in_progress(vault: &Path) -> bool {
    query(vault, &["rev-parse", "--verify", "-q", "MERGE_HEAD"]).is_some()
}

fn refuse_during_merge(vault: &Path) -> Result<(), GitError> {
    if merge_in_progress(vault) {
        return Err(GitError::Failed(
            "Une fusion est déjà en cours dans ce dépôt : termine-la d'abord.".into(),
        ));
    }
    Ok(())
}

/// `git fetch`: learn what the remote has, change no file.
pub fn fetch(vault: &Path) -> Result<usize, GitError> {
    let (_, name) = require_remote(vault)?;
    run_remote(vault, &["fetch", "-q", &name])?;
    Ok(incoming(vault, &remote_of(vault)?)?.len())
}

/// Fetch, then merge the remote branch. Returns the number of commits
/// received. On a conflict the merge is cancelled: the vault is left as it
/// was before the pull.
pub fn pull(vault: &Path) -> Result<usize, GitError> {
    refuse_during_merge(vault)?;
    let n = fetch(vault)?;
    let remote = remote_of(vault)?;
    let (Some(tracking), true) = (&remote.tracking, n > 0) else {
        return Ok(0);
    };
    // An autostash that conflicts would leave markers in the notes.
    let mut cfg = identity_cfg(vault);
    cfg.push("merge.autoStash=false".into());
    let out = run(
        vault,
        &cfg,
        &["merge", "-q", "--ff", "--no-edit", tracking],
        None,
    )?;
    if out.ok {
        return Ok(n);
    }
    if !merge_in_progress(vault) {
        if out.stderr.contains("index.lock") {
            return Err(GitError::Locked);
        }
        return Err(GitError::Failed(explain(&out.message())));
    }
    let files = run_ok(
        vault,
        &[],
        &["diff", "--name-only", "--diff-filter=U", "-z"],
    )
    .map(|o| {
        let text = o.text();
        let names: Vec<&str> = text.split('\0').filter(|s| !s.is_empty()).collect();
        names.join(", ")
    })
    .unwrap_or_default();
    run_ok(vault, &[], &["merge", "--abort"])?;
    if files.is_empty() {
        return Err(GitError::Failed(out.message()));
    }
    Err(GitError::Failed(format!(
        "Conflit entre tes modifications et celles du distant : {files}. Le pull a été annulé, \
         tes notes sont intactes. Fusionne ces fichiers avec un outil Git, puis réessaie."
    )))
}

/// Push the current branch (never forced). Returns the number of commits
/// sent.
pub fn push(vault: &Path) -> Result<usize, GitError> {
    let (remote, name) = require_remote(vault)?;
    if !has_commits(vault) {
        return Err(GitError::Failed("Aucun commit à envoyer.".into()));
    }
    let n = outgoing(vault, &remote)?.len();
    if n == 0 && remote.tracking.is_some() && remote.has_upstream {
        return Ok(0);
    }
    let target = format!("HEAD:refs/heads/{}", remote.remote_branch);
    let mut args = vec!["push", "-q"];
    if !remote.has_upstream {
        args.push("-u");
    }
    args.extend([name.as_str(), target.as_str()]);
    run_remote(vault, &args)?;
    Ok(n)
}

pub fn add_remote(vault: &Path, url: &str) -> Result<(), GitError> {
    run_ok(vault, &[], &["remote", "add", "--", "origin", url]).map(|_| ())
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOp {
    Fetch,
    Pull,
    Push,
    /// Commit, pull, then push.
    Sync,
}

impl SyncOp {
    pub fn progress(self) -> &'static str {
        match self {
            SyncOp::Fetch => "Vérification du distant…",
            SyncOp::Pull => "Pull en cours…",
            SyncOp::Push => "Push en cours…",
            SyncOp::Sync => "Synchronisation…",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub committed: usize,
    pub received: usize,
    pub sent: usize,
}

fn execute(
    op: SyncOp,
    vault: &Path,
    info: &RepoInfo,
    template: &str,
) -> Result<SyncReport, GitError> {
    let mut r = SyncReport::default();
    match op {
        SyncOp::Fetch => r.received = fetch(vault)?,
        SyncOp::Pull => r.received = pull(vault)?,
        SyncOp::Push => r.sent = push(vault)?,
        SyncOp::Sync => {
            require_remote(vault)?;
            refuse_during_merge(vault)?;
            if let BackupOutcome::Committed { files, .. } = backup(vault, info, template)? {
                r.committed = files;
            }
            r.received = pull(vault)?;
            r.sent = push(vault)?;
        }
    }
    Ok(r)
}

fn describe(op: SyncOp, r: SyncReport) -> String {
    match op {
        SyncOp::Fetch if r.received == 0 => "Rien de nouveau sur le distant.".into(),
        SyncOp::Fetch => format!("{} commit(s) à recevoir.", r.received),
        SyncOp::Pull if r.received == 0 => "Déjà à jour.".into(),
        SyncOp::Pull => format!("Pull : {} commit(s) reçu(s).", r.received),
        SyncOp::Push if r.sent == 0 => "Rien à envoyer.".into(),
        SyncOp::Push => format!("Push : {} commit(s) envoyé(s).", r.sent),
        SyncOp::Sync => format!(
            "Synchronisé : {} commit(s) reçu(s), {} envoyé(s).",
            r.received, r.sent
        ),
    }
}

/// State of the source control panel.
#[derive(Default)]
pub struct SyncState {
    pub snap: Option<Arc<Snapshot>>,
    loading: bool,
    /// Time and history stamp of the last request.
    asked: Option<(f64, u64)>,
    /// Exchange with the remote in progress.
    pub op: Option<SyncOp>,
    /// Last failure, shown until the next success.
    pub error: Option<String>,
    /// Commit message being typed (empty: the template of the settings).
    pub message: String,
    pub remote_url: String,
    /// Commit unfolded in the graph.
    pub selected: Option<String>,
    /// Files of the commits already unfolded (`None`: loading).
    pub files: HashMap<String, Option<Vec<FileChange>>>,
    /// Folded folders, as `section:path`.
    pub collapsed: HashSet<String>,
}

pub(crate) enum SyncMsg {
    Snapshot(Result<Arc<Snapshot>, GitError>),
    CommitFiles(String, Result<Vec<FileChange>, GitError>),
    Done(SyncOp, Result<SyncReport, GitError>),
    RemoteAdded(Result<(), GitError>),
}

impl AppState {
    /// Keep the panel's data fresh (called while the panel is visible).
    pub fn git_request_snapshot(&mut self) {
        let (Some(root), Some(info)) = (self.vault.root(), self.git.repo.clone()) else {
            return;
        };
        let stamp = self.git.stamp();
        let fresh = self
            .git
            .sync
            .asked
            .is_some_and(|(t, s)| s == stamp && self.now - t < REFRESH_SECS);
        if fresh || self.git.sync.loading || self.git.sync.op.is_some() {
            return;
        }
        self.git.sync.loading = true;
        self.git.sync.asked = Some((self.now, stamp));
        self.git
            .spawn(move || Msg::Sync(SyncMsg::Snapshot(snapshot(&root, &info).map(Arc::new))));
    }

    /// Unfold (or fold) a commit of the graph.
    pub fn git_toggle_commit(&mut self, commit: &GraphCommit) {
        let sync = &mut self.git.sync;
        if sync.selected.as_ref() == Some(&commit.sha) {
            sync.selected = None;
            return;
        }
        sync.selected = Some(commit.sha.clone());
        if sync.files.contains_key(&commit.sha) {
            return;
        }
        let (Some(root), Some(info)) = (self.vault.root(), self.git.repo.clone()) else {
            return;
        };
        self.git.sync.files.insert(commit.sha.clone(), None);
        let (sha, parent) = (commit.sha.clone(), commit.parents.first().cloned());
        self.git.spawn(move || {
            let files = commit_files(&root, &info, &sha, parent.as_deref());
            Msg::Sync(SyncMsg::CommitFiles(sha, files))
        });
    }

    /// Start an exchange with the remote.
    pub fn git_sync(&mut self, op: SyncOp) {
        let (Some(root), Some(info), true) =
            (self.vault.root(), self.git.repo.clone(), self.git.usable())
        else {
            self.info(
                "Le vault n'est pas un dépôt Git : initialise-le dans Réglages > Sauvegarde (Git).",
            );
            return;
        };
        if self.git.is_busy() {
            self.info("Une opération Git est déjà en cours.");
            return;
        }
        // A pull rewrites files: what is being edited goes to disk first.
        if matches!(op, SyncOp::Pull | SyncOp::Sync) && !self.save_all() {
            self.error("Git : une note n'a pas pu être enregistrée, opération annulée.");
            return;
        }
        self.git.sync.op = Some(op);
        self.git.sync.error = None;
        let template = self.git.commit_template();
        self.git
            .spawn(move || Msg::Sync(SyncMsg::Done(op, execute(op, &root, &info, &template))));
    }

    pub fn git_add_remote(&mut self) {
        let url = self.git.sync.remote_url.trim().to_string();
        let Some(root) = self.vault.root().filter(|_| !url.is_empty()) else {
            return;
        };
        self.git
            .spawn(move || Msg::Sync(SyncMsg::RemoteAdded(add_remote(&root, &url))));
    }

    /// "Git : ouvrir le contrôle de source".
    pub fn git_open_source_control(&mut self) {
        self.settings.left_open = true;
        self.settings.left_pane = crate::settings::LeftPane::Git;
    }

    /// Open a file of the panel; with `diff`, also its history, at commit
    /// `sha` or else compared with the last commit.
    pub fn git_open_file(&mut self, file: &FileChange, diff: bool, sha: Option<&str>) {
        let path = NotePath::new(&file.path)
            .ok()
            .filter(|p| file.in_vault && self.files.contains(p));
        let Some(path) = path else {
            self.info(format!(
                "« {} » ne peut pas être ouvert dans le vault.",
                file.path
            ));
            return;
        };
        self.open(&path, OpenIn::CurrentTab);
        if diff {
            self.git_open_history();
            self.git_show_version(&path, sha);
        }
    }

    pub(crate) fn git_handle_sync(&mut self, msg: SyncMsg) {
        match msg {
            SyncMsg::Snapshot(res) => {
                self.git.sync.loading = false;
                match res {
                    Ok(s) => {
                        self.git.changes = Some(s.changes.len());
                        self.git.sync.snap = Some(s);
                    }
                    Err(GitError::Locked) => {}
                    Err(e) => self.git.sync.error = Some(e.to_string()),
                }
            }
            SyncMsg::CommitFiles(sha, res) => match res {
                Ok(files) => {
                    self.git.sync.files.insert(sha, Some(files));
                }
                Err(e) => {
                    self.git.sync.files.remove(&sha);
                    self.git.sync.selected = None;
                    self.error(format!("Git : {e}"));
                }
            },
            SyncMsg::Done(op, res) => {
                self.git.sync.op = None;
                // Even a failed sync may have committed or received.
                self.git.touch();
                self.git.refresh_status(self.now);
                match res {
                    Ok(r) => {
                        if op == SyncOp::Sync {
                            self.git.sync.message.clear();
                        }
                        if r.committed > 0 {
                            self.git.last_commit = Some(crate::git_backup::unix_now());
                        }
                        self.info(format!("Git : {}", describe(op, r)));
                    }
                    Err(e) => {
                        self.git.sync.error = Some(e.to_string());
                        self.error(format!("Git : {e}"));
                    }
                }
            }
            SyncMsg::RemoteAdded(res) => {
                self.git.touch();
                match res {
                    Ok(()) => {
                        self.git.sync.remote_url.clear();
                        self.git.sync.error = None;
                        self.info("Dépôt distant ajouté.");
                    }
                    Err(e) => self.git.sync.error = Some(e.to_string()),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests (real repositories, a bare folder as the remote: no network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_backup::{detect_repo, git_version, init_repo};

    fn commit(sha: &str, parents: &[&str]) -> GraphCommit {
        GraphCommit {
            sha: sha.into(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            time: 0,
            author: String::new(),
            subject: String::new(),
            refs: Vec::new(),
        }
    }

    fn change(path: &str) -> FileChange {
        FileChange::new(path, ChangeKind::Modified, "")
    }

    #[test]
    fn status_parsing() {
        let text =
            " M v/a.md\0?? v/é b.md\0R  v/new.md\0v/old.md\0 D v/c.md\0UU v/d.md\0A  out.md\0";
        let got: Vec<_> = parse_status(text, "v/")
            .into_iter()
            .map(|f| (f.path, f.kind.letter(), f.in_vault))
            .collect();
        let want = [
            ("a.md", "M", true),
            ("é b.md", "U", true),
            ("new.md", "R", true),
            ("c.md", "D", true),
            ("d.md", "!", true),
            ("out.md", "A", false),
        ]
        .map(|(p, k, i)| (p.to_string(), k, i));
        assert_eq!(got, want);
    }

    #[test]
    fn name_status_parsing() {
        let got = parse_name_status("M\0a.md\0R100\0old.md\0new.md\0A\0z.md\0", "");
        let got: Vec<_> = got
            .iter()
            .map(|f| (f.path.as_str(), f.kind.letter()))
            .collect();
        assert_eq!(got, [("a.md", "M"), ("new.md", "R"), ("z.md", "A")]);
    }

    #[test]
    fn refs_parsing() {
        let refs = parse_refs(
            "HEAD -> refs/heads/main, tag: refs/tags/v1, refs/remotes/origin/main, refs/remotes/origin/HEAD, refs/heads/x/y",
        );
        assert_eq!(
            refs,
            [
                (RefKind::Head, "main".to_string()),
                (RefKind::Tag, "v1".to_string()),
                (RefKind::Remote, "origin/main".to_string()),
                (RefKind::Branch, "x/y".to_string()),
            ]
        );
        assert!(parse_refs("").is_empty());
    }

    #[test]
    fn tree_folds_folders() {
        let files = [change("z.md"), change("a/b/x.md"), change("a/y.md")];
        let show = |collapsed: &str| -> Vec<String> {
            file_tree(&files, |p| p == collapsed)
                .into_iter()
                .map(|r| match r {
                    TreeRow::Dir {
                        depth, name, files, ..
                    } => format!("{depth} {name}/ {files}"),
                    TreeRow::File { depth, name, index } => format!("{depth} {name} #{index}"),
                })
                .collect()
        };
        assert_eq!(
            show(""),
            ["0 a/ 2", "1 b/ 1", "2 x.md #1", "1 y.md #2", "0 z.md #0"]
        );
        assert_eq!(show("a/b"), ["0 a/ 2", "1 b/ 1", "1 y.md #2", "0 z.md #0"]);
    }

    #[test]
    fn graph_of_a_line_uses_one_lane() {
        let rows = layout(&[commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])]);
        assert!(rows.iter().all(|r| r.lane == 0));
        assert!(rows[0].above.is_empty(), "nothing above the newest commit");
        assert_eq!(rows[1].above, [(0, 0)]);
        assert!(rows[2].below.is_empty(), "nothing below the first commit");
    }

    #[test]
    fn graph_of_a_merge_opens_and_closes_a_lane() {
        // m merges b into a; both come from r.
        let rows = layout(&[
            commit("m", &["a", "b"]),
            commit("a", &["r"]),
            commit("b", &["r"]),
            commit("r", &[]),
        ]);
        assert_eq!(
            rows.iter().map(|r| r.lane).collect::<Vec<_>>(),
            [0, 0, 1, 0]
        );
        assert_eq!(rows[0].below, [(0, 0), (0, 1)]);
        assert_eq!(rows[1].below, [(1, 1), (0, 0)]);
        assert_eq!(rows[2].below, [(0, 0), (1, 1)]);
        assert_eq!(rows[3].above, [(0, 0), (1, 0)], "both lanes end at r");
    }

    #[test]
    fn graph_of_two_branch_tips() {
        let rows = layout(&[commit("x", &["r"]), commit("y", &["r"]), commit("r", &[])]);
        assert_eq!(rows.iter().map(|r| r.lane).collect::<Vec<_>>(), [0, 1, 0]);
        assert_eq!(rows[1].below, [(0, 0), (1, 1)]);
        assert_eq!(rows[2].above, [(0, 0), (1, 0)]);
    }

    #[test]
    fn usual_errors_get_a_hint() {
        assert!(explain("! [rejected] main -> main (fetch first)").contains("pull"));
        assert!(explain("fatal: could not read Username for 'https://x'").contains("SSH"));
        assert_eq!(explain("something else"), "something else");
    }

    // ----- two machines sharing a remote -----

    struct Machines {
        _tmp: tempfile::TempDir,
        a: std::path::PathBuf,
        b: std::path::PathBuf,
        info: RepoInfo,
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(dir.join(rel)).unwrap()
    }

    fn config(dir: &Path) {
        run_ok(dir, &[], &["config", "core.autocrlf", "false"]).unwrap();
    }

    fn save(dir: &Path, info: &RepoInfo, message: &str) {
        let r = backup(dir, info, message).unwrap();
        assert!(matches!(r, BackupOutcome::Committed { .. }));
    }

    /// Vault `a` pushed to a bare repository and cloned as `b`; `None`
    /// without git.
    fn machines() -> Option<Machines> {
        if git_version().is_err() {
            eprintln!("git absent: test ignoré");
            return None;
        }
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        let bare = tmp.path().join("remote.git");
        run_ok(
            tmp.path(),
            &["init.defaultBranch=main".into()],
            &["init", "-q", "--bare", "remote.git"],
        )
        .unwrap();
        write(&a, "note.md", "one\n");
        let info = init_repo(&a).unwrap();
        config(&a);
        add_remote(&a, &bare.to_string_lossy()).unwrap();
        let before = snapshot(&a, &info).unwrap();
        assert_eq!(before.remote.label().as_deref(), Some("origin/main"));
        assert_eq!(before.outgoing.len(), 1, "never pushed: all to send");
        assert_eq!(push(&a).unwrap(), 1);
        run_ok(tmp.path(), &[], &["clone", "-q", "remote.git", "b"]).unwrap();
        config(&b);
        Some(Machines {
            _tmp: tmp,
            a,
            b,
            info,
        })
    }

    #[test]
    fn push_then_pull_moves_commits_between_machines() {
        let Some(m) = machines() else { return };
        let s = snapshot(&m.a, &m.info).unwrap();
        assert!(s.remote.has_upstream && s.outgoing.is_empty() && s.changes.is_empty());
        assert_eq!(push(&m.a).unwrap(), 0, "nothing left to send");

        write(&m.a, "dir/new.md", "new\n");
        let s = snapshot(&m.a, &m.info).unwrap();
        assert_eq!(s.changes.len(), 1);
        assert_eq!(s.changes[0].path, "dir/new.md");
        save(&m.a, &m.info, "add new");
        let s = snapshot(&m.a, &m.info).unwrap();
        assert_eq!((s.outgoing.len(), s.incoming.len()), (1, 0));
        assert_eq!(s.outgoing_files.len(), 1);
        assert_eq!(s.outgoing_files[0].kind, ChangeKind::Added);
        assert_eq!(s.commits[0].subject, "add new");
        assert!(s.outgoing.contains(&s.commits[0].sha));
        assert_eq!(push(&m.a).unwrap(), 1);

        // b only learns about it with a fetch, which changes no file.
        assert!(snapshot(&m.b, &m.info).unwrap().incoming.is_empty());
        assert_eq!(fetch(&m.b).unwrap(), 1);
        let s = snapshot(&m.b, &m.info).unwrap();
        assert_eq!(s.incoming.len(), 1);
        assert_eq!(s.incoming_files[0].path, "dir/new.md");
        assert!(!m.b.join("dir/new.md").exists());
        assert_eq!(pull(&m.b).unwrap(), 1);
        assert_eq!(read(&m.b, "dir/new.md"), "new\n");
        assert_eq!(pull(&m.b).unwrap(), 0);
    }

    #[test]
    fn diverged_branches_are_merged_by_a_sync() {
        let Some(m) = machines() else { return };
        write(&m.a, "from-a.md", "a\n");
        save(&m.a, &m.info, "a");
        push(&m.a).unwrap();
        write(&m.b, "from-b.md", "b\n");
        save(&m.b, &m.info, "b");
        let e = push(&m.b).unwrap_err().to_string();
        assert!(e.contains("fais d'abord un pull"), "{e}");

        write(&m.b, "later.md", "b\n");
        let r = execute(SyncOp::Sync, &m.b, &m.info, "sync").unwrap();
        assert_eq!((r.committed, r.received), (1, 1));
        assert_eq!(r.sent, 3, "two commits and the merge");
        let s = snapshot(&m.b, &m.info).unwrap();
        assert_eq!(s.commits[0].parents.len(), 2);
        assert!(s.rows.iter().any(|r| r.lane == 1), "the branch is drawn");
        assert_eq!(pull(&m.a).unwrap(), 3);
        assert!(m.a.join("from-b.md").exists());
    }

    #[test]
    fn a_conflicting_pull_leaves_the_vault_untouched() {
        let Some(m) = machines() else { return };
        write(&m.a, "note.md", "from a\n");
        save(&m.a, &m.info, "a");
        push(&m.a).unwrap();
        write(&m.b, "note.md", "from b\n");
        save(&m.b, &m.info, "b");
        // An edit of another note, not committed.
        write(&m.b, "draft.md", "draft\n");
        let e = pull(&m.b).unwrap_err().to_string();
        assert!(e.contains("note.md") && e.contains("annulé"), "{e}");
        assert_eq!(read(&m.b, "note.md"), "from b\n");
        assert_eq!(read(&m.b, "draft.md"), "draft\n");
        assert!(!merge_in_progress(&m.b));
        let s = snapshot(&m.b, &m.info).unwrap();
        assert_eq!((s.outgoing.len(), s.incoming.len()), (1, 1));
    }

    #[test]
    fn a_pull_never_overwrites_uncommitted_edits() {
        let Some(m) = machines() else { return };
        write(&m.a, "note.md", "from a\n");
        save(&m.a, &m.info, "a");
        push(&m.a).unwrap();
        write(&m.b, "note.md", "not committed\n");
        let e = pull(&m.b).unwrap_err().to_string();
        assert!(e.contains("fais d'abord un commit"), "{e}");
        assert_eq!(read(&m.b, "note.md"), "not committed\n");
    }

    #[test]
    fn a_merge_started_elsewhere_is_left_alone() {
        let Some(m) = machines() else { return };
        write(&m.a, "note.md", "from a\n");
        save(&m.a, &m.info, "a");
        push(&m.a).unwrap();
        write(&m.b, "note.md", "from b\n");
        save(&m.b, &m.info, "b");
        fetch(&m.b).unwrap();
        let cfg = identity_cfg(&m.b);
        assert!(!run(&m.b, &cfg, &["merge", "origin/main"], None).unwrap().ok);
        let marked = read(&m.b, "note.md");
        assert!(marked.contains("<<<<<<<"));
        assert!(pull(&m.b).is_err());
        assert!(execute(SyncOp::Sync, &m.b, &m.info, "sync").is_err());
        assert!(merge_in_progress(&m.b), "not aborted");
        assert_eq!(read(&m.b, "note.md"), marked);
        assert_eq!(
            snapshot(&m.b, &m.info).unwrap().changes[0].kind,
            ChangeKind::Conflict
        );
    }

    #[test]
    fn local_and_empty_repositories() {
        if git_version().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        run_ok(dir.path(), &[], &["init", "-q"]).unwrap();
        write(dir.path(), "a.md", "a\n");
        let info = detect_repo(dir.path()).unwrap().unwrap();
        let s = snapshot(dir.path(), &info).unwrap();
        assert!(s.commits.is_empty());
        assert_eq!(s.changes[0].kind, ChangeKind::Untracked);
        assert_eq!(s.remote.name, None);
        assert!(push(dir.path()).is_err() && pull(dir.path()).is_err());
    }

    #[test]
    fn files_of_first_and_merge_commits() {
        let Some(m) = machines() else { return };
        let s = snapshot(&m.a, &m.info).unwrap();
        let files = commit_files(&m.a, &m.info, &s.commits[0].sha, None).unwrap();
        assert!(files.iter().any(|f| f.path == "note.md"));
        assert!(files.iter().all(|f| f.kind == ChangeKind::Added));
        write(&m.a, "x.md", "x\n");
        save(&m.a, &m.info, "x");
        push(&m.a).unwrap();
        write(&m.b, "y.md", "y\n");
        save(&m.b, &m.info, "y");
        pull(&m.b).unwrap();
        let merge = snapshot(&m.b, &m.info).unwrap().commits.remove(0);
        assert_eq!(merge.parents.len(), 2);
        let files =
            commit_files(&m.b, &m.info, &merge.sha, Some(merge.parents[0].as_str())).unwrap();
        assert_eq!(files.len(), 1, "what the merge brought: {files:?}");
        assert_eq!(files[0].path, "x.md");
    }
}
