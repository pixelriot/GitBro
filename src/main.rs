// A release build on Windows is a window app, without a console window next to it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod askpass;
mod effects;
mod fx;
mod git;
mod graph;
mod icons;
mod ssh;
mod theme;

use anyhow::{Context as _, Result};
use askpass::Prompt;
use effects::{Frosted, ShotKind};
use git::{BranchInfo, CommitDetail, DiffLine, FileDiff, LineKind, RefKind, Snapshot, StashInfo};
use git2::Oid;
use graph::{Graph, GraphRow};
use icons as ic;
use rune::{
    Align, AnimExt, AppSpec, Color, Cursor, Cx, El, GrowthSpec, Key, KeyEvent, LoopSpec,
    ScrollSpec, Shape, TextEdit, TextStyle, Transition, Tx, Waker, canvas, col, el, icon, row,
    text,
};
use rune_kit::{Kit, RollingText, ScrollBar, ScrollBarStyle, TextArea, TextInput, Tooltip};
use std::{
    borrow::Cow,
    collections::VecDeque,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    time::Duration,
};
use theme::Theme;

const ROW_H: f32 = 28.0;
const LANE_W: f32 = 16.0;
const GRAPH_PAD: f32 = 10.0;
const NODE: f32 = 6.0;
const BAR: f32 = 2.0;
const SIDEBAR_W: f32 = 240.0;
const FILES_SIDEBAR_W: f32 = 320.0;
const REMOTE_CHECK_SECS: f64 = 10.0;
const MAX_RECENT: usize = 10;

enum Status {
    Idle,
    Busy(String),
    Done(String),
    Failed(String),
}

/// Shown on the branch chip. Checking is a fetch that does not move HEAD.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteWatch {
    Idle,
    Checking,
    Pulling,
}

#[derive(Clone, PartialEq)]
struct BranchRef {
    name: String,
    remote: bool,
}

#[derive(Clone)]
enum DialogKind {
    /// Branches off HEAD, which is the branch named `from`.
    NewBranch {
        from: String,
    },
    Stash,
    /// Throws the uncommitted changes of `files` files away; `merging` ends an open merge too.
    Discard {
        files: usize,
        merging: bool,
    },
    /// `unique` is the number of commits only this branch has. A `remote` branch such as
    /// "origin/feature" is deleted on its remote.
    DeleteBranch {
        name: String,
        unique: usize,
        remote: bool,
    },
    DropStash {
        index: usize,
        message: String,
    },
    /// Merges `source` into the checked-out branch `into`. `incoming` commits come along;
    /// `fast_forward` moves `into` up without a merge commit.
    Merge {
        source: String,
        into: String,
        incoming: usize,
        fast_forward: bool,
    },
}

/// A modal question; `input` is the text field of dialogs that ask for a name.
struct DialogState {
    kind: DialogKind,
    input: Option<TextEdit>,
}

/// A login question from git or ssh. It sits above everything else until it is answered.
struct Login {
    request: askpass::Request,
    prompt: Prompt,
    /// The user name, asked for together with the password on `Prompt::Username`.
    user: TextEdit,
    answer: TextEdit,
}

enum DetailData {
    Loading,
    Ready(Rc<CommitDetail>),
    Failed(String),
}

/// An SSH key the server turned down, and what GitBro found out about it.
struct SshFix {
    error: ssh::AuthError,
    /// None until the diagnosis is back. Push and Pull bring theirs along.
    report: Option<Rc<ssh::Report>>,
    /// A diagnosis is running for the dialog.
    diagnosing: bool,
    /// The toolbar action that failed, to run again once the key is set.
    retry: Option<OpKind>,
    /// What the user did that failed, e.g. "Push failed", above the dialog's title.
    failed: Option<String>,
}

/// The "Fix SSH key" dialog; `selected` is the highlighted key of the report.
struct SshDialog {
    selected: usize,
}

/// Runs before Push or Pull, e.g. to set the SSH key first. Its message leads the result.
type Setup = Box<dyn FnOnce(&Path) -> Result<String> + Send>;

/// The commit whose diff fills the main area.
struct DetailView {
    oid: Oid,
    data: DetailData,
    file: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum OpKind {
    Plain,
    Commit {
        amend: bool,
    },
    /// Toolbar Push. The push after a commit stays `Plain`, so the HEAD glow does not fire twice.
    Push,
    /// Toolbar Pull, so its button gets the feedback.
    Pull,
}

/// Results of work done on background threads.
enum Msg {
    Loaded {
        quiet: bool,
        /// `snap_token` when this reread started. A newer check drops an older one.
        token: u64,
        result: Result<Snapshot>,
    },
    /// A background fetch finished. `id` is the check that started it.
    Checked {
        id: u64,
        path: PathBuf,
        op_gen: u64,
        result: Result<Snapshot>,
    },
    /// A running pull moved on to the next step.
    Progress(String),
    Detail {
        oid: Oid,
        result: Result<CommitDetail>,
    },
    WipDetail {
        /// Path of the file selected when the reload started.
        current: Option<String>,
        result: Result<CommitDetail>,
    },
    Op {
        kind: OpKind,
        result: Result<String>,
        /// Why the server turned the SSH key down, when that is how `result` failed.
        ssh: Option<ssh::Report>,
        loaded: Result<Snapshot>,
    },
    /// The diagnosis the SSH dialog asked for.
    SshReport { path: PathBuf, report: ssh::Report },
    Init {
        created: Result<String>,
        loaded: Result<Snapshot>,
    },
    /// git or ssh wants a login; see `askpass`.
    Askpass(askpass::Request),
}

pub(crate) struct GitBro {
    snapshot: Option<Snapshot>,
    graph: Graph,
    selected: Option<Oid>,
    selected_branch: Option<BranchRef>,
    status: Status,
    theme: Theme,
    kit: Kit,
    detail: Option<DetailView>,
    recent: Vec<PathBuf>,
    /// The repository picker is open.
    recent_open: bool,
    /// The picker's row that Return opens; moved with the arrow keys.
    recent_sel: usize,
    /// The icon button whose tooltip shows, by element key.
    tip: Option<String>,
    dialog: Option<DialogState>,
    login: Option<Login>,
    /// Set while the status bar shows an SSH key failure; its "Fix SSH key…" opens `ssh_dialog`.
    ssh_fix: Option<SshFix>,
    ssh_dialog: Option<SshDialog>,
    about_open: bool,
    /// Prompts that arrived while `login` was open.
    login_queue: VecDeque<askpass::Request>,
    /// The password typed with the user name, for git's password prompt that comes next:
    /// (host, password).
    login_password: Option<(String, String)>,
    /// The user cancelled a login during the running operation.
    login_cancelled: bool,
    commit: TextEdit,
    /// The next commit replaces the last one instead of adding a new one.
    amend: bool,
    /// The last commit's message, if it was put into the commit field for the amend.
    amend_prefill: Option<String>,
    /// A folder that was opened but isn't a Git repository yet: offer to create one.
    no_repo: Option<PathBuf>,
    /// The repository being opened; an overlay covers the window until it has loaded.
    loading: Option<PathBuf>,
    /// Remote check or pull, drawn on the branch chip.
    /// Checking is not `Status::Busy`: the chip says "checking…" for a visible check.
    watch: RemoteWatch,
    /// Periodic background checks stay invisible and do not block git actions.
    check_quiet: bool,
    /// Consecutive failed remote checks, used for backoff.
    check_failures: u32,
    /// When the next periodic remote check is due, on the poll clock.
    next_check: f64,
    /// Whether the window currently has focus; periodic checks pause without it.
    focused: bool,
    /// A focus gain schedules the next remote check instead of firing one immediately.
    focus_resumed: bool,
    /// Bumped for each check. A fetch that finishes late cannot overwrite a newer one.
    check_id: u64,
    /// Bumped when a git action starts. A check that began earlier drops its snapshot.
    op_gen: u64,
    /// Bumped when a remote check applies a snapshot, so an older reread cannot
    /// put stale ahead/behind counts back.
    snap_token: u64,
    /// Latest poll clock, for scheduling checks from message handlers.
    now: f64,
    start: Option<PathBuf>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    waker: Option<Waker>,
    next_theme_check: f64,
    /// Bumped when a scroll viewport should forget its offset.
    history_epoch: u64,
    detail_epoch: u64,
    diff_epoch: u64,
    /// Bumped whenever commit row keys can change.
    history_version: u64,
    /// Button feedback, the HEAD glow, toasts and fresh commits.
    pub(crate) effects: effects::Effects,
    /// The extra FX candidates toggled with Ctrl+Shift+F, so they can be compared to the plain UI.
    fx_demo: bool,
}

fn init() -> GitBro {
    let (tx, rx) = mpsc::channel();
    let theme = Theme::current();
    GitBro {
        snapshot: None,
        graph: Graph {
            rows: Vec::new(),
            width: 1,
        },
        selected: None,
        selected_branch: None,
        status: Status::Idle,
        theme,
        kit: theme.kit(),
        detail: None,
        recent: load_recent(),
        recent_open: false,
        recent_sel: 0,
        tip: None,
        dialog: None,
        login: None,
        ssh_fix: None,
        ssh_dialog: None,
        about_open: false,
        login_queue: VecDeque::new(),
        login_password: None,
        login_cancelled: false,
        commit: TextEdit::new(""),
        amend: false,
        amend_prefill: None,
        no_repo: None,
        loading: None,
        watch: RemoteWatch::Idle,
        check_quiet: false,
        check_failures: 0,
        next_check: 0.0,
        focused: true,
        focus_resumed: false,
        check_id: 0,
        op_gen: 0,
        snap_token: 0,
        now: 0.0,
        start: start_repo(),
        tx,
        rx,
        waker: None,
        next_theme_check: 0.0,
        history_epoch: 0,
        detail_epoch: 0,
        diff_epoch: 0,
        history_version: 0,
        effects: effects::Effects::default(),
        fx_demo: true,
    }
}

fn setup(s: &mut GitBro, waker: Waker) {
    let tx = s.tx.clone();
    let wake = waker.clone();
    let listening = askpass::listen(move |request| {
        let _ = tx.send(Msg::Askpass(request));
        wake();
    })
    .map_err(anyhow::Error::from)
    .and_then(git::use_askpass);
    // Without the dialog git still runs; a missing login then fails with a hint instead.
    if let Err(err) = listening {
        eprintln!("gitbro: sign-in dialog unavailable: {err:#}");
    }
    s.waker = Some(waker);
    if let Some(path) = s.start.take() {
        s.loading = Some(path.clone());
        s.reload(path, false);
    }
}

impl GitBro {
    fn path(&self) -> Option<PathBuf> {
        self.snapshot.as_ref().map(|s| s.path.clone())
    }

    pub(crate) fn fx_theme(&self) -> Theme {
        self.theme
    }

    pub(crate) fn busy_for_fx(&self) -> bool {
        self.busy()
    }

    pub(crate) fn fx_demo(&self) -> bool {
        self.fx_demo
    }

    pub(crate) fn branch_busy_for_fx(&self) -> bool {
        self.checking_visible() || self.watch == RemoteWatch::Pulling
    }

    /// A visible remote check is one the user should notice (open/switch), not the 10 s poll.
    fn checking_visible(&self) -> bool {
        self.watch == RemoteWatch::Checking && !self.check_quiet
    }

    /// The label of a running operation, shown as a compact toast while it runs.
    pub(crate) fn busy_label(&self) -> Option<&str> {
        match &self.status {
            Status::Busy(msg) if self.loading.is_none() => Some(msg.as_str()),
            _ => None,
        }
    }

    fn toggle_fx_demo(&mut self) {
        self.fx_demo = !self.fx_demo;
        let (title, detail) = if self.fx_demo {
            (
                "FX demo on",
                "Press Ctrl+Shift+F to compare with the plain UI.",
            )
        } else {
            (
                "FX demo off",
                "Press Ctrl+Shift+F to bring the demo effects back.",
            )
        };
        self.effects
            .toast(title.into(), Some(detail.into()), None, true, None);
    }

    fn busy(&self) -> bool {
        matches!(self.status, Status::Busy(_))
    }

    /// A git command is running, or a visible remote check holds the repository.
    /// Quiet periodic checks do not block the UI; actions supersede them.
    fn git_busy(&self) -> bool {
        self.busy() || self.checking_visible()
    }

    fn wip_visible(&self) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|v| matches!(&v.data, DetailData::Ready(d) if d.wip))
    }

    fn set_status(&mut self, status: Status) {
        self.status = status;
        // The fix belongs to the failure on screen. An open dialog keeps it until it closes.
        if self.ssh_dialog.is_none() {
            self.ssh_fix = None;
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.set_status(Status::Failed(message.clone()));
        let (title, detail, full) = toast_parts(&message, false);
        let action = self.ssh_fix.as_ref().map(|_| effects::ToastAction::FixSsh);
        self.effects.toast(title, detail, full, false, action);
    }

    fn history_scroll_key(&self) -> String {
        format!("history-scroll-{}", self.history_epoch)
    }

    fn files_scroll_key(&self) -> String {
        format!("files-scroll-{}", self.detail_epoch)
    }

    fn diff_scroll_key(&self) -> String {
        format!("diff-scroll-{}", self.diff_epoch)
    }

    fn set_snapshot(&mut self, snapshot: Snapshot) {
        self.no_repo = None;
        self.graph = graph::layout(&snapshot.commits);
        let known = |oid: Oid| snapshot.commits.iter().any(|c| c.oid == oid);
        self.selected = self.selected.filter(|&oid| known(oid));
        if self.detail.as_ref().is_some_and(|d| !known(d.oid)) {
            if self
                .detail
                .as_ref()
                .is_some_and(|d| d.oid == git::wip_oid())
            {
                self.end_amend();
                self.commit.focused = false;
            }
            self.detail = None;
        }
        if let Some(sel) = &self.selected_branch {
            let list = if sel.remote {
                &snapshot.remote
            } else {
                &snapshot.local
            };
            if !list.iter().any(|b| b.name == sel.name) {
                self.selected_branch = None;
            }
        }
        // A refresh of the open repository must not put a removed entry back.
        // Recording happens when the open repository changes.
        let switching = self
            .snapshot
            .as_ref()
            .is_none_or(|current| current.path != snapshot.path);
        match &self.snapshot {
            Some(prev) if !switching => self.effects.note_fresh(&prev.commits, &snapshot.commits),
            _ => self.effects.forget_fresh(),
        }
        if switching {
            self.note_recent(&snapshot.path);
            self.history_epoch += 1;
            self.detail_epoch += 1;
            self.diff_epoch += 1;
        }
        self.snapshot = Some(snapshot);
        self.history_version += 1;
    }

    fn clear_repo(&mut self) {
        self.watch = RemoteWatch::Idle;
        self.check_quiet = false;
        self.check_failures = 0;
        self.next_check = 0.0;
        self.snapshot = None;
        self.graph = Graph {
            rows: Vec::new(),
            width: 1,
        };
        self.selected = None;
        self.selected_branch = None;
        self.detail = None;
        self.end_amend();
        self.commit.focused = false;
        self.history_epoch += 1;
        self.detail_epoch += 1;
        self.diff_epoch += 1;
        self.history_version += 1;
    }

    /// Loads a repository off the UI thread. `quiet` refreshes leave the status line alone.
    fn reload(&self, path: PathBuf, quiet: bool) {
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        let token = self.snap_token;
        std::thread::spawn(move || {
            let result = git::load(&path);
            let _ = tx.send(Msg::Loaded {
                quiet,
                token,
                result,
            });
            if let Some(wake) = waker {
                wake();
            }
        });
    }

    /// Fetches remote-tracking branches without moving HEAD. A visible check shows
    /// "checking…" until the snapshot comes back; a quiet periodic check stays silent.
    fn start_check(&mut self, quiet: bool) {
        if self.busy() || self.watch != RemoteWatch::Idle {
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if !snapshot.has_remote {
            return;
        }
        let path = snapshot.path.clone();
        self.check_id = self.check_id.wrapping_add(1);
        let id = self.check_id;
        let op_gen = self.op_gen;
        self.check_quiet = quiet;
        self.watch = RemoteWatch::Checking;
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let result = git::fetch(&path).and_then(|_| git::load(&path));
            let _ = tx.send(Msg::Checked {
                id,
                path,
                op_gen,
                result,
            });
            if let Some(wake) = waker {
                wake();
            }
        });
    }

    /// Re-reads the repository, e.g. when the window regains focus after editing files elsewhere.
    fn refresh(&mut self) {
        if self.busy() {
            return;
        }
        let Some(path) = self.path() else { return };
        self.reload(path, true);
    }

    /// Runs a git operation off the UI thread, then refreshes the whole view.
    fn run(
        &mut self,
        label: &str,
        kind: OpKind,
        op: impl FnOnce(&Path) -> Result<String> + Send + 'static,
    ) {
        let Some(path) = self.path() else { return };
        if self.git_busy() {
            return;
        }
        self.op_gen = self.op_gen.wrapping_add(1);
        if kind == OpKind::Pull {
            self.check_quiet = false;
            self.watch = RemoteWatch::Pulling;
        }
        self.set_status(Status::Busy(label.to_owned()));
        self.effects.busy_mark = match kind {
            OpKind::Push => Some(effects::MARK_PUSH),
            OpKind::Pull => Some(effects::MARK_PULL),
            OpKind::Commit { .. } => Some(effects::MARK_COMMIT),
            // The push after a commit shimmers on the Push button.
            OpKind::Plain if label == "Pushing…" => Some(effects::MARK_PUSH),
            OpKind::Plain => None,
        };
        self.login_cancelled = false;
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let result = op(&path);
            // One more connection, so the toast can say right away what is wrong.
            let ssh = result
                .as_ref()
                .err()
                .and_then(|err| err.downcast_ref::<ssh::AuthError>())
                .map(|auth| ssh::diagnose(&path, auth));
            let loaded = git::load(&path);
            let _ = tx.send(Msg::Op {
                kind,
                result,
                ssh,
                loaded,
            });
            if let Some(wake) = waker {
                wake();
            }
        });
    }

    fn do_commit(&mut self) {
        if self.git_busy() {
            return;
        }
        let message = self.commit.text.trim().to_owned();
        if message.is_empty() {
            return self.fail("The commit message is empty.");
        }
        let amend = self.amend;
        self.run(
            if amend {
                "Amending last commit…"
            } else {
                "Committing…"
            },
            OpKind::Commit { amend },
            move |p| git::commit(p, &message, amend),
        );
    }

    /// The amend switch: starts the message from the last commit's, unless something is typed.
    fn set_amend(&mut self, on: bool) {
        if self.git_busy() {
            return;
        }
        if !on {
            self.end_amend();
            return;
        }
        let Some(path) = self.path() else { return };
        match git::head_message(&path) {
            Ok(message) => {
                if self.commit.text.trim().is_empty() {
                    self.commit.replace_text(&message);
                    self.amend_prefill = Some(message);
                }
                self.amend = true;
            }
            Err(err) => self.fail(format!("{err:#}")),
        }
    }

    /// Leaves amend mode and takes the borrowed message out of the field again, but never
    /// something the user wrote or edited.
    fn end_amend(&mut self) {
        self.amend = false;
        if let Some(prefill) = self.amend_prefill.take()
            && self.commit.text == prefill
        {
            self.commit.clear();
        }
    }

    fn open_dialog(&mut self, kind: DialogKind) {
        let input = match &kind {
            DialogKind::NewBranch { .. } | DialogKind::Stash => {
                let mut edit = TextEdit::new("");
                edit.focused = true;
                Some(edit)
            }
            _ => None,
        };
        // The modal owns the keyboard while it is open.
        self.commit.focused = false;
        self.recent_open = false;
        self.dialog = Some(DialogState { kind, input });
    }

    fn close_dialog(&mut self) {
        if let Some(dialog) = &mut self.dialog
            && let Some(input) = &mut dialog.input
        {
            input.focused = false;
        }
        self.dialog = None;
    }

    fn confirm_dialog(&mut self) {
        let Some(dialog) = &self.dialog else { return };
        let kind = dialog.kind.clone();
        let text = dialog
            .input
            .as_ref()
            .map(|i| i.text.trim().to_owned())
            .unwrap_or_default();
        // Git ref names can't hold spaces, and typing one is far more likely a word break.
        let name = text.split_whitespace().collect::<Vec<_>>().join("-");
        if matches!(kind, DialogKind::NewBranch { .. }) && name.is_empty() {
            return;
        }
        self.close_dialog();
        match kind {
            DialogKind::NewBranch { .. } => {
                self.run("Creating branch…", OpKind::Plain, move |p| {
                    git::create_branch(p, &name)
                });
            }
            DialogKind::Discard { .. } => {
                self.run("Discarding changes…", OpKind::Plain, git::discard_all);
            }
            DialogKind::Stash => {
                self.run("Stashing changes…", OpKind::Plain, move |p| {
                    git::stash_push(p, &text)
                });
            }
            DialogKind::DeleteBranch {
                name, remote: true, ..
            } => {
                self.run(
                    "Deleting branch on the remote…",
                    OpKind::Plain,
                    move |p| git::delete_remote_branch(p, &name),
                );
            }
            DialogKind::DeleteBranch { name, .. } => {
                self.run("Deleting branch…", OpKind::Plain, move |p| {
                    git::delete_branch(p, &name)
                });
            }
            DialogKind::DropStash { index, .. } => {
                self.run("Deleting stash…", OpKind::Plain, move |p| {
                    git::stash_drop(p, index)
                });
            }
            DialogKind::Merge { source, .. } => {
                self.run("Merge…", OpKind::Plain, move |p| git::merge(p, &source));
            }
        }
    }

    /// "New branch…" on the current branch in the sidebar: the new one starts right here.
    fn ask_new_branch(&mut self) {
        let Some(from) = self.head_name().map(str::to_owned) else {
            return;
        };
        self.open_dialog(DialogKind::NewBranch { from });
    }

    fn ask_discard(&mut self) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let files = match self.detail.as_ref().map(|v| &v.data) {
            Some(DetailData::Ready(d)) if d.wip => d.files_total,
            _ => return,
        };
        let merging = snapshot.merging;
        self.open_dialog(DialogKind::Discard { files, merging });
    }

    fn ask_delete_branch(&mut self, name: String, remote: bool) {
        let Some(path) = self.path() else { return };
        match git::unique_commits(&path, &name, remote) {
            Ok(unique) => self.open_dialog(DialogKind::DeleteBranch {
                name,
                unique,
                remote,
            }),
            Err(err) => self.fail(format!("{err:#}")),
        }
    }

    /// "Merge into …" in the sidebar asks first, so a stray click merges nothing.
    fn ask_merge(&mut self, source: String) {
        let Some(path) = self.path() else { return };
        let Some(into) = self.head_name().map(str::to_owned) else {
            return;
        };
        match git::merge_preview(&path, &source) {
            Ok((incoming, fast_forward)) => self.open_dialog(DialogKind::Merge {
                source,
                into,
                incoming,
                fast_forward,
            }),
            Err(err) => self.fail(format!("{err:#}")),
        }
    }

    fn open_repo(&mut self, tx: &mut Tx) {
        let options = rune::FileDialogOptions {
            title: "Open repository".into(),
            ..Default::default()
        };
        tx.open_folder(options, |s: &mut GitBro, result, _tx| {
            if let Ok(Some(path)) = result {
                s.open_path(path);
            }
        });
    }

    fn open_path(&mut self, path: PathBuf) {
        self.selected = None;
        self.selected_branch = None;
        self.detail = None;
        self.recent_open = false;
        self.end_amend();
        self.commit.focused = false;
        self.detail_epoch += 1;
        self.diff_epoch += 1;
        // Drop a check or reread that still belongs to the repository that was on screen.
        self.watch = RemoteWatch::Idle;
        self.check_quiet = false;
        self.check_failures = 0;
        self.next_check = 0.0;
        self.snap_token = self.snap_token.wrapping_add(1);
        // Opening the repository already on screen is how a removed entry gets back on the list.
        if self
            .snapshot
            .as_ref()
            .is_some_and(|current| current.path == path)
        {
            self.note_recent(&path);
        }
        self.set_status(Status::Busy("Loading repository…".into()));
        self.loading = Some(path.clone());
        self.reload(path, false);
    }

    /// Puts `path` at the front of the recent list and stores it.
    fn note_recent(&mut self, path: &Path) {
        if self.recent.first().is_some_and(|p| p == path) {
            return;
        }
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(MAX_RECENT);
        save_recent(&self.recent);
    }

    /// Drops `path` from the recent list. The repository on disk is left alone.
    fn forget_recent(&mut self, path: &Path) {
        let len = self.recent.len();
        self.recent.retain(|p| p != path);
        if self.recent.len() != len {
            save_recent(&self.recent);
        }
        self.recent_sel = self.recent_sel.min(self.recent.len().saturating_sub(1));
    }

    /// Opens the repository picker with the first repository other than the open one chosen,
    /// since switching is what it is usually opened for.
    fn show_recent(&mut self) {
        let current = self.snapshot.as_ref().map(|s| &s.path);
        self.recent_sel = self
            .recent
            .iter()
            .position(|p| Some(p) != current)
            .unwrap_or(0);
        // The modal owns the keyboard while it is open.
        self.commit.focused = false;
        self.recent_open = true;
    }

    fn toggle_recent(&mut self) {
        if self.recent_open {
            self.recent_open = false;
        } else {
            self.show_recent();
        }
    }

    fn step_recent(&mut self, delta: isize, tx: &mut Tx) {
        let Some(last) = self.recent.len().checked_sub(1) else {
            return;
        };
        self.recent_sel = (self.recent_sel as isize + delta).clamp(0, last as isize) as usize;
        tx.scroll_into_view_in(
            "recent-scroll",
            format!("picker-recent-{}", self.recent_sel),
        );
    }

    fn open_recent_selected(&mut self) {
        if let Some(path) = self.recent.get(self.recent_sel).cloned() {
            self.open_path(path);
        }
    }

    fn select_branch(&mut self, branch: &BranchInfo, remote: bool, tx: &mut Tx) {
        self.selected_branch = Some(BranchRef {
            name: branch.name.clone(),
            remote,
        });
        if let Some(ix) = self
            .snapshot
            .as_ref()
            .and_then(|s| s.commits.iter().position(|c| c.oid == branch.tip))
        {
            self.select_commit(ix, tx);
        }
    }

    /// Highlights a row in the graph and scrolls it into view.
    fn select_commit(&mut self, ix: usize, tx: &mut Tx) {
        let Some(commit) = self.snapshot.as_ref().and_then(|s| s.commits.get(ix)) else {
            return;
        };
        self.selected = Some(commit.oid);
        let key = format!("commit-{}", commit.oid);
        tx.scroll_center_in(self.history_scroll_key(), key);
    }

    fn commit_index(&self, oid: Oid) -> Option<usize> {
        self.snapshot
            .as_ref()?
            .commits
            .iter()
            .position(|c| c.oid == oid)
    }

    /// Opens the full-screen diff of a commit and loads it in the background.
    fn open_commit(&mut self, ix: usize, tx: &mut Tx) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let Some(commit) = snapshot.commits.get(ix) else {
            return;
        };
        let (oid, path) = (commit.oid, snapshot.path.clone());
        self.select_commit(ix, tx);
        self.recent_open = false;
        if self.detail.as_ref().is_some_and(|d| d.oid == oid) {
            return;
        }
        // The history and the diff swap in one frame. Rune's default entrance slides a new pane in.
        tx.instant();
        if oid != git::wip_oid() {
            self.end_amend();
            self.commit.focused = false;
        }
        self.detail_epoch += 1;
        self.diff_epoch += 1;
        self.detail = Some(DetailView {
            oid,
            data: DetailData::Loading,
            file: 0,
        });
        let tx_msg = self.tx.clone();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let result = git::load_detail(&path, oid);
            let _ = tx_msg.send(Msg::Detail { oid, result });
            if let Some(wake) = waker {
                wake();
            }
        });
    }

    fn init_repo(&mut self, dir: PathBuf) {
        if self.git_busy() {
            return;
        }
        self.set_status(Status::Busy("Creating Git repository…".into()));
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let created = git::init(&dir);
            let loaded = git::load(&dir);
            let _ = tx.send(Msg::Init { created, loaded });
            if let Some(wake) = waker {
                wake();
            }
        });
    }

    /// Re-reads the open working-tree diff in place, keeping the selected file.
    fn reload_wip_detail(&mut self) {
        let wip = git::wip_oid();
        let Some(path) = self.path() else { return };
        let Some(view) = self.detail.as_ref().filter(|d| d.oid == wip) else {
            return;
        };
        let current = match &view.data {
            DetailData::Ready(d) => d.files.get(view.file).map(|f| f.path.clone()),
            _ => None,
        };
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let result = git::load_detail(&path, wip);
            let _ = tx.send(Msg::WipDetail { current, result });
            if let Some(wake) = waker {
                wake();
            }
        });
    }

    fn open_selected(&mut self, tx: &mut Tx) {
        if self.about_open {
            self.about_open = false;
            return;
        }
        if self.dialog.is_some() {
            return self.confirm_dialog();
        }
        if let Some(dir) = self.no_repo.clone() {
            return self.init_repo(dir);
        }
        if self.detail.is_none()
            && let Some(ix) = self.selected.and_then(|oid| self.commit_index(oid))
        {
            self.open_commit(ix, tx);
        }
    }

    /// In the graph, up/down moves the highlighted commit; in the diff view it moves between files.
    fn move_selection(&mut self, delta: isize, tx: &mut Tx) {
        if self.detail.is_some() {
            return self.step_file(delta, tx);
        }
        let Some(len) = self
            .snapshot
            .as_ref()
            .map(|s| s.commits.len())
            .filter(|&n| n > 0)
        else {
            return;
        };
        let ix = match self.selected.and_then(|oid| self.commit_index(oid)) {
            Some(i) => (i as isize + delta).clamp(0, len as isize - 1) as usize,
            None => 0,
        };
        self.select_commit(ix, tx);
    }

    fn step_file(&mut self, delta: isize, tx: &mut Tx) {
        let Some(view) = &mut self.detail else { return };
        let len = match &view.data {
            DetailData::Ready(d) if !d.files.is_empty() => d.files.len(),
            _ => return,
        };
        let next = (view.file as isize + delta).clamp(0, len as isize - 1) as usize;
        if next != view.file {
            view.file = next;
            self.diff_epoch += 1;
            tx.scroll_center_in(self.files_scroll_key(), format!("file-{next}"));
        }
    }

    /// Opens the neighbouring commit in the graph order (negative = newer).
    fn open_adjacent(&mut self, delta: isize, tx: &mut Tx) {
        let Some(ix) = self.detail.as_ref().and_then(|d| self.commit_index(d.oid)) else {
            return;
        };
        let next = ix as isize + delta;
        if next >= 0 {
            self.open_commit(next as usize, tx);
        }
    }

    /// Esc: closes a dialog or the repository picker first, then the diff view.
    fn close_detail(&mut self, tx: &mut Tx) {
        if self.about_open {
            self.about_open = false;
            return;
        }
        if self.dialog.is_some() {
            return self.close_dialog();
        }
        if self.recent_open {
            self.recent_open = false;
        } else {
            self.detail = None;
            self.end_amend();
            self.commit.focused = false;
            tx.instant();
            if let Some(ix) = self.selected.and_then(|oid| self.commit_index(oid))
                && let Some(commit) = self.snapshot.as_ref().and_then(|s| s.commits.get(ix))
            {
                tx.scroll_center_in(self.history_scroll_key(), format!("commit-{}", commit.oid));
            }
        }
    }

    fn select_file(&mut self, ix: usize) {
        if let Some(view) = &mut self.detail {
            view.file = ix;
            self.diff_epoch += 1;
        }
    }

    fn close_picker(&mut self) {
        self.recent_open = false;
    }

    /// Shows a login prompt from git or ssh, or queues it behind the one already open.
    fn ask_login(&mut self, request: askpass::Request) {
        if self.login.is_some() {
            self.login_queue.push_back(request);
            return;
        }
        let prompt = Prompt::parse(&request.prompt);
        // The password was typed into the same dialog as the user name.
        if let Prompt::Password { host, .. } = &prompt
            && self
                .login_password
                .as_ref()
                .is_some_and(|(for_host, _)| for_host == host)
        {
            let (_, password) = self.login_password.take().unwrap_or_default();
            request.answer(Some(password));
            return self.next_login();
        }
        let mut user = TextEdit::new("");
        let mut answer = TextEdit::new("");
        match prompt {
            Prompt::Username { .. } => user.focused = true,
            Prompt::TrustHost { .. } => {}
            _ => answer.focused = true,
        }
        // The login owns the keyboard while it is open.
        self.commit.focused = false;
        if let Some(input) = self.dialog.as_mut().and_then(|d| d.input.as_mut()) {
            input.focused = false;
        }
        self.recent_open = false;
        self.login = Some(Login {
            request,
            prompt,
            user,
            answer,
        });
    }

    fn next_login(&mut self) {
        if let Some(request) = self.login_queue.pop_front() {
            self.ask_login(request);
        }
    }

    fn submit_login(&mut self) {
        let Some(login) = self.login.take() else {
            return;
        };
        let answer = match &login.prompt {
            Prompt::Username { host } => {
                let name = login.user.text.trim().to_owned();
                if name.is_empty() {
                    self.login = Some(login);
                    return;
                }
                self.login_password = Some((host.clone(), login.answer.text.clone()));
                name
            }
            Prompt::TrustHost { .. } => "yes".to_owned(),
            _ => login.answer.text.clone(),
        };
        login.request.answer(Some(answer));
        self.next_login();
    }

    /// Esc or Cancel: git gives up, and so does every prompt still waiting.
    fn cancel_login(&mut self) {
        let Some(login) = self.login.take() else {
            return;
        };
        login.request.answer(None);
        for request in self.login_queue.drain(..) {
            request.answer(None);
        }
        self.login_password = None;
        self.login_cancelled = true;
    }

    fn head_name(&self) -> Option<&str> {
        self.snapshot.as_ref()?.head_branch.as_deref()
    }

    /// Toolbar Pull: fetch, then fast-forward. `setup` runs first.
    fn pull(&mut self, setup: Option<Setup>) {
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        self.run("Fetching…", OpKind::Pull, move |path| {
            let note = setup.map(|f| f(path)).transpose()?;
            let mut report = |step: &str| {
                let _ = tx.send(Msg::Progress(step.to_owned()));
                if let Some(wake) = waker.clone() {
                    wake();
                }
            };
            let out = git::sync_reporting(path, &mut report)?;
            Ok(lead(note, out))
        })
    }

    /// Toolbar Push. `setup` runs first.
    fn push(&mut self, setup: Option<Setup>) {
        self.run("Push…", OpKind::Push, move |path| {
            let note = setup.map(|f| f(path)).transpose()?;
            Ok(lead(note, git::push(path, false)?))
        })
    }

    /// "Fix SSH key…": the dialog shows the diagnosis, running it first if needed.
    fn open_ssh_fix(&mut self) {
        let Some(path) = self.path() else { return };
        let Some(fix) = &mut self.ssh_fix else { return };
        if fix.report.is_none() && !fix.diagnosing {
            fix.diagnosing = true;
            let error = fix.error.clone();
            let tx = self.tx.clone();
            let waker = self.waker.clone();
            std::thread::spawn(move || {
                let report = ssh::diagnose(&path, &error);
                let _ = tx.send(Msg::SshReport { path, report });
                if let Some(wake) = waker {
                    wake();
                }
            });
        }
        self.effects.dismiss_action(effects::ToastAction::FixSsh);
        // The modal owns the keyboard while it is open.
        self.commit.focused = false;
        self.recent_open = false;
        self.ssh_dialog = Some(SshDialog { selected: 0 });
    }

    fn close_ssh_fix(&mut self) {
        self.ssh_dialog = None;
        // Without the status bar, the toast is the way back into the key fix.
        if self.ssh_fix.is_some() && matches!(self.status, Status::Failed(_)) {
            let message = status_text(self);
            let (title, detail, full) = toast_parts(&message, false);
            self.effects.toast(
                title,
                detail,
                full,
                false,
                Some(effects::ToastAction::FixSsh),
            );
        }
    }

    fn ssh_report(&self) -> Option<&Rc<ssh::Report>> {
        self.ssh_fix.as_ref()?.report.as_ref()
    }

    fn step_ssh_key(&mut self, delta: isize) {
        let n = self.ssh_report().map_or(0, |r| r.keys.len());
        if let Some(dialog) = &mut self.ssh_dialog
            && n > 0
        {
            dialog.selected = dialog.selected.saturating_add_signed(delta).min(n - 1);
        }
    }

    /// Sets the repository's SSH key, or Windows' ssh, and runs the failed action again.
    fn apply_ssh_fix(&mut self, windows_ssh: bool) {
        if self.git_busy() {
            return;
        }
        let Some(fix) = self.ssh_fix.take() else {
            return;
        };
        let selected = self.ssh_dialog.take().map_or(0, |d| d.selected);
        let setup: Setup = if windows_ssh {
            Box::new(ssh::use_windows_ssh)
        } else {
            let Some(key) = fix
                .report
                .as_ref()
                .and_then(|r| r.keys.get(selected))
                .map(|k| k.private.clone())
            else {
                return;
            };
            Box::new(move |p: &Path| ssh::use_key(p, &key))
        };
        match fix.retry {
            Some(OpKind::Pull) => self.pull(Some(setup)),
            Some(OpKind::Push) => self.push(Some(setup)),
            _ => self.run("Setting up SSH…", OpKind::Plain, move |p| {
                Ok(format!("{} Try again.", setup(p)?))
            }),
        }
    }
}

/// `out` under the note a setup step left, if any.
fn lead(note: Option<String>, out: String) -> String {
    match note {
        Some(note) => format!("{note}\n{out}"),
        None => out,
    }
}

fn commit_edit(s: &mut GitBro) -> &mut TextEdit {
    &mut s.commit
}

fn dialog_edit(s: &mut GitBro) -> &mut TextEdit {
    s.dialog
        .as_mut()
        .and_then(|d| d.input.as_mut())
        .expect("a dialog with an input")
}

fn commit_field_key(s: &mut GitBro, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // A focused Rune text field takes Command chords before the window's key handler.
    if ev.is_command('r') {
        s.toggle_recent();
        return true;
    }
    if ev.is_command('o') {
        s.open_repo(tx);
        return true;
    }
    if ev.is_command('f') && ev.mods.shift {
        s.toggle_fx_demo();
        return true;
    }
    // A multi-line commit message: Return starts the next line, Ctrl/Cmd+Enter submits.
    if ev.key == Key::Enter {
        if ev.mods.cmd || ev.mods.ctrl {
            s.do_commit();
            return true;
        }
        if !ev.mods.shift && !ev.mods.alt {
            let mut next = ev.clone();
            next.mods.shift = true;
            s.commit.key(&next, None);
            return true;
        }
    }
    false
}

fn dialog_field_key(s: &mut GitBro, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        s.close_dialog();
        return true;
    }
    false
}

fn login_user(s: &mut GitBro) -> &mut TextEdit {
    &mut s.login.as_mut().expect("an open login").user
}

fn login_answer(s: &mut GitBro) -> &mut TextEdit {
    &mut s.login.as_mut().expect("an open login").answer
}

fn login_field_key(s: &mut GitBro, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if ev.key == Key::Escape {
        s.cancel_login();
        return true;
    }
    false
}

/// Return in the user name field moves on to the password, unless that is filled in already.
fn login_user_submit(s: &mut GitBro, _tx: &mut Tx) {
    let Some(login) = &mut s.login else { return };
    if login.answer.text.is_empty() && !login.user.text.trim().is_empty() {
        login.user.focused = false;
        login.answer.focused = true;
    } else {
        s.submit_login();
    }
}

fn on_key(s: &mut GitBro, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.login.is_some() {
        return match ev.key {
            Key::Escape => {
                s.cancel_login();
                true
            }
            Key::Enter => {
                s.submit_login();
                true
            }
            _ => false,
        };
    }
    if s.ssh_dialog.is_some() {
        match ev.key {
            Key::Escape => s.close_ssh_fix(),
            Key::Down => s.step_ssh_key(1),
            Key::Up => s.step_ssh_key(-1),
            Key::Enter if s.ssh_report().is_some_and(|r| !r.keys.is_empty()) => {
                s.apply_ssh_fix(false)
            }
            _ => return false,
        }
        return true;
    }
    // Nothing to act on until the repository being opened is there.
    if s.loading.is_some() {
        return true;
    }
    if ev.is_command('r') {
        s.toggle_recent();
        return true;
    }
    if ev.is_command('o') {
        s.open_repo(tx);
        return true;
    }
    if ev.is_command('f') && ev.mods.shift {
        s.toggle_fx_demo();
        return true;
    }
    let plain = !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift;
    if !plain {
        return false;
    }
    // The repository picker takes the arrows and Return; Esc closes it like any modal.
    if s.recent_open {
        match ev.key {
            Key::Down => s.step_recent(1, tx),
            Key::Up => s.step_recent(-1, tx),
            Key::Enter => s.open_recent_selected(),
            Key::Escape => s.close_picker(),
            _ => return false,
        }
        return true;
    }
    match ev.key {
        Key::Down => {
            s.move_selection(1, tx);
            true
        }
        Key::Up => {
            s.move_selection(-1, tx);
            true
        }
        Key::Escape => {
            s.close_detail(tx);
            true
        }
        Key::Enter => {
            s.open_selected(tx);
            true
        }
        _ => false,
    }
}

/// Wait before the next periodic check; failures back off so a broken remote is not hammered.
fn check_delay(failures: u32) -> f64 {
    match failures {
        0 => REMOTE_CHECK_SECS,
        1 => REMOTE_CHECK_SECS * 3.0,
        _ => REMOTE_CHECK_SECS * 6.0,
    }
}

fn on_focus(s: &mut GitBro, focused: bool, _tx: &mut Tx) {
    s.focused = focused;
    if focused {
        // Re-read the working tree without touching the network.
        s.refresh();
        // A refocus only restarts the 10 s timer; it never fires a check itself.
        s.focus_resumed = true;
    } else {
        s.focus_resumed = false;
    }
}

fn poll(s: &mut GitBro, time: f64, tx: &mut Tx) -> bool {
    s.now = time;
    let mut changed = false;
    while let Ok(msg) = s.rx.try_recv() {
        changed |= handle(s, msg, tx);
    }
    if s.focus_resumed {
        s.next_check = time + check_delay(s.check_failures);
        s.focus_resumed = false;
    }
    if s.focused
        && time >= s.next_check
        && s.watch == RemoteWatch::Idle
        && !s.busy()
        && s.login.is_none()
        && s.ssh_dialog.is_none()
    {
        s.next_check = time + check_delay(s.check_failures);
        if s.snapshot.as_ref().is_some_and(|snap| snap.has_remote) {
            s.start_check(true);
        }
    }
    if time >= s.next_theme_check {
        s.next_theme_check = time + 1.0;
        let theme = Theme::current();
        if theme != s.theme {
            s.theme = theme;
            s.kit = theme.kit();
            changed = true;
        }
        tx.wake_after(Duration::from_secs(1));
    }
    // The commit field only exists in the working-tree diff; don't leave keyboard focus on it
    // once that view is gone.
    if s.commit.focused && !s.wip_visible() {
        s.commit.focused = false;
        changed = true;
    }
    // The WIP can vanish under an amend, e.g. when its changes were reverted elsewhere.
    if s.amend && !s.wip_visible() {
        s.end_amend();
        changed = true;
    }
    let (fx_changed, fresh_shown) = s.effects.tick(time, tx);
    changed |= fx_changed;
    if fresh_shown {
        // The new rows were drawn hidden once; now they animate in.
        s.history_version += 1;
    }
    changed
}

fn handle(s: &mut GitBro, msg: Msg, tx: &mut Tx) -> bool {
    match msg {
        Msg::Loaded {
            quiet,
            token,
            result,
        } => {
            // A check has already published newer remote-tracking refs.
            if token != s.snap_token {
                return false;
            }
            match result {
                Ok(snapshot) => {
                    if quiet && s.busy() {
                        return false;
                    }
                    if !quiet {
                        s.loading = None;
                    }
                    s.set_snapshot(snapshot);
                    if !quiet {
                        s.set_status(Status::Idle);
                        s.check_failures = 0;
                        s.next_check = s.now + REMOTE_CHECK_SECS;
                        s.start_check(false);
                    }
                    true
                }
                Err(err) => {
                    if quiet {
                        return false;
                    }
                    s.loading = None;
                    match err.downcast_ref::<git::NotARepo>() {
                        Some(git::NotARepo(dir)) => {
                            // Nothing of the previously open repository may stay on screen.
                            s.clear_repo();
                            s.no_repo = Some(dir.clone());
                            s.set_status(Status::Idle);
                        }
                        None => s.fail(format!("{err:#}")),
                    }
                    true
                }
            }
        }
        Msg::Checked {
            id,
            path,
            op_gen,
            result,
        } => {
            // A later check, a repository switch, or a pull took over.
            let current = s.watch == RemoteWatch::Checking
                && id == s.check_id
                && s.snapshot.as_ref().is_some_and(|snap| snap.path == path);
            if !current {
                return false;
            }
            s.watch = RemoteWatch::Idle;
            s.check_quiet = false;
            if op_gen != s.op_gen || s.busy() {
                s.next_check = s.now + check_delay(s.check_failures);
                return true;
            }
            match result {
                Ok(snapshot) => {
                    // Quiet rereads that started before this fetch must not restore old counts.
                    s.snap_token = s.snap_token.wrapping_add(1);
                    s.check_failures = 0;
                    s.next_check = s.now + REMOTE_CHECK_SECS;
                    s.set_snapshot(snapshot);
                    if matches!(&s.status, Status::Failed(msg) if msg.starts_with("Could not check the remote."))
                    {
                        s.set_status(Status::Idle);
                    }
                }
                Err(err) => {
                    let auth = err.downcast_ref::<ssh::AuthError>().cloned();
                    // The same key failure is on screen already, perhaps with its diagnosis
                    // from a push, or the dialog is busy with it.
                    let shown = s.ssh_fix.as_ref().map(|fix| &fix.error.host);
                    if auth.is_some()
                        && (s.ssh_dialog.is_some() || shown == auth.as_ref().map(|a| &a.host))
                    {
                        s.next_check = s.now + check_delay(s.check_failures.max(1));
                        return false;
                    }
                    let message = format!("Could not check the remote.\n{err:#}");
                    s.set_status(Status::Failed(message.clone()));
                    s.ssh_fix = auth.map(|error| SshFix {
                        error,
                        report: None,
                        diagnosing: false,
                        retry: None,
                        failed: None,
                    });
                    let first = s.check_failures == 0;
                    s.check_failures = s.check_failures.saturating_add(1);
                    s.next_check = s.now + check_delay(s.check_failures);
                    // Keep repeated background failures from spamming toasts.
                    if first && s.ssh_dialog.is_none() {
                        let (title, detail, full) = toast_parts(&message, false);
                        let action = s.ssh_fix.as_ref().map(|_| effects::ToastAction::FixSsh);
                        s.effects.toast(title, detail, full, false, action);
                    }
                }
            }
            true
        }
        Msg::Progress(text) => {
            if matches!(s.status, Status::Busy(_)) {
                s.set_status(Status::Busy(text));
                true
            } else {
                false
            }
        }
        Msg::Detail { oid, result } => {
            // The user may have moved on while this was loading.
            let Some(view) = s.detail.as_mut().filter(|d| d.oid == oid) else {
                return false;
            };
            view.data = match result {
                Ok(detail) => DetailData::Ready(Rc::new(detail)),
                Err(err) => DetailData::Failed(format!("{err:#}")),
            };
            // The commit panel mounts with this message. Land it in place.
            tx.instant();
            true
        }
        Msg::WipDetail { current, result } => {
            let wip = git::wip_oid();
            let Ok(detail) = result else { return false };
            let kept = current
                .as_ref()
                .and_then(|path| detail.files.iter().position(|f| f.path == *path));
            let bump = kept.is_none();
            let old_file = s.detail.as_ref().map_or(0, |v| v.file);
            let Some(view) = s.detail.as_mut().filter(|d| d.oid == wip) else {
                return false;
            };
            view.file = kept.unwrap_or_else(|| old_file.min(detail.files.len().saturating_sub(1)));
            view.data = DetailData::Ready(Rc::new(detail));
            if bump {
                s.diff_epoch += 1;
            }
            tx.instant();
            true
        }
        Msg::Op {
            kind,
            result,
            ssh,
            loaded,
        } => {
            let fx_mark = s.effects.busy_mark;
            let cancelled = std::mem::take(&mut s.login_cancelled);
            // Opening another repository while this command ran: its result belongs over there.
            let same_repo = match &loaded {
                Ok(snapshot) => {
                    s.loading.as_ref().is_none_or(|path| path == &snapshot.path)
                        && s.snapshot.as_ref().map(|current| &current.path) == Some(&snapshot.path)
                }
                Err(_) => s.loading.is_none() && s.snapshot.is_some(),
            };
            if s.watch == RemoteWatch::Pulling && same_repo {
                s.watch = RemoteWatch::Idle;
                s.check_quiet = false;
            }
            s.login_password = None;
            if !same_repo {
                return false;
            }
            if let Ok(snapshot) = loaded {
                s.set_snapshot(snapshot);
                s.reload_wip_detail();
            }
            let ok = result.is_ok();
            let auth = result
                .as_ref()
                .err()
                .and_then(|err| err.downcast_ref::<ssh::AuthError>())
                .filter(|_| !cancelled)
                .cloned();
            s.set_status(match &result {
                Ok(out) if out.is_empty() => Status::Done("Done".into()),
                Ok(out) => Status::Done(out.clone()),
                // git's own message would only say that no login was given.
                Err(err) if cancelled => Status::Failed(if err.chain().count() > 1 {
                    format!("{err}: sign-in cancelled.")
                } else {
                    "Sign-in cancelled.".into()
                }),
                Err(err) => Status::Failed(match (&auth, &ssh) {
                    (Some(auth), Some(report)) => ssh_failure(err, auth, report),
                    _ => format!("{err:#}"),
                }),
            });
            if let Some(error) = auth {
                // The outer context names the action, e.g. "Committed, but the push failed".
                let failed = result
                    .as_ref()
                    .err()
                    .filter(|err| err.chain().count() > 1)
                    .map(|err| err.to_string())
                    .or_else(|| match kind {
                        OpKind::Push => Some("Push failed".into()),
                        OpKind::Pull => Some("Pull failed".into()),
                        _ => None,
                    });
                s.ssh_fix = Some(SshFix {
                    error,
                    report: ssh.map(Rc::new),
                    diagnosing: false,
                    retry: matches!(kind, OpKind::Push | OpKind::Pull).then_some(kind),
                    failed,
                });
                // The user just asked for this, so the way out comes up at once instead of
                // waiting behind a button in the status bar.
                s.open_ssh_fix();
            }
            if ok && let OpKind::Commit { amend } = kind {
                s.commit.clear();
                s.amend = false;
                s.amend_prefill = None;
                // The working-tree view closes in this same update. Don't slide the history back in.
                tx.instant();
                // A rewritten commit that is already on the remote can only be replaced there.
                s.run("Pushing…", OpKind::Plain, move |p| {
                    git::push(p, amend).context("Committed, but the push failed")
                });
            }
            if ok && matches!(kind, OpKind::Push) {}
            op_feedback(s, fx_mark, ok);
            true
        }
        Msg::Init { created, loaded } => {
            match (created, loaded) {
                (Ok(_), Ok(snapshot)) => {
                    s.set_snapshot(snapshot);
                    s.set_status(Status::Done("Git repository created.".into()));
                    s.effects
                        .toast("Git repository created".into(), None, None, true, None);
                }
                (Err(err), _) | (_, Err(err)) => s.fail(format!("{err:#}")),
            }
            true
        }
        Msg::Askpass(request) => {
            s.ask_login(request);
            true
        }
        Msg::SshReport { path, report } => {
            if s.path().as_ref() != Some(&path) {
                return false;
            }
            // A newer failure, on another host, took the place of the one diagnosed.
            let Some(fix) = s
                .ssh_fix
                .as_mut()
                .filter(|fix| fix.error.host_name() == report.host)
            else {
                return false;
            };
            fix.diagnosing = false;
            fix.report = Some(Rc::new(report));
            true
        }
    }
}

/// The status line for an SSH key failure, with the diagnosis in place of the generic hint.
fn ssh_failure(err: &anyhow::Error, auth: &ssh::AuthError, report: &ssh::Report) -> String {
    let title = if err.chain().count() > 1 {
        // The outer context, e.g. "Committed, but the push failed".
        format!("{err}: {}", report.title)
    } else {
        report.title.clone()
    };
    git::explained(&title, &report.explanation, &auth.output)
}

/// Feedback for a finished operation on the button that started it, and a toast.
fn op_feedback(s: &mut GitBro, mark: Option<u32>, ok: bool) {
    match (mark, ok) {
        (Some(m @ (effects::MARK_PUSH | effects::MARK_PULL)), true) => {
            s.effects.shoot(m, ShotKind::Ripple);
            s.effects.shoot(m, ShotKind::Sparkles);
        }
        (Some(m), false) => s.effects.shoot(m, ShotKind::Error),
        _ => {}
    }
    // The SSH dialog says it all already, in front of everything.
    if s.ssh_dialog.is_some() {
        return;
    }
    let message = status_text(s);
    let (title, detail, full) = toast_parts(&message, ok);
    let action = s.ssh_fix.as_ref().map(|_| effects::ToastAction::FixSsh);
    s.effects.toast(title, detail, full, ok, action);
}

/// Where a toast title gets cut off.
const TOAST_TITLE_CHARS: usize = 34;

/// A toast's title and text from a status message: its first line, and what follows up to
/// the first empty line, which is where git's raw output starts. A first line too long for
/// the title is split after its first sentence or before a "what failed: why"; failing
/// that, a plain "Done" or "Failed" leads and the whole line goes below.
fn toast_parts(message: &str, ok: bool) -> (String, Option<String>, Option<String>) {
    let mut lines = message.trim().lines().map(str::trim);
    let first = lines.next().unwrap_or("");
    let mut detail: Vec<&str> = lines.take_while(|l| !l.is_empty()).collect();
    let fallback = if ok { "Done" } else { "Failed" };
    let fits = |head: &str| head.chars().count() <= TOAST_TITLE_CHARS;
    let title = if first.is_empty() {
        fallback.to_owned()
    } else if fits(first) {
        first.to_owned()
    } else {
        let sentence = first
            .split_once(". ")
            .map(|(head, tail)| (format!("{head}."), tail));
        // "fatal: …" names no failure; "Committed, but the push failed: …" does.
        let cause = first
            .split_once(": ")
            .filter(|(head, _)| head.contains(' '))
            .map(|(head, tail)| (head.to_owned(), tail));
        match sentence
            .filter(|(h, _)| fits(h))
            .or(cause.filter(|(h, _)| fits(h)))
        {
            Some((head, tail)) => {
                detail.insert(0, tail);
                head
            }
            None => {
                detail.insert(0, first);
                fallback.to_owned()
            }
        }
    };
    detail.truncate(2);
    let detail = detail.join("\n");
    let detail = (!detail.is_empty()).then_some(detail);
    let shown = match &detail {
        Some(d) => format!("{title}\n{d}"),
        None => title.clone(),
    };
    let full = (message.trim() != shown.trim()).then(|| message.trim().to_owned());
    (title, detail, full)
}

#[cfg(test)]
fn toast_text(message: &str, ok: bool) -> (String, Option<String>) {
    let (title, detail, _) = toast_parts(message, ok);
    (title, detail)
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

fn view(s: &GitBro, cx: &mut Cx<GitBro>) -> El {
    let t = s.theme;
    let k = &s.kit;
    let mut layers: Vec<El> = Vec::new();

    let main = if s.detail.is_some() {
        diff_view(s, cx, k, t)
    } else {
        history(s, cx, k, t)
    };
    let sidebar = if s.detail.is_some() {
        files_sidebar(s, k, t)
    } else {
        branch_sidebar(s, k, t, &mut layers)
    };
    let base = col()
        .key("gitbro-root")
        .w_full()
        .h_full()
        .fill(t.c(t.bg))
        .child(toolbar(s, k, t))
        .child(
            row()
                .grow(1.0)
                .w_full()
                .min_h(0.0)
                .child(sidebar)
                .child(main),
        );

    if s.recent_open {
        recent_picker(s, k, t, &mut layers);
    }
    if s.dialog.is_some() {
        dialog_view(s, k, t, &mut layers);
    }
    if s.about_open {
        about_view(k, t, &mut layers);
    }
    if s.ssh_dialog.is_some() {
        ssh_view(s, k, t, &mut layers);
    }
    if s.login.is_some() {
        login_view(s, k, t, &mut layers);
    }
    if let Some(path) = &s.loading {
        loading_view(path, k, t, &mut layers);
    }
    if let Some(toasts) = effects::toasts(s, k, t) {
        layers.push(toasts);
    }
    rune_kit::root(base, layers)
}

/// The empty field behind the history, welcome and "not a repository" screens.
fn field(el: El) -> El {
    // No entrance fade: the dither should be there, not fly in with the pane.
    el.effect(fx::FIELD).transition(Transition::none())
}

// ---------------------------------------------------------------------------
// Small shared pieces
// ---------------------------------------------------------------------------

fn xs(k: &Kit) -> TextStyle {
    TextStyle {
        size: 12.0,
        line_height: 16.0,
        ..k.ty.ui
    }
}

fn tiny(k: &Kit) -> TextStyle {
    TextStyle {
        size: 11.0,
        line_height: 14.0,
        ..k.ty.ui
    }
}

fn bold(style: TextStyle) -> TextStyle {
    TextStyle {
        weight: 700.0,
        ..style
    }
}

fn scroll_style(k: &Kit) -> ScrollBarStyle {
    ScrollBarStyle::from_kit(k)
        .thumb(k.c.border_strong)
        .thumb_hover(k.c.text_accent)
        .width(5.0)
        .hover_width(8.0)
}

fn separator(t: Theme) -> El {
    el().w_full().h(1.0).fill(t.c(t.border))
}

fn vseparator(t: Theme) -> El {
    el().w(1.0).h_full().fill(t.c(t.border))
}

fn label(k: &Kit, value: impl Into<String>, color: Color) -> El {
    text(value).font(k.ty.ui).color(color)
}

fn centered(k: &Kit, t: Theme, value: &'static str) -> El {
    col()
        .grow(1.0)
        .w_full()
        .center()
        .child(text(value).font(k.ty.ui).color(t.c(t.subtext)))
}

fn activate(mut e: El, enabled: bool, hover: Color) -> El {
    if enabled {
        e = e.hover(hover).press(hover).press_scale(0.96);
    } else {
        e = e.opacity(0.4);
    }
    e
}

fn tool_button(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    on_press: impl Fn(&mut GitBro) + 'static,
) -> El {
    tool_button_styled(
        k,
        t,
        icon_ref,
        value,
        enabled,
        k.ty.ui,
        t.c(t.text),
        on_press,
    )
}

fn tool_button_bold(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    on_press: impl Fn(&mut GitBro) + 'static,
) -> El {
    tool_button_styled(
        k,
        t,
        icon_ref,
        value,
        enabled,
        bold(k.ty.ui),
        t.c(t.text),
        on_press,
    )
}

fn tool_button_accent(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    on_press: impl Fn(&mut GitBro) + 'static,
) -> El {
    tool_button_styled(
        k,
        t,
        icon_ref,
        value,
        enabled,
        k.ty.ui,
        t.c(t.accent),
        on_press,
    )
}

#[allow(clippy::too_many_arguments)]
fn tool_button_styled(
    _k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    style: TextStyle,
    color: Color,
    on_press: impl Fn(&mut GitBro) + 'static,
) -> El {
    let value = value.into();
    let mut e = row()
        .h(28.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .role("button")
        .label(value.clone())
        .cursor(Cursor::Pointer)
        .child(icon(icon_ref, 14.0).color(color))
        .child(text(value).font(style).color(color));
    e = activate(e, enabled, t.c(t.selected));
    if enabled {
        e = e.on_press(on_press);
    }
    e
}

fn tool_button_tx(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    on_press: impl Fn(&mut GitBro, &mut Tx) + 'static,
) -> El {
    let value = value.into();
    let mut e = row()
        .h(28.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .role("button")
        .label(value.clone())
        .cursor(Cursor::Pointer)
        .child(icon(icon_ref, 14.0).color(t.c(t.text)))
        .child(label(k, value, t.c(t.text)));
    e = activate(e, enabled, t.c(t.selected));
    if enabled {
        e = e.on_press_tx(on_press);
    }
    e
}

fn primary_button(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    color: Color,
) -> El {
    let value = value.into();
    let mut e = row()
        .h(30.0)
        .px(12.0)
        .gap(6.0)
        .items_center()
        .justify_center()
        .role("button")
        .label(value.clone())
        .cursor(Cursor::Pointer)
        .fill(color)
        .child(icon(icon_ref, 14.0).color(t.c(t.bg)))
        .child(text(value).font(bold(k.ty.ui)).color(t.c(t.bg)));
    if enabled {
        e = e.hover(color.mix(Color::WHITE, 0.08)).press_scale(0.96);
    } else {
        e = e.opacity(0.4);
    }
    e
}

/// A count badge whose digits roll when it changes.
fn count_badge(k: &Kit, key: &str, arrow: &str, n: usize, color: Color) -> El {
    RollingText::new(key, format!("{arrow}{n}"))
        .font(tiny(k))
        .color(color)
        .value(n as f64)
        .build(k)
}

// ---------------------------------------------------------------------------
// Toolbar
// ---------------------------------------------------------------------------

/// The second beat on the branch chip: activity first, otherwise how far behind.
fn branch_note(s: &GitBro, behind: usize) -> Option<String> {
    match s.watch {
        RemoteWatch::Checking if !s.check_quiet => Some("checking…".into()),
        RemoteWatch::Pulling => Some("pulling…".into()),
        RemoteWatch::Idle | RemoteWatch::Checking if behind > 0 => Some(format!("{behind} behind")),
        RemoteWatch::Idle | RemoteWatch::Checking => None,
    }
}

fn toolbar(s: &GitBro, k: &Kit, t: Theme) -> El {
    let busy = s.git_busy();
    let merging = s.snapshot.as_ref().is_some_and(|s| s.merging);
    let name = s
        .snapshot
        .as_ref()
        .map(|s| &s.path)
        .or(s.no_repo.as_ref())
        .and_then(|p| p.file_name())
        .map_or("Open repository".to_owned(), |n| {
            n.to_string_lossy().into_owned()
        });
    let branch = s.head_name().map(str::to_owned);
    let behind = s
        .snapshot
        .as_ref()
        .and_then(|s| s.local.iter().find(|b| b.is_head))
        .map_or(0, |b| b.behind);

    let repo_button = tool_button_bold(k, t, &ic::FOLDER, name, true, |s| s.show_recent())
        .child(icon(&ic::CHEVRON_DOWN, 12.0).color(t.c(t.subtext)));

    let mut cols = vec![repo_button];
    if let Some(branch) = branch {
        let mut chip = row()
            .h(24.0)
            .px(8.0)
            .gap(6.0)
            .items_center()
            .fill(t.c(t.border))
            .child(icon(&ic::BRANCH, 13.0).color(t.c(t.accent)))
            .child(
                text(branch)
                    .font(k.ty.ui)
                    .color(t.c(t.accent))
                    .max_w(240.0)
                    .truncate(),
            );
        if let Some(note) = branch_note(s, behind) {
            chip = chip
                .child(text("·").font(k.ty.ui).color(t.c(t.subtext)))
                .child(text(note).font(k.ty.ui).color(t.c(t.accent)));
        }
        chip = chip.child(effects::slot(effects::MARK_BRANCH));
        cols.push(chip);
    }
    cols.push(el().grow(1.0));

    if merging {
        cols.push(
            row()
                .mr(8.0)
                .gap(6.0)
                .items_center()
                .child(icon(&ic::WARNING, 14.0).color(t.c(t.yellow)))
                .child(text("Merge interrupted").font(k.ty.ui).color(t.c(t.yellow))),
        );
        cols.push(tool_button(k, t, &ic::X, "Abort", !busy, |s| {
            s.run("Aborting merge…", OpKind::Plain, git::abort_merge)
        }));
    }

    col()
        .h(40.0)
        .w_full()
        .fill(t.c(t.surface))
        .child(
            row()
                .grow(1.0)
                .w_full()
                .px(8.0)
                .gap(4.0)
                .items_center()
                .children(cols),
        )
        .child(separator(t))
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

/// A section heading in the sidebar, drawn like the labels in the history: local branches
/// as a filled blue label with dark text, remotes framed in green, stashes framed in yellow
/// like the WIP.
#[allow(clippy::too_many_arguments)]
fn section_title(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    count: usize,
    color: Color,
    filled: bool,
) -> El {
    let ink = if filled { t.c(t.bg) } else { color };
    let mut label = row()
        .h(26.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .child(icon(icon_ref, 12.0).color(ink))
        .child(
            text(value.into().to_uppercase())
                .font(bold(tiny(k)))
                .color(ink)
                .grow(1.0)
                .truncate(),
        )
        .child(text(count.to_string()).font(bold(tiny(k))).color(ink));
    label = if filled {
        label.fill(color)
    } else {
        label.border(1.0, color).fill(color.alpha(0.08))
    };
    col().w_full().pt(14.0).pb(6.0).child(label)
}

/// A prominent button in the sidebar's sync footer.
#[allow(clippy::too_many_arguments)]
fn sync_button(
    k: &Kit,
    t: Theme,
    icon_ref: &'static rune::Icon,
    value: impl Into<String>,
    enabled: bool,
    active: bool,
    color: Color,
    on_press: impl Fn(&mut GitBro) + 'static,
) -> El {
    let value = value.into();
    let ink = if !enabled {
        t.c(t.subtext)
    } else if active {
        color
    } else {
        t.c(t.text)
    };
    let fill = if active {
        color.alpha(0.14)
    } else {
        t.c(t.border)
    };
    let border = if active {
        color.alpha(0.5)
    } else {
        t.c(t.border)
    };
    let mut e = row()
        .h(36.0)
        .grow(1.0)
        .min_w(0.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .justify_center()
        .role("button")
        .label(value.clone())
        .fill(fill)
        .border(1.0, border)
        .child(icon(icon_ref, 15.0).color(ink))
        .child(text(value).font(bold(k.ty.ui)).color(ink));
    if enabled {
        let hover = if active {
            color.alpha(0.24)
        } else {
            t.c(t.selected)
        };
        e = e
            .cursor(Cursor::Pointer)
            .hover(hover)
            .press(hover)
            .press_scale(0.96)
            .on_press(on_press);
    } else {
        e = e.opacity(0.4);
    }
    e
}

/// The persistent branch and sync area at the bottom of the sidebar: current branch,
/// ahead/behind counts, and large Pull/Push buttons.
fn sync_footer(s: &GitBro, k: &Kit, t: Theme) -> Option<El> {
    s.snapshot.as_ref()?;
    let busy = s.git_busy();
    let enabled = !busy;
    let branch = s.head_name().unwrap_or("No branch");
    let (ahead, behind) = s
        .snapshot
        .as_ref()
        .and_then(|snap| snap.local.iter().find(|b| b.is_head))
        .map_or((0, 0), |b| (b.ahead, b.behind));

    let mut info = row()
        .w_full()
        .gap(6.0)
        .items_center()
        .child(icon(&ic::BRANCH, 13.0).color(t.c(t.accent)))
        .child(
            text(branch.to_owned())
                .font(bold(k.ty.ui))
                .color(t.c(t.text))
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    let activity = match s.watch {
        RemoteWatch::Checking if !s.check_quiet => Some("checking…"),
        RemoteWatch::Pulling => Some("pulling…"),
        RemoteWatch::Idle | RemoteWatch::Checking => None,
    };
    if let Some(note) = activity {
        info = info
            .child(text(note).font(xs(k)).color(t.c(t.accent)))
            .child(effects::slot(effects::MARK_BRANCH));
    } else {
        if ahead > 0 {
            info = info.child(count_badge(k, "ahead-count", "↑", ahead, t.c(t.yellow)));
        }
        if behind > 0 {
            info = info.child(count_badge(k, "behind-count", "↓", behind, t.c(t.accent)));
        }
        if ahead == 0 && behind == 0 {
            info = info.child(text("in sync").font(xs(k)).color(t.c(t.subtext)));
        }
    }

    let mut pull = sync_button(
        k,
        t,
        &ic::PULL,
        "Pull",
        enabled,
        behind > 0,
        t.c(t.accent),
        |s| s.pull(None),
    )
    .child(effects::slot(effects::MARK_PULL));
    let mut push = sync_button(
        k,
        t,
        &ic::PUSH,
        "Push",
        enabled,
        ahead > 0,
        t.c(t.yellow),
        |s| s.push(None),
    )
    .child(effects::slot(effects::MARK_PUSH));
    if enabled && behind > 0 {
        pull = pull.child(effects::slot(effects::MARK_PULL_READY));
    }
    if enabled && ahead > 0 {
        push = push.child(effects::slot(effects::MARK_PUSH_READY));
    }

    Some(
        col().w_full().child(separator(t)).child(
            col().w_full().px(10.0).py(10.0).gap(8.0).child(info).child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(pull)
                    .child(push),
            ),
        ),
    )
}

fn branch_sidebar(s: &GitBro, k: &Kit, t: Theme, layers: &mut Vec<El>) -> El {
    let mut list = col().w_full().px(0.0).pb(8.0);

    if let Some(snapshot) = &s.snapshot {
        list = list.child(section_title(
            k,
            t,
            &ic::BRANCH,
            "Local",
            snapshot.local.len(),
            t.c(t.accent),
            true,
        ));
        for b in &snapshot.local {
            list = list.child(branch_item(s, k, t, b, false, layers));
        }
        if !snapshot.stashes.is_empty() {
            list = list.child(section_title(
                k,
                t,
                &ic::STASH,
                "Stashes",
                snapshot.stashes.len(),
                t.c(t.yellow),
                false,
            ));
            for stash in &snapshot.stashes {
                list = list.child(stash_item(s, k, t, stash, layers));
            }
        }
        // Remote branches are sorted by name, so each remote's branches are adjacent.
        let remote_of = |name: &str| {
            name.split_once('/')
                .map_or(name.to_owned(), |(r, _)| r.to_owned())
        };
        let mut current: Option<String> = None;
        for b in &snapshot.remote {
            let remote = remote_of(&b.name);
            if current.as_deref() != Some(remote.as_str()) {
                let count = snapshot
                    .remote
                    .iter()
                    .filter(|o| remote_of(&o.name) == remote)
                    .count();
                list = list.child(section_title(
                    k,
                    t,
                    &ic::CLOUD,
                    remote.clone(),
                    count,
                    t.c(t.green),
                    false,
                ));
                current = Some(remote);
            }
            list = list.child(branch_item(s, k, t, b, true, layers));
        }
    }

    row()
        .w(SIDEBAR_W)
        .min_w(SIDEBAR_W)
        .h_full()
        .fill(t.c(t.surface))
        .transition(Transition::none())
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .child(
                    col()
                        .key("sidebar-scroll")
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(list)
                        .scroll_bar_styled(scroll_style(k)),
                )
                .children(sync_footer(s, k, t)),
        )
        .child(vseparator(t))
}

/// A small button in a sidebar row, in its action's colour: muted at rest, full while the
/// pointer is on it. With `show_label` its label stands next to the icon; otherwise it shows
/// as a tooltip after a short hover.
#[allow(clippy::too_many_arguments)]
fn row_action(
    s: &GitBro,
    k: &Kit,
    t: Theme,
    key: String,
    icon_ref: &'static rune::Icon,
    tint: Color,
    label: impl Into<String>,
    show_label: bool,
    enabled: bool,
    on_press: impl Fn(&mut GitBro) + 'static,
    layers: &mut Vec<El>,
) -> El {
    let label = label.into();
    let hovered = key.clone();
    let rest = tint.mix(t.c(t.subtext), 0.4);
    // The button has a hover fill, which makes it the group its icon and text follow.
    let mut button = row()
        .key(key.clone())
        .h(22.0)
        .min_w(24.0)
        .gap(6.0)
        .items_center()
        .justify_center()
        .role("button")
        .label(label.clone())
        .child(icon(icon_ref, 13.0).color(rest).group_color(tint));
    if show_label {
        button = button.min_w(0.0).px(6.0).child(
            text(label.clone())
                .font(xs(k))
                .color(rest)
                .group_color(tint)
                .truncate(),
        );
    }
    let mut button = button
        .hover_delays(Duration::from_millis(400), Duration::ZERO)
        .on_hover_change(move |s: &mut GitBro, inside, _tx: &mut Tx| {
            if inside {
                s.tip = Some(hovered.clone());
            } else if s.tip.as_deref() == Some(hovered.as_str()) {
                s.tip = None;
            }
        });
    if enabled {
        button = button
            .cursor(Cursor::Pointer)
            .hover(t.c(t.selected))
            .on_press(on_press);
    } else {
        button = button.opacity(0.4);
    }
    if show_label {
        return button;
    }
    let open = s.tip.as_deref() == Some(key.as_str());
    Tooltip::new(format!("{key}-tip"))
        .trigger(button)
        .text(k, label)
        .open(open)
        .build(k, layers)
}

/// Shows `button` only while the pointer is over the entry it sits in (the nearest element with
/// a hover), so a delete button doesn't invite a stray click. It stays where it is, invisible.
fn on_hover_only(button: El) -> El {
    el().group_opacity(0.0, 1.0).child(button)
}

/// A sidebar entry: `title` on top, the row's buttons below it if it has any, the accent bar
/// on the left for the checked-out branch, and a hairline below that sets entries apart.
fn sidebar_entry(
    t: Theme,
    key: String,
    title: El,
    actions: Option<El>,
    selected: bool,
    current: bool,
) -> El {
    // The checked-out branch is tinted in the accent, the selected one lifted like a selected
    // commit; both at once mix the two.
    let accent = t.c(t.accent);
    let fill = match (current, selected) {
        (true, true) => t.c(t.selected).mix(accent, 0.25),
        (true, false) => t.c(t.surface).mix(accent, 0.14),
        (false, true) => t.c(t.selected),
        (false, false) => Color::TRANSPARENT,
    };
    let entry = row()
        .w_full()
        .items_stretch()
        .hover_group()
        .hover(if current {
            t.c(t.surface).mix(accent, 0.22)
        } else {
            t.c(t.border)
        })
        .fill(fill)
        .child(
            el().w(3.0)
                .fill(if current { accent } else { Color::TRANSPARENT }),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .pt(4.0)
                .pb(4.0)
                .child(title)
                .children(actions.map(|actions| {
                    actions
                        .h(22.0)
                        .w_full()
                        .pl(4.0)
                        .pr(6.0)
                        .gap(2.0)
                        .items_center()
                })),
        );
    col()
        .key(key)
        .w_full()
        .child(entry)
        .child(el().h(1.0).ml(12.0).fill(t.c(t.border)))
}

fn branch_item(
    s: &GitBro,
    k: &Kit,
    t: Theme,
    branch: &BranchInfo,
    remote: bool,
    layers: &mut Vec<El>,
) -> El {
    let target = BranchRef {
        name: branch.name.clone(),
        remote,
    };
    let selected = s.selected_branch.as_ref() == Some(&target);
    let current = branch.is_head && !remote;
    let key = format!("{}{}", if remote { "r:" } else { "l:" }, branch.name);
    // Remote branches sit under a heading with the remote's name.
    let display = if remote {
        branch
            .name
            .split_once('/')
            .map_or(branch.name.as_str(), |(_, b)| b)
            .to_owned()
    } else {
        branch.name.clone()
    };
    let mut badge = String::new();
    if branch.ahead > 0 {
        badge.push_str(&format!("↑{} ", branch.ahead));
    }
    if branch.behind > 0 {
        badge.push_str(&format!("↓{}", branch.behind));
    }

    let enabled = !s.git_busy();
    let doomed = target.name.clone();
    let delete = |layers: &mut Vec<El>| {
        on_hover_only(row_action(
            s,
            k,
            t,
            format!("{key}-delete"),
            &ic::TRASH,
            t.c(t.red),
            if remote {
                "Delete on the remote…"
            } else {
                "Delete…"
            },
            false,
            enabled,
            move |s| s.ask_delete_branch(doomed.clone(), remote),
            layers,
        ))
    };

    let mut title = row()
        .h(22.0)
        .w_full()
        .gap(8.0)
        .items_center()
        .pl(10.0)
        .pr(6.0)
        .child(
            text(display)
                .font(if current {
                    bold(k.ty.ui_compact)
                } else {
                    k.ty.ui_compact
                })
                .color(if current { t.c(t.accent) } else { t.c(t.text) })
                .grow(1.0)
                .truncate(),
        )
        .child(text(badge).font(tiny(k)).color(t.c(t.yellow)));

    // Checking out is a double press on the entry. Remote branches can only be deleted, so
    // they keep to one line; local ones get a second line for New branch or Merge.
    let actions = if remote {
        title = title.child(delete(layers));
        None
    } else if current {
        Some(row().child(row_action(
            s,
            k,
            t,
            format!("{key}-new"),
            &ic::BRANCH,
            t.c(t.accent),
            "New branch…",
            true,
            enabled,
            |s| s.ask_new_branch(),
            layers,
        )))
    } else {
        let mut actions = row();
        if let Some(head) = s.head_name() {
            let source = target.name.clone();
            actions = actions.child(row_action(
                s,
                k,
                t,
                format!("{key}-merge"),
                &ic::MERGE,
                t.c(t.green),
                format!("Merge into {head}…"),
                true,
                enabled,
                move |s| s.ask_merge(source.clone()),
                layers,
            ));
        }
        Some(actions.child(el().grow(1.0)).child(delete(layers)))
    };

    let clicked = branch.clone();
    let double = branch.clone();
    sidebar_entry(
        t,
        format!("branch-{key}"),
        title,
        actions,
        selected,
        current,
    )
    .cursor(Cursor::Pointer)
    .on_press_tx(move |s: &mut GitBro, tx: &mut Tx| {
        s.select_branch(&clicked, remote, tx);
    })
    .on_double_press(move |s: &mut GitBro| {
        if !double.is_head && !s.git_busy() {
            let (name, remote) = (double.name.clone(), remote);
            s.run("Checkout…", OpKind::Plain, move |p| {
                git::checkout(p, &name, remote)
            });
        }
    })
}

fn stash_item(s: &GitBro, k: &Kit, t: Theme, stash: &StashInfo, layers: &mut Vec<El>) -> El {
    let key = format!("s:{}", stash.index);
    // Git writes "WIP on main: abc1234 subject" or "On main: your name".
    let display = stash
        .message
        .strip_prefix("WIP on ")
        .or_else(|| stash.message.strip_prefix("On "))
        .unwrap_or(&stash.message)
        .to_owned();
    let enabled = !s.git_busy();
    let index = stash.index;
    let message = stash.message.clone();

    let actions = row()
        .child(row_action(
            s,
            k,
            t,
            format!("{key}-pop"),
            &ic::UNSTASH,
            t.c(t.yellow),
            "Pop",
            true,
            enabled,
            move |s| {
                s.run("Popping stash…", OpKind::Plain, move |p| {
                    git::stash_pop(p, index)
                });
            },
            layers,
        ))
        .child(el().grow(1.0))
        .child(on_hover_only(row_action(
            s,
            k,
            t,
            format!("{key}-delete"),
            &ic::TRASH,
            t.c(t.red),
            "Delete…",
            false,
            enabled,
            move |s| {
                s.open_dialog(DialogKind::DropStash {
                    index,
                    message: message.clone(),
                });
            },
            layers,
        )));
    let title = row()
        .h(20.0)
        .w_full()
        .pl(10.0)
        .pr(10.0)
        .items_center()
        .child(
            text(display)
                .font(k.ty.ui_compact)
                .color(t.c(t.text))
                .grow(1.0)
                .truncate(),
        );
    sidebar_entry(
        t,
        format!("stash-row-{key}"),
        title,
        Some(actions),
        false,
        false,
    )
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

fn history(s: &GitBro, cx: &mut Cx<GitBro>, k: &Kit, t: Theme) -> El {
    if let Some(dir) = &s.no_repo {
        return field(init_prompt(k, t, dir.clone(), s.git_busy()));
    }
    let Some(snapshot) = &s.snapshot else {
        return field(welcome(s, k, t));
    };

    let (show_author, show_date) = cx
        .layout_with("history-pane", |r| (r[2] >= 880.0, r[2] >= 640.0))
        .unwrap_or((false, false));
    let graph_w = GRAPH_PAD * 2.0 + LANE_W * s.graph.width as f32;
    let count = snapshot.commits.len();
    let version = s.history_version;
    let scroll_key = s.history_scroll_key();

    let body = if count == 0 {
        centered(k, t, "No commits yet.")
    } else {
        col()
            .key(scroll_key)
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(
                col()
                    .key("history-rows")
                    .growth(GrowthSpec::default())
                    .virtual_rows_version(version)
                    .virtual_rows(
                        count,
                        ROW_H,
                        |s: &GitBro, ix| {
                            let oid = s
                                .snapshot
                                .as_ref()
                                .and_then(|snap| snap.commits.get(ix))
                                .map_or(Oid::ZERO_SHA1, |c| c.oid);
                            Cow::Owned(format!("commit-{oid}"))
                        },
                        move |s: &GitBro, ix| {
                            history_row(s, &s.kit, s.theme, ix, graph_w, show_author, show_date)
                        },
                    ),
            )
            .scroll_bar_styled(scroll_style(k))
    };

    let mut pane = col()
        .key("history-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(body);
    if snapshot.truncated {
        pane = pane.child(
            row().px(12.0).py(4.0).child(
                text(format!(
                    "Showing only the newest {} commits.",
                    git::MAX_COMMITS
                ))
                .font(xs(k))
                .color(t.c(t.subtext)),
            ),
        );
    }
    pane
}

fn history_row(
    s: &GitBro,
    k: &Kit,
    t: Theme,
    ix: usize,
    graph_w: f32,
    show_author: bool,
    show_date: bool,
) -> El {
    let Some(snapshot) = &s.snapshot else {
        return el().h(ROW_H);
    };
    let Some(commit) = snapshot.commits.get(ix) else {
        return el().h(ROW_H);
    };
    let graph_row = s.graph.rows.get(ix).cloned().unwrap_or_default();
    let selected = s.selected == Some(commit.oid);
    let wip = commit.wip;

    let local_names: Vec<&str> = commit
        .refs
        .iter()
        .filter(|r| r.kind == RefKind::Local)
        .map(|r| r.name.as_str())
        .collect();
    let short_remote = |name: &str| {
        name.split_once('/')
            .map_or(name.to_owned(), |(_, b)| b.to_owned())
    };
    let mut refs: Vec<El> = Vec::new();
    for r in &commit.refs {
        // `main` and `origin/main` on the same commit read as one label with a cloud mark.
        if r.kind == RefKind::Remote && local_names.contains(&short_remote(&r.name).as_str()) {
            continue;
        }
        let synced = r.kind == RefKind::Local
            && commit
                .refs
                .iter()
                .any(|o| o.kind == RefKind::Remote && short_remote(&o.name) == r.name);
        let font = if r.is_head { bold(tiny(k)) } else { tiny(k) };
        let pill = match r.kind {
            RefKind::Local => row()
                .h(18.0)
                .px(4.0)
                .mr(4.0)
                .gap(2.0)
                .items_center()
                .fill(t.c(t.accent))
                .child(text(r.name.clone()).font(font).color(t.c(t.bg)))
                .children(synced.then(|| icon(&ic::CLOUD, 11.0).color(t.c(t.bg)))),
            RefKind::Remote => row()
                .h(18.0)
                .px(4.0)
                .mr(4.0)
                .gap(2.0)
                .items_center()
                .border(1.0, t.c(t.green))
                .child(icon(&ic::CLOUD, 11.0).color(t.c(t.green)))
                .child(text(r.name.clone()).font(font).color(t.c(t.green))),
            RefKind::Tag => row()
                .h(18.0)
                .px(4.0)
                .mr(4.0)
                .gap(2.0)
                .items_center()
                .fill(t.c(t.yellow))
                .child(icon(&ic::TAG, 11.0).color(t.c(t.bg)))
                .child(text(r.name.clone()).font(font).color(t.c(t.bg))),
            RefKind::Head => row()
                .h(18.0)
                .px(4.0)
                .mr(4.0)
                .items_center()
                .fill(t.c(t.red))
                .child(text(r.name.clone()).font(font).color(t.c(t.bg))),
        };
        refs.push(pill);
    }

    let graph = graph_shape(t, &graph_row, wip);
    let oid = commit.oid;
    let mut content = row()
        .h(ROW_H)
        .grow(1.0)
        .min_w(0.0)
        .items_center()
        .children(wip.then(|| {
            row()
                .h(16.0)
                .px(4.0)
                .mr(4.0)
                .center()
                .border(1.0, t.c(t.yellow))
                .child(text("WIP").font(tiny(k)).color(t.c(t.yellow)))
        }))
        .children(refs)
        .child(
            text(commit.summary.clone())
                .font(k.ty.ui_compact)
                .color(if wip { t.c(t.subtext) } else { t.c(t.text) })
                .grow(1.0)
                .truncate(),
        );
    // New commits slide in, one after the other; the graph stays put. A virtual list doesn't
    // play entrances, so the text is drawn hidden once and then springs to rest.
    if let Some(rank) = s.effects.fresh_rank(oid) {
        let hidden = s.effects.fresh_hidden();
        let delay = rank.min(12) as f32 * 0.06;
        let spring = rune::Spring::new(0.45, 0.15);
        content = row()
            .key(format!("fresh-{oid}-{}", s.effects.fresh_nonce))
            .h(ROW_H)
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .opacity(if hidden { 0.0 } else { 1.0 })
            .offset(if hidden { -16.0 } else { 0.0 }, 0.0)
            .opacity_motion(spring.delay(delay))
            .offset_motion(spring.delay(delay))
            .child(content);
    }

    let mut row_el = row()
        .key(format!("commit-row-{oid}"))
        .h(ROW_H)
        .w_full()
        .items_center()
        .pr(12.0)
        .cursor(Cursor::Pointer)
        .fill(if selected { t.c(t.selected) } else { t.c(t.bg) })
        .hover(t.c(t.border))
        .on_press_tx(move |s: &mut GitBro, tx: &mut Tx| {
            if let Some(ix) = s.commit_index(oid) {
                s.open_commit(ix, tx);
            }
        })
        .child(canvas(graph).w(graph_w).min_w(graph_w).h(ROW_H))
        .child(content);

    if show_author {
        row_el = row_el.child(
            text(commit.author.clone())
                .font(xs(k))
                .color(t.c(t.subtext))
                .w(120.0)
                .min_w(120.0)
                .pl(8.0)
                .truncate(),
        );
    }
    if show_date {
        row_el = row_el.child(
            text(commit.time.clone())
                .font(xs(k))
                .color(t.c(t.subtext))
                .w(140.0)
                .min_w(140.0)
                .pl(8.0)
                .truncate(),
        );
    }
    row_el.child(
        text(commit.short.clone())
            .font(tiny(k).mono())
            .color(t.c(t.subtext))
            .w(64.0)
            .min_w(64.0)
            .pl(8.0),
    )
}

fn graph_shape(t: Theme, row: &GraphRow, wip: bool) -> Shape {
    let mut shape = Shape::new();
    let lane_x = |lane: usize| GRAPH_PAD + LANE_W * lane as f32 + LANE_W / 2.0;
    let top = 0.0;
    let mid = ROW_H / 2.0;
    let bottom = ROW_H;
    let node_x = lane_x(row.lane);
    let node = [node_x, mid];

    for &(lane, c) in &row.through {
        shape = vbar(shape, lane_x(lane), top, bottom, t.lane(c));
    }
    for &(lane, c) in &row.incoming {
        let color = t.lane(c);
        let from = [lane_x(lane), top];
        shape = if lane == row.lane {
            vbar(shape, from[0], from[1], mid, color)
        } else {
            elbow_into(shape, from, node, color)
        };
    }
    for &(lane, c) in &row.outgoing {
        let color = t.lane(c);
        let to = [lane_x(lane), bottom];
        shape = if lane == row.lane {
            vbar(shape, node_x, mid, bottom, color)
        } else {
            elbow_out(shape, node, to, color)
        };
    }

    let color = t.lane(row.color);
    let x = (node_x - NODE / 2.0).round();
    let y = (mid - NODE / 2.0).round();
    if wip {
        shape = px(shape, x, y, NODE, BAR, color);
        shape = px(shape, x, y + NODE - BAR, NODE, BAR, color);
        shape = px(shape, x, y, BAR, NODE, color);
        px(shape, x + NODE - BAR, y, BAR, NODE, color)
    } else {
        shape = px(shape, x, y, NODE, NODE, color);
        px(shape, x, y, BAR, BAR, color.mix(Color::WHITE, 0.55))
    }
}

fn px(shape: Shape, x: f32, y: f32, w: f32, h: f32, color: Color) -> Shape {
    if w < 1.0 || h < 1.0 {
        return shape;
    }
    shape.fill([[x, y], [x + w, y], [x + w, y + h], [x, y + h]], color)
}

fn vbar(shape: Shape, cx: f32, y0: f32, y1: f32, color: Color) -> Shape {
    let (y0, y1) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
    let y = y0.round();
    px(
        shape,
        (cx - BAR / 2.0).round(),
        y,
        BAR,
        (y1.round() - y).max(BAR),
        color,
    )
}

fn hbar(shape: Shape, x0: f32, x1: f32, cy: f32, color: Color) -> Shape {
    let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
    let x = x0.round();
    px(
        shape,
        x,
        (cy - BAR / 2.0).round(),
        (x1.round() - x).max(BAR),
        BAR,
        color,
    )
}

/// Side lane into the node: down, then across.
fn elbow_into(shape: Shape, from: [f32; 2], to: [f32; 2], color: Color) -> Shape {
    let shape = vbar(shape, from[0], from[1], to[1], color);
    hbar(shape, from[0], to[0], to[1], color)
}

/// Node out to a side lane: across, then down.
fn elbow_out(shape: Shape, from: [f32; 2], to: [f32; 2], color: Color) -> Shape {
    let shape = hbar(shape, from[0], to[0], from[1], color);
    vbar(shape, to[0], from[1], to[1], color)
}

fn init_prompt(k: &Kit, t: Theme, dir: PathBuf, busy: bool) -> El {
    let name = dir.file_name().map_or_else(
        || dir.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let full = dir.to_string_lossy().into_owned();
    let target = dir.clone();
    col()
        .grow(1.0)
        .min_w(0.0)
        .w_full()
        .center()
        .px(24.0)
        .gap(12.0)
        .child(icon(&ic::FOLDER, 44.0).color(t.c(t.selected)))
        .child(
            text(name)
                .font(TextStyle {
                    size: 20.0,
                    weight: 700.0,
                    ..k.ty.ui
                })
                .color(t.c(t.text)),
        )
        .child(
            text(full)
                .font(xs(k))
                .color(t.c(t.subtext))
                .max_w(560.0)
                .truncate(),
        )
        .child(
            text("This folder is not a Git repository yet.")
                .font(k.ty.ui)
                .color(t.c(t.subtext)),
        )
        .child(
            tool_button_accent(
                k,
                t,
                &ic::BRANCH,
                "Create Git repository",
                !busy,
                move |s| {
                    s.init_repo(target.clone());
                },
            )
            .h(32.0)
            .px(12.0)
            .border(1.0, t.c(t.accent)),
        )
        .child(tool_button_tx(
            k,
            t,
            &ic::FOLDER,
            "Open another repository",
            true,
            |s, tx| s.open_repo(tx),
        ))
}

fn welcome(s: &GitBro, k: &Kit, t: Theme) -> El {
    let mut pane = col()
        .grow(1.0)
        .w_full()
        .center()
        .px(24.0)
        .gap(12.0)
        .child(icon(&ic::BRANCH, 44.0).color(t.c(t.selected)))
        .child(
            text("GitBro")
                .font(TextStyle {
                    size: 20.0,
                    weight: 700.0,
                    ..k.ty.ui
                })
                .color(t.c(t.text)),
        )
        .child(
            text("Open a repository to see its history.")
                .font(k.ty.ui)
                .color(t.c(t.subtext)),
        )
        .child(
            tool_button_tx(k, t, &ic::FOLDER, "Open repository", true, |s, tx| {
                s.open_repo(tx)
            })
            .h(32.0)
            .px(12.0)
            .border(1.0, t.c(t.selected)),
        );
    if !s.recent.is_empty() {
        pane = pane.child(
            col()
                .mt(12.0)
                .w_full()
                .max_w(440.0)
                .border(1.0, t.c(t.border))
                .child(
                    row()
                        .px(12.0)
                        .py(4.0)
                        .child(text("RECENT").font(tiny(k)).color(t.c(t.subtext))),
                )
                .children(recent_rows(s, k, t, "welcome")),
        );
    }
    pane
}

// ---------------------------------------------------------------------------
// Files sidebar and commit panel
// ---------------------------------------------------------------------------

fn files_sidebar(s: &GitBro, k: &Kit, t: Theme) -> El {
    let Some(view) = &s.detail else {
        return row().w(FILES_SIDEBAR_W);
    };
    let body = match &view.data {
        DetailData::Ready(d) => col()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .child(file_list(s, k, t, d, view))
            .children(d.wip.then(|| commit_panel(s, k, t, d))),
        DetailData::Loading => centered(k, t, "Loading…"),
        DetailData::Failed(_) => centered(k, t, "Failed to load"),
    };
    row()
        .w(FILES_SIDEBAR_W)
        .min_w(FILES_SIDEBAR_W)
        .h_full()
        .fill(t.c(t.surface))
        .transition(Transition::none())
        .child(
            col()
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .child(
                    row().h(40.0).px(8.0).items_center().child(
                        primary_button(k, t, &ic::ARROW_LEFT, "History", true, t.c(t.accent))
                            .on_press_tx(|s: &mut GitBro, tx: &mut Tx| s.close_detail(tx)),
                    ),
                )
                .child(body)
                .children(sync_footer(s, k, t)),
        )
        .child(vseparator(t))
}

fn file_list(s: &GitBro, k: &Kit, t: Theme, d: &Rc<CommitDetail>, view: &DetailView) -> El {
    let shown = d.files.len();
    let header = if d.files_total > shown {
        format!("{shown} of {} files", d.files_total)
    } else if d.files_total == 1 {
        "1 file".to_owned()
    } else {
        format!("{} files", d.files_total)
    };
    let count = d.files.len();
    let selected = view.file;
    let scope = s.files_scroll_key();

    let list = col()
        .key(scope)
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .key("file-rows")
                .growth(GrowthSpec::default())
                .virtual_rows(
                    count,
                    26.0,
                    |_s: &GitBro, ix| Cow::Owned(format!("file-{ix}")),
                    move |s: &GitBro, ix| {
                        let Some(DetailView {
                            data: DetailData::Ready(d),
                            ..
                        }) = s.detail.as_ref()
                        else {
                            return el().h(26.0);
                        };
                        let Some(file) = d.files.get(ix) else {
                            return el().h(26.0);
                        };
                        file_row(s, &s.kit, s.theme, ix, file, selected == ix)
                    },
                ),
        )
        .scroll_bar_styled(scroll_style(k));

    col()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(separator(t))
        .child(
            row()
                .h(24.0)
                .px(8.0)
                .gap(8.0)
                .items_center()
                .child(text(header).font(xs(k)).color(t.c(t.subtext)).grow(1.0))
                .child(
                    text(format!("+{}", d.added))
                        .font(xs(k))
                        .color(t.c(t.green)),
                )
                .child(
                    text(format!("−{}", d.removed))
                        .font(xs(k))
                        .color(t.c(t.red)),
                ),
        )
        .child(separator(t))
        .child(list)
}

fn file_row(s: &GitBro, k: &Kit, t: Theme, ix: usize, file: &FileDiff, selected: bool) -> El {
    let _ = s;
    let color = match file.status {
        'A' => t.green,
        'D' => t.red,
        'M' => t.yellow,
        _ => t.accent,
    };
    let path = std::path::Path::new(&file.path);
    let name = path
        .file_name()
        .map_or_else(|| file.path.clone(), |n| n.to_string_lossy().into_owned());
    let dir = match &file.old_path {
        Some(old) => format!("← {old}"),
        None => path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };

    row()
        .key(format!("file-row-{ix}"))
        .h(26.0)
        .w_full()
        .px(8.0)
        .gap(8.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .fill(if selected { t.c(t.selected) } else { t.c(t.bg) })
        .hover(t.c(t.border))
        .on_press(move |s: &mut GitBro| s.select_file(ix))
        .child(
            el().size(16.0, 16.0)
                .center()
                .fill(t.c(color).alpha(0.19))
                .child(
                    text(file.status.to_string())
                        .font(bold(tiny(k)))
                        .color(t.c(color)),
                ),
        )
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(8.0)
                .items_center()
                .child(
                    text(name)
                        .font(k.ty.ui_compact)
                        .color(t.c(t.text))
                        .truncate(),
                )
                .child(
                    text(dir)
                        .font(tiny(k))
                        .color(t.c(t.subtext))
                        .grow(1.0)
                        .truncate(),
                ),
        )
        .child(
            text(format!("+{}", file.added))
                .font(tiny(k))
                .color(t.c(t.green)),
        )
        .child(
            text(format!("−{}", file.removed))
                .font(tiny(k))
                .color(t.c(t.red)),
        )
}

fn commit_panel(s: &GitBro, k: &Kit, t: Theme, d: &Rc<CommitDetail>) -> El {
    let busy = s.git_busy();
    let snapshot = s.snapshot.as_ref();
    let has_remote = snapshot.is_some_and(|s| s.has_remote);
    let head = snapshot.and_then(|s| s.local.iter().find(|b| b.is_head));
    // Amend needs a commit to amend, and during a merge the next commit is the merge commit.
    let can_amend = head.is_some() && !snapshot.is_some_and(|s| s.merging);
    // An amended commit that the remote already has can only be replaced there.
    let rewrites_remote = s.amend && has_remote && head.is_some_and(|b| b.upstream && b.ahead == 0);
    let has_message = !s.commit.text.trim().is_empty();
    let info = match d.files_total {
        1 => "1 file changed".to_owned(),
        n => format!("{n} files changed"),
    };
    let label_text = match (s.amend, has_remote, rewrites_remote) {
        (false, false, _) => "Commit",
        (false, true, _) => "Commit & Push",
        (true, false, _) => "Amend",
        (true, true, false) => "Amend & Push",
        (true, true, true) => "Amend & Force-Push",
    };
    let amend_on = s.amend;

    let mut content = col().px(16.0).py(10.0).gap(8.0).w_full();
    if can_amend {
        content = content.child(
            row()
                .key("amend")
                .h(22.0)
                .gap(8.0)
                .items_center()
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut GitBro| s.set_amend(!amend_on))
                .child(
                    el().size(16.0, 16.0)
                        .center()
                        .border(
                            1.0,
                            if amend_on {
                                t.c(t.accent)
                            } else {
                                t.c(t.subtext)
                            },
                        )
                        .children(amend_on.then(|| el().size(8.0, 8.0).fill(t.c(t.accent)))),
                )
                .child(text("Amend last commit").font(k.ty.ui).color(t.c(t.text))),
        );
    }
    content = content
        .child(
            TextArea::new(&s.commit)
                .rows(4)
                .width(None)
                .placeholder("Commit message (first line is the title)")
                .on_edit(commit_edit)
                .on_submit(|s: &mut GitBro, _tx: &mut Tx| s.do_commit())
                .on_key(commit_field_key)
                .build(k),
        )
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(text(info).font(xs(k)).color(t.c(t.subtext)).grow(1.0))
                .child(text("Ctrl+Enter").font(xs(k)).color(t.c(t.subtext))),
        );
    if rewrites_remote {
        content = content.child(
            text("This commit is already on the remote. The push replaces it there (force-with-lease).")
                .font(xs(k))
                .color(t.c(t.yellow))
                .wrap(),
        );
    }
    content = content.child({
        let mut button = primary_button(
            k,
            t,
            &ic::COMMIT,
            label_text,
            has_message && !busy,
            if rewrites_remote {
                t.c(t.yellow)
            } else {
                t.c(t.accent)
            },
        )
        .w_full();
        if has_message && !busy {
            button = button.on_press(|s: &mut GitBro| s.do_commit());
        }
        button = button.child(effects::slot(effects::MARK_COMMIT));
        if has_message && !busy {
            button = button.child(effects::slot(if rewrites_remote {
                effects::MARK_WARN
            } else {
                effects::MARK_COMMIT_READY
            }));
        }
        button
    });
    content = content.child(
        row()
            .gap(8.0)
            .w_full()
            .child(
                tool_button(k, t, &ic::STASH, "Stash", !busy, |s| {
                    s.open_dialog(DialogKind::Stash)
                })
                .grow(1.0)
                .justify_center()
                .h(30.0)
                .border(1.0, t.c(t.border)),
            )
            .child(
                tool_button(k, t, &ic::TRASH, "Discard", !busy, |s| s.ask_discard())
                    .grow(1.0)
                    .justify_center()
                    .h(30.0)
                    .border(1.0, t.c(t.border)),
            ),
    );

    col()
        .w_full()
        .transition(Transition::none())
        .child(separator(t))
        .child(content)
}

// ---------------------------------------------------------------------------
// Diff view
// ---------------------------------------------------------------------------

fn diff_view(s: &GitBro, cx: &mut Cx<GitBro>, k: &Kit, t: Theme) -> El {
    let Some(view) = &s.detail else {
        return col().grow(1.0);
    };
    let pane_w = cx.layout_with("diff-pane", |r| r[2]).unwrap_or(800.0);
    let ix = s.commit_index(view.oid);
    let len = s.snapshot.as_ref().map_or(0, |s| s.commits.len());
    let title = match &view.data {
        DetailData::Ready(d) => d.summary.clone(),
        _ => "Commit".to_owned(),
    };

    let title_bar = col()
        .h(40.0)
        .w_full()
        .fill(t.c(t.surface))
        .child(
            row()
                .grow(1.0)
                .w_full()
                .pl(12.0)
                .pr(8.0)
                .gap(4.0)
                .items_center()
                .child(
                    text(title)
                        .font(bold(k.ty.ui))
                        .color(t.c(t.text))
                        .grow(1.0)
                        .truncate(),
                )
                .child(tool_button_tx(
                    k,
                    t,
                    &ic::CHEVRON_UP,
                    "Newer",
                    ix.is_some_and(|i| i > 0),
                    |s, tx| s.open_adjacent(-1, tx),
                ))
                .child(tool_button_tx(
                    k,
                    t,
                    &ic::CHEVRON_DOWN,
                    "Older",
                    ix.is_some_and(|i| i + 1 < len),
                    |s, tx| s.open_adjacent(1, tx),
                )),
        )
        .child(separator(t));

    let body = match &view.data {
        DetailData::Loading => centered(k, t, "Loading commit…"),
        DetailData::Failed(err) => col()
            .padding(12.0)
            .child(text(err.clone()).font(k.ty.ui).color(t.c(t.red))),
        DetailData::Ready(d) => col()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .children((!d.wip).then(|| commit_meta(k, t, d)))
            .child(diff_pane(s, k, t, d, view, pane_w)),
    };

    col()
        .key("diff-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .transition(Transition::none())
        .child(title_bar)
        .child(body)
}

fn commit_meta(k: &Kit, t: Theme, d: &Rc<CommitDetail>) -> El {
    let full = d.id.clone();
    let short: String = d.id.chars().take(10).collect();
    let parents = if d.parents.is_empty() {
        "Root commit".to_owned()
    } else {
        format!("Parent: {}", d.parents.join(", "))
    };
    let mut inner = col().gap(4.0).w_full().px(12.0).py(8.0).child(
        row()
            .flex_wrap()
            .items_center()
            .gaps(4.0, 16.0)
            .child(
                text(format!("{} <{}>", d.author, d.email))
                    .font(xs(k))
                    .color(t.c(t.text)),
            )
            .child(text(d.time.clone()).font(xs(k)).color(t.c(t.subtext)))
            .child(text(parents).font(xs(k)).color(t.c(t.subtext)))
            .child(
                row()
                    .key("copy-hash")
                    .gap(6.0)
                    .items_center()
                    .cursor(Cursor::Pointer)
                    .hover(t.c(t.border))
                    .on_press_tx(move |s: &mut GitBro, tx: &mut Tx| {
                        tx.copy(&full);
                        s.set_status(Status::Done("Hash copied".into()));
                        s.effects
                            .toast("Hash copied".into(), None, None, true, None);
                    })
                    .child(text(short).font(tiny(k).mono()).color(t.c(t.accent)))
                    .child(icon(&ic::COPY, 12.0).color(t.c(t.accent))),
            ),
    );
    if !d.body.is_empty() {
        inner = inner.child(
            col()
                .key("commit-body-scroll")
                .max_h(84.0)
                .w_full()
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(text(d.body.clone()).font(k.ty.ui).color(t.c(t.text)).wrap())
                .scroll_bar_styled(scroll_style(k)),
        );
    }
    col().w_full().child(inner).child(separator(t))
}

fn diff_pane(
    s: &GitBro,
    k: &Kit,
    t: Theme,
    d: &Rc<CommitDetail>,
    view: &DetailView,
    pane_w: f32,
) -> El {
    let Some(file) = d.files.get(view.file) else {
        return centered(k, t, "No files changed");
    };

    let header = col()
        .h(24.0)
        .w_full()
        .child(
            row()
                .grow(1.0)
                .w_full()
                .px(12.0)
                .gap(8.0)
                .items_center()
                .child(
                    text(file.path.clone())
                        .font(xs(k))
                        .color(t.c(t.text))
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    text(format!("+{}", file.added))
                        .font(xs(k))
                        .color(t.c(t.green)),
                )
                .child(
                    text(format!("−{}", file.removed))
                        .font(xs(k))
                        .color(t.c(t.red)),
                ),
        )
        .child(separator(t));

    let content = if file.binary {
        centered(k, t, "Binary file")
    } else if file.lines.is_empty() {
        centered(k, t, "No text changes")
    } else {
        let widest = file
            .lines
            .iter()
            .map(|l| l.text.chars().count())
            .max()
            .unwrap_or(0);
        let content_w = (48.0 * 2.0 + 14.0 + 16.0 + widest as f32 * 13.0 * 0.6).max(pane_w);
        let count = file.lines.len();
        let scope = s.diff_scroll_key();
        col()
            .key(scope)
            .grow(1.0)
            .min_h(0.0)
            .min_w(0.0)
            .w_full()
            .scroll_xy()
            .child(
                col()
                    .key("diff-rows")
                    .growth(GrowthSpec::default())
                    .w(content_w)
                    .virtual_rows(
                        count,
                        20.0,
                        |_s: &GitBro, ix| Cow::Owned(format!("diff-line-{ix}")),
                        move |s: &GitBro, ix| diff_row(s, &s.kit, s.theme, ix, content_w),
                    ),
            )
            .scroll_bar_styled(scroll_style(k))
    };

    col()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(content)
}

fn diff_row(s: &GitBro, k: &Kit, t: Theme, ix: usize, content_w: f32) -> El {
    let Some(DetailView {
        data: DetailData::Ready(d),
        file,
        ..
    }) = s.detail.as_ref()
    else {
        return el().h(20.0);
    };
    let Some(line) = d.files.get(*file).and_then(|f| f.lines.get(ix)) else {
        return el().h(20.0);
    };
    diff_line_row(k, t, ix, line, content_w)
}

fn diff_line_row(k: &Kit, t: Theme, ix: usize, line: &DiffLine, content_w: f32) -> El {
    let (tint, fg, sign) = match line.kind {
        LineKind::Add => (Some(t.c(t.green).alpha(0.19)), t.c(t.text), "+"),
        LineKind::Del => (Some(t.c(t.red).alpha(0.19)), t.c(t.text), "-"),
        LineKind::Hunk => (Some(t.c(t.accent).alpha(0.13)), t.c(t.accent), ""),
        LineKind::Note => (None, t.c(t.subtext), ""),
        LineKind::Context => (None, t.c(t.text), " "),
    };
    let mono = tiny(k).mono();
    let number = |n: Option<u32>| {
        text(n.map(|n| n.to_string()).unwrap_or_default())
            .font(mono)
            .color(t.c(t.subtext))
            .w(48.0)
            .min_w(48.0)
            .pr(8.0)
            .align(Align::End)
    };
    let mut row_el = row()
        .key(format!("diff-row-{ix}"))
        .h(20.0)
        .w(content_w)
        .items_center()
        .child(number(line.old))
        .child(number(line.new))
        .child(text(sign).font(mono).color(fg).w(14.0).min_w(14.0))
        .child(text(line.text.clone()).font(mono).color(fg).pr(16.0));
    if let Some(c) = tint {
        row_el = row_el.fill(c);
    }
    row_el
}

// ---------------------------------------------------------------------------
// Recent repositories
// ---------------------------------------------------------------------------

fn recent_rows(s: &GitBro, k: &Kit, t: Theme, prefix: &str) -> Vec<El> {
    s.recent
        .iter()
        .enumerate()
        .map(|(ix, path)| {
            let name = path.file_name().map_or_else(
                || path.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let dir = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let target = path.clone();
            let remove = path.clone();
            row()
                .key(format!("{prefix}-recent-{ix}"))
                .h(32.0)
                .w_full()
                .pl(12.0)
                .pr(4.0)
                .gap(8.0)
                .items_center()
                .cursor(Cursor::Pointer)
                .hover(t.c(t.selected))
                .on_press(move |s: &mut GitBro| s.open_path(target.clone()))
                .child(icon(&ic::FOLDER, 14.0).color(t.c(t.subtext)))
                .child(text(name).font(bold(k.ty.ui_compact)).color(t.c(t.text)))
                .child(
                    text(dir)
                        .font(tiny(k))
                        .color(t.c(t.subtext))
                        .grow(1.0)
                        .truncate(),
                )
                .child(on_hover_only(
                    el().key(format!("{prefix}-recent-x-{ix}"))
                        .size(24.0, 24.0)
                        .center()
                        .cursor(Cursor::Pointer)
                        .hover(t.c(t.border))
                        .role("button")
                        .label("Remove from list")
                        .on_press(move |s: &mut GitBro| s.forget_recent(&remove))
                        .child(icon(&ic::TRASH, 12.0).color(t.c(t.subtext))),
                ))
        })
        .collect()
}

/// `dir` with the home folder written as `~`, which keeps the paths in the picker short.
fn short_dir(dir: &Path) -> String {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(rest) = home.and_then(|h| dir.strip_prefix(h).ok()) {
        let rest = rest.to_string_lossy();
        if rest.is_empty() {
            return "~".into();
        }
        return format!("~{}{rest}", std::path::MAIN_SEPARATOR);
    }
    dir.to_string_lossy().into_owned()
}

/// One repository in the picker: its name, where it is, and a button that forgets it.
fn picker_row(s: &GitBro, k: &Kit, t: Theme, ix: usize, path: &Path, tips: &mut Vec<El>) -> El {
    let current = s.snapshot.as_ref().is_some_and(|snap| snap.path == path);
    let name = path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let dir = path.parent().map(short_dir).unwrap_or_default();
    let target = path.to_path_buf();
    let remove = path.to_path_buf();

    let mut title = row()
        .gap(8.0)
        .items_center()
        .child(text(name).font(bold(k.ty.ui)).color(t.c(t.text)).truncate());
    if current {
        title = title.child(text("OPEN").font(tiny(k)).color(t.c(t.accent)));
    }
    let mut entry = row()
        .key(format!("picker-recent-{ix}"))
        .h(52.0)
        .w_full()
        .pl(16.0)
        .pr(8.0)
        .gap(12.0)
        .items_center()
        .cursor(Cursor::Pointer)
        .hover(t.c(t.selected))
        .on_press(move |s: &mut GitBro| s.open_path(target.clone()))
        .child(icon(&ic::FOLDER, 16.0).color(if current {
            t.c(t.accent)
        } else {
            t.c(t.subtext)
        }))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(title)
                .child(text(dir).font(tiny(k)).color(t.c(t.subtext)).truncate()),
        )
        .child(on_hover_only(row_action(
            s,
            k,
            t,
            format!("picker-recent-x-{ix}"),
            &ic::TRASH,
            t.c(t.red),
            "Remove from list",
            false,
            true,
            move |s| s.forget_recent(&remove),
            tips,
        )));
    if ix == s.recent_sel {
        entry = entry.fill(t.c(t.selected));
    }
    entry
}

/// The repository picker: a modal card with the recent repositories, opened from the
/// repository button in the toolbar or with Ctrl+R.
fn recent_picker(s: &GitBro, k: &Kit, t: Theme, layers: &mut Vec<El>) {
    // Tooltips go on top of the picker's layer, so they are collected and pushed after it.
    let mut tips = Vec::new();
    let header = row()
        .w_full()
        .pl(16.0)
        .pr(8.0)
        .h(48.0)
        .items_center()
        .child(
            text("Repositories")
                .font(bold(k.ty.ui))
                .color(t.c(t.text))
                .grow(1.0),
        )
        .child(
            el().size(28.0, 28.0)
                .center()
                .role("button")
                .label("Close")
                .cursor(Cursor::Pointer)
                .hover(t.c(t.border))
                .on_press(|s: &mut GitBro| s.close_picker())
                .child(icon(&ic::X, 14.0).color(t.c(t.subtext))),
        );

    let list = if s.recent.is_empty() {
        col().w_full().px(16.0).py(20.0).child(
            text("No recent repositories yet. Repositories you open show up here.")
                .font(k.ty.ui)
                .color(t.c(t.subtext))
                .wrap(),
        )
    } else {
        col()
            .key("recent-scroll")
            .w_full()
            .min_h(0.0)
            .shrink()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .children(
                s.recent
                    .iter()
                    .enumerate()
                    .map(|(ix, path)| picker_row(s, k, t, ix, path, &mut tips)),
            )
            .scroll_bar_styled(scroll_style(k))
    };

    let footer = row()
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .items_center()
        .child(tool_button(k, t, &ic::BRANCH, "About GitBro", true, |s| {
            s.close_picker();
            s.about_open = true;
        }))
        .child(el().grow(1.0))
        .child(
            primary_button(k, t, &ic::PLUS, "Open folder…", true, t.c(t.accent)).on_press_tx(
                |s: &mut GitBro, tx: &mut Tx| {
                    s.close_picker();
                    s.open_repo(tx);
                },
            ),
        );

    let card = col()
        .key("recent-card")
        .w_full()
        .max_w(560.0)
        .min_h(0.0)
        .shrink()
        .fill(t.c(t.surface))
        .border(1.0, t.c(t.selected))
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.35))
        // Presses on the card itself must not reach the backdrop behind it.
        .on_press(|_: &mut GitBro| {})
        .child(header)
        .child(separator(t))
        .child(list)
        .child(separator(t))
        .child(footer);

    // A column, so the card shrinks to the window's height and the list scrolls inside it.
    layers.push(
        col()
            .key("recent-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(16.0)
            .center()
            .frosted()
            .on_press(|s: &mut GitBro| s.close_picker())
            .modal(false, |s: &mut GitBro| s.close_picker())
            .child(card),
    );
    layers.append(&mut tips);
}

// ---------------------------------------------------------------------------
// Dialog
// ---------------------------------------------------------------------------

/// "One commit" or "3 commits", for dialog notes.
fn commits(n: usize) -> String {
    match n {
        1 => "One commit".to_owned(),
        n => format!("{n} commits"),
    }
}

fn dialog_view(s: &GitBro, k: &Kit, t: Theme, layers: &mut Vec<El>) {
    let Some(dialog) = &s.dialog else { return };
    let (title, note, confirm, confirm_icon, danger) = match &dialog.kind {
        DialogKind::NewBranch { from } => (
            "New branch".to_owned(),
            format!("Starts at “{from}” and is checked out right away. Uncommitted changes come along."),
            "Create",
            &ic::BRANCH,
            false,
        ),
        DialogKind::Stash => (
            "Stash changes".to_owned(),
            "All changes, including new files, go into a stash. You will find it afterwards in the sidebar under “Stashes”."
                .to_owned(),
            "Stash",
            &ic::STASH,
            false,
        ),
        DialogKind::Discard { files, merging } => (
            "Discard all changes?".to_owned(),
            format!(
                "{} Everything goes back to the last commit and new files are deleted.{} This cannot be undone.",
                match files {
                    1 => "One file with changes:".to_owned(),
                    n => format!("{n} files with changes:"),
                },
                if *merging { " The open merge is aborted." } else { "" },
            ),
            "Discard",
            &ic::TRASH,
            true,
        ),
        DialogKind::DeleteBranch {
            name,
            unique,
            remote,
        } => (
            if *remote {
                format!("Delete “{name}” on the remote?")
            } else {
                format!("Delete branch “{name}”?")
            },
            format!(
                "{}{}",
                if *remote {
                    "The branch is deleted on the remote, for everyone who works with it. Local branches stay. "
                } else {
                    ""
                },
                match unique {
                    0 => "Everything in this branch is also reachable elsewhere (another branch, remote or tag). Nothing is lost.".to_owned(),
                    1 => "One commit exists only in this branch and is lost when it is deleted.".to_owned(),
                    n => format!("{n} commits exist only in this branch and are lost when it is deleted."),
                },
            ),
            "Delete",
            &ic::TRASH,
            true,
        ),
        DialogKind::DropStash { message, .. } => (
            "Delete stash?".to_owned(),
            format!("“{message}” is removed permanently. The changes saved in it are lost."),
            "Delete",
            &ic::TRASH,
            true,
        ),
        DialogKind::Merge {
            source,
            into,
            incoming,
            fast_forward,
        } => (
            format!("Merge “{source}” into “{into}”?"),
            match (incoming, fast_forward) {
                (0, _) => format!("“{into}” already contains everything in “{source}”. Nothing changes."),
                (n, true) => format!(
                    "{} from “{source}” come into “{into}”. “{into}” only moves forward, no merge commit is created.",
                    commits(*n),
                ),
                (n, false) => format!(
                    "{} from “{source}” come into “{into}” with a new merge commit. If both branches changed the same lines, you resolve the conflicts afterwards.",
                    commits(*n),
                ),
            },
            "Merge",
            &ic::MERGE,
            false,
        ),
    };
    let ready = match &dialog.kind {
        DialogKind::NewBranch { .. } => dialog
            .input
            .as_ref()
            .is_some_and(|i| !i.text.trim().is_empty()),
        DialogKind::Merge { incoming, .. } => *incoming > 0,
        _ => true,
    };
    let busy = s.git_busy();
    let placeholder = match &dialog.kind {
        DialogKind::NewBranch { .. } => "Branch name",
        DialogKind::Stash => "Name (optional)",
        _ => "",
    };

    let mut card = col()
        .key("dialog-card")
        .w_full()
        .max_w(440.0)
        .padding(16.0)
        .gap(12.0)
        .fill(t.c(t.surface))
        .border(1.0, t.c(t.selected))
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.35))
        // Presses on the card itself must not reach the backdrop behind it.
        .on_press(|_: &mut GitBro| {});
    if s.fx_demo {
        card = card.child(effects::glass_slot(effects::MARK_DIALOG));
    }
    card = card
        .child(text(title).font(bold(k.ty.ui)).color(t.c(t.text)))
        .child(text(note).font(k.ty.ui).color(t.c(t.subtext)).wrap());
    if let Some(input) = &dialog.input {
        card = card.child(
            TextInput::new(input)
                .width(None)
                .placeholder(placeholder)
                .on_edit(dialog_edit)
                .on_submit(|s: &mut GitBro, _tx: &mut Tx| s.confirm_dialog())
                .on_key(dialog_field_key)
                .build(k),
        );
    }

    let cancel = tool_button(k, t, &ic::X, "Cancel", true, |s| s.close_dialog())
        .h(30.0)
        .border(1.0, t.c(t.border));
    let mut confirm_button = primary_button(
        k,
        t,
        confirm_icon,
        confirm,
        ready && !busy,
        if danger { t.c(t.red) } else { t.c(t.accent) },
    );
    if ready && !busy {
        confirm_button = confirm_button
            .default_button()
            .on_press(|s: &mut GitBro| s.confirm_dialog());
    }
    card = card.child(
        row()
            .justify_end()
            .gap(8.0)
            .w_full()
            .child(cancel)
            .child(confirm_button),
    );

    // One full-window modal layer: the dimmed backdrop closes on a press, the card consumes
    // presses inside it, and the modal keeps the view underneath inert.
    layers.push(
        el().key("dialog-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(16.0)
            .center()
            .frosted()
            .on_press(|s: &mut GitBro| s.close_dialog())
            .modal(false, |s: &mut GitBro| s.close_dialog())
            .child(card),
    );
}

/// Name, version, what GitBro is for, and where it lives; all of it from `Cargo.toml`.
fn about_view(k: &Kit, t: Theme, layers: &mut Vec<El>) {
    const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
    let line = |value: String| text(value).font(k.ty.ui).color(t.c(t.subtext)).wrap();
    let card = col()
        .key("about-card")
        .w_full()
        .max_w(400.0)
        .padding(20.0)
        .gap(10.0)
        .items_center()
        .fill(t.c(t.surface))
        .border(1.0, t.c(t.selected))
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.35))
        .on_press(|_: &mut GitBro| {})
        .child(icon(&ic::BRANCH, 36.0).color(t.c(t.accent)))
        .child(
            row()
                .gap(8.0)
                .items_center()
                .child(
                    text("GitBro")
                        .font(TextStyle {
                            size: 18.0,
                            weight: 700.0,
                            ..k.ty.ui
                        })
                        .color(t.c(t.text)),
                )
                .child(
                    text(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .font(k.ty.ui)
                        .color(t.c(t.subtext)),
                ),
        )
        .child(line(format!("{}.", env!("CARGO_PKG_DESCRIPTION"))))
        .child(line(format!(
            "Built with Rune · {} license",
            env!("CARGO_PKG_LICENSE")
        )))
        .child(
            row()
                .mt(6.0)
                .gap(8.0)
                .child(
                    tool_button(k, t, &ic::X, "Close", true, |s| s.about_open = false)
                        .h(30.0)
                        .border(1.0, t.c(t.border)),
                )
                .child(
                    primary_button(k, t, &ic::CLOUD, "GitHub", true, t.c(t.accent)).on_press_tx(
                        |_: &mut GitBro, tx: &mut Tx| {
                            let _ = tx.open_url(REPOSITORY);
                        },
                    ),
                ),
        );
    layers.push(
        el().key("about-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(16.0)
            .center()
            .frosted()
            .on_press(|s: &mut GitBro| s.about_open = false)
            .modal(false, |s: &mut GitBro| s.about_open = false)
            .child(card),
    );
}

/// Covers the window while a repository opens: a spinning ring and the repository's name.
/// It takes every press and key, so nothing of the previous repository can be acted on.
fn loading_view(path: &Path, k: &Kit, t: Theme, layers: &mut Vec<El>) {
    const SPIN: f32 = 40.0;
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let spinner = el()
        .role("progressbar")
        .label("Loading repository")
        .size(SPIN, SPIN)
        .child(
            icon(&ic::RING, SPIN)
                .absolute(0.0, 0.0)
                .color(t.c(t.accent))
                .opacity(0.2),
        )
        .child(
            icon(&ic::ARC, SPIN)
                .absolute(0.0, 0.0)
                .color(t.c(t.accent))
                .looping(LoopSpec::rotation(0.9)),
        );
    let card = col()
        .key("loading-card")
        .w_full()
        .max_w(360.0)
        .padding(24.0)
        .gap(12.0)
        .items_center()
        .fill(t.c(t.surface))
        .border(1.0, t.c(t.selected))
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.35))
        .child(spinner)
        .child(
            text(format!("Opening {name}"))
                .font(bold(k.ty.ui))
                .color(t.c(t.text))
                .truncate(),
        )
        .child(
            text(path.display().to_string())
                .font(xs(k))
                .color(t.c(t.subtext))
                .truncate(),
        )
        .child(effects::slot(effects::MARK_LOADING));
    layers.push(
        el().key("loading-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(16.0)
            .center()
            .frosted()
            .on_press(|_: &mut GitBro| {})
            .modal(false, |_: &mut GitBro| {})
            .child(card),
    );
}

/// The login dialog for a git or ssh prompt. Unlike `dialog_view`, a press beside the card
/// does not close it: that would cancel the operation behind it by accident.
fn login_view(s: &GitBro, k: &Kit, t: Theme, layers: &mut Vec<El>) {
    let Some(login) = &s.login else { return };
    let github = |host: &str| host == "github.com";
    let (title, note, confirm, ready) = match &login.prompt {
        Prompt::Username { host } => (
            format!("Sign in to {host}"),
            format!(
                "Git needs a login for {host} to continue. GitBro hands it to Git and keeps nothing.{}",
                if github(host) {
                    " GitHub takes a personal access token here, not your account password."
                } else {
                    ""
                }
            ),
            "Sign in",
            !login.user.text.trim().is_empty(),
        ),
        Prompt::Password { host, user } => (
            format!("Sign in to {host}"),
            format!(
                "Git needs the password{} to continue.{}",
                user.as_ref()
                    .map(|u| format!(" for “{u}”"))
                    .unwrap_or_default(),
                if github(host) {
                    " GitHub takes a personal access token here, not your account password."
                } else {
                    ""
                }
            ),
            "Sign in",
            true,
        ),
        Prompt::TrustHost { text } => (
            "Trust this server?".to_owned(),
            format!(
                "{text}\n\nOnly trust it if the fingerprint is the one your Git host publishes."
            ),
            "Trust",
            true,
        ),
        Prompt::Other { text, .. } => (
            "Git needs an answer".to_owned(),
            text.clone(),
            "Continue",
            true,
        ),
    };

    let mut card = col()
        .key("login-card")
        .w_full()
        .max_w(440.0)
        .padding(16.0)
        .gap(12.0)
        .fill(t.c(t.surface))
        .border(1.0, t.c(t.selected))
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.35))
        .on_press(|_: &mut GitBro| {})
        .child(text(title).font(bold(k.ty.ui)).color(t.c(t.text)))
        .child(text(note).font(k.ty.ui).color(t.c(t.subtext)).wrap());
    match &login.prompt {
        Prompt::Username { .. } => {
            card = card
                .child(
                    TextInput::new(&login.user)
                        .width(None)
                        .placeholder("User name")
                        .on_edit(login_user)
                        .on_submit(login_user_submit)
                        .on_key(login_field_key)
                        .build(k),
                )
                .child(
                    TextInput::new(&login.answer)
                        .width(None)
                        .placeholder("Password or token")
                        .secure()
                        .on_edit(login_answer)
                        .on_submit(|s: &mut GitBro, _tx: &mut Tx| s.submit_login())
                        .on_key(login_field_key)
                        .build(k),
                );
        }
        Prompt::TrustHost { .. } => {}
        prompt => {
            let secret = match prompt {
                Prompt::Other { secret, .. } => *secret,
                _ => true,
            };
            let mut input = TextInput::new(&login.answer)
                .width(None)
                .placeholder(if secret {
                    "Password or token"
                } else {
                    "Answer"
                });
            if secret {
                input = input.secure();
            }
            card = card.child(
                input
                    .on_edit(login_answer)
                    .on_submit(|s: &mut GitBro, _tx: &mut Tx| s.submit_login())
                    .on_key(login_field_key)
                    .build(k),
            );
        }
    }

    let cancel = tool_button(k, t, &ic::X, "Cancel", true, |s| s.cancel_login())
        .h(30.0)
        .border(1.0, t.c(t.border));
    let mut confirm_button = primary_button(k, t, &ic::KEY, confirm, ready, t.c(t.accent));
    if ready {
        confirm_button = confirm_button
            .default_button()
            .on_press(|s: &mut GitBro| s.submit_login());
    }
    card = card.child(
        row()
            .justify_end()
            .gap(8.0)
            .w_full()
            .child(cancel)
            .child(confirm_button),
    );

    layers.push(
        el().key("login-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(16.0)
            .center()
            .frosted()
            .modal(false, |s: &mut GitBro| s.cancel_login())
            .child(card),
    );
}

/// "Fix SSH key…": why the server turned the key down, the key pairs in `~/.ssh` to pick
/// from, and the buttons to copy a public key, open the host's key settings, or use a key.
fn ssh_view(s: &GitBro, k: &Kit, t: Theme, layers: &mut Vec<El>) {
    let Some(dialog) = &s.ssh_dialog else { return };
    let Some(fix) = &s.ssh_fix else { return };
    let busy = s.git_busy();
    let note = |value: String| text(value).font(k.ty.ui).color(t.c(t.subtext)).wrap();
    let small = |value: String| text(value).font(xs(k)).color(t.c(t.subtext)).wrap();

    let mut card = col()
        .key("ssh-card")
        .w_full()
        .max_w(520.0)
        .padding(16.0)
        .gap(12.0)
        .fill(t.c(t.surface))
        .border(1.0, t.c(t.selected))
        .shadow(8.0, 24.0, Color::BLACK.alpha(0.35))
        .on_press(|_: &mut GitBro| {});
    let cancel = tool_button(k, t, &ic::X, "Cancel", true, |s| s.close_ssh_fix())
        .h(30.0)
        .border(1.0, t.c(t.border));
    let mut buttons = row().justify_end().gap(8.0).w_full().items_center();

    if let Some(failed) = &fix.failed {
        card = card.child(
            row()
                .gap(6.0)
                .items_center()
                .child(icon(&ic::WARNING, 14.0).color(t.c(t.red)))
                .child(text(failed.clone()).font(xs(k)).color(t.c(t.red))),
        );
    }
    match &fix.report {
        None => {
            card = card
                .child(
                    text(fix.error.title())
                        .font(bold(k.ty.ui))
                        .color(t.c(t.text)),
                )
                .child(note(format!(
                    "Checking how ssh signs in to {}…",
                    fix.error.host_name()
                )));
            buttons = buttons.child(cancel);
        }
        Some(report) => {
            card = card
                .child(
                    text(report.title.clone())
                        .font(bold(k.ty.ui))
                        .color(t.c(t.text)),
                )
                .child(note(report.explanation.clone()));
            if !report.keys.is_empty() {
                let rows: Vec<El> = report
                    .keys
                    .iter()
                    .enumerate()
                    .map(|(ix, key)| ssh_key_row(k, t, ix, key, ix == dialog.selected))
                    .collect();
                card = card.child(
                    col()
                        .key("ssh-keys")
                        .w_full()
                        .max_h(260.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .border(1.0, t.c(t.border))
                        .children(rows)
                        .scroll_bar_styled(scroll_style(k)),
                );
            }
            let selected = report.keys.get(dialog.selected);
            let usage = selected.map(|_| {
                let retry = match fix.retry {
                    Some(OpKind::Push) => ", then pushes again",
                    Some(OpKind::Pull) => ", then pulls again",
                    _ => "",
                };
                let replaces = match &report.configured {
                    Some(command) => {
                        format!(" It replaces the ssh command set there now: {command}")
                    }
                    None => String::new(),
                };
                small(format!(
                    "“Use this key” sets the key for this repository only \
                     (core.sshCommand){retry}.{replaces}"
                ))
            });

            // The key's own actions sit under the list; the dialog's buttons get a row of
            // their own, so neither crowds the other.
            let mut actions = row().gap(4.0).w_full().items_center();
            if let Some(url) = report.keys_url {
                actions = actions.child(tool_button_tx(
                    k,
                    t,
                    &ic::CLOUD,
                    format!("Keys on {}", report.host),
                    true,
                    move |_, tx| {
                        let _ = tx.open_url(url);
                    },
                ));
            }
            if let Some(key) = selected {
                let public = key.public.clone();
                let name = key.name.clone();
                actions = actions.child(tool_button_tx(
                    k,
                    t,
                    &ic::COPY,
                    "Copy public key",
                    true,
                    move |s, tx| {
                        tx.copy(public.clone());
                        s.effects.toast(
                            "Public key copied".into(),
                            Some(format!("{name}.pub, ready to paste into your account.")),
                            None,
                            true,
                            None,
                        );
                    },
                ));
            }
            card = card.child(actions).children(usage);
            buttons = buttons.child(cancel);
            if report.windows_agent_keys > 0 {
                let mut use_windows =
                    primary_button(k, t, &ic::KEY, "Use Windows' ssh", !busy, t.c(t.accent));
                if !busy {
                    use_windows = use_windows.on_press(|s: &mut GitBro| s.apply_ssh_fix(true));
                }
                buttons = buttons.child(use_windows);
            }
            if selected.is_some() {
                let mut use_key =
                    primary_button(k, t, &ic::KEY, "Use this key", !busy, t.c(t.accent));
                if !busy {
                    use_key = use_key
                        .default_button()
                        .on_press(|s: &mut GitBro| s.apply_ssh_fix(false));
                }
                buttons = buttons.child(use_key);
            }
        }
    }
    card = card.child(buttons);

    layers.push(
        el().key("ssh-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(16.0)
            .center()
            .frosted()
            .on_press(|s: &mut GitBro| s.close_ssh_fix())
            .modal(false, |s: &mut GitBro| s.close_ssh_fix())
            .child(card),
    );
}

/// One key pair in the SSH dialog: its file, type and comment, and whether ssh tried it.
fn ssh_key_row(k: &Kit, t: Theme, ix: usize, key: &ssh::KeyPair, selected: bool) -> El {
    let mut info = key.kind.clone();
    if !key.comment.is_empty() {
        info = format!("{info} · {}", key.comment);
    }
    let mut head = row().gap(8.0).items_center().child(
        text(key.name.clone())
            .font(bold(k.ty.ui))
            .color(t.c(t.text)),
    );
    if key.rejected {
        head = head.child(text("offered, rejected").font(tiny(k)).color(t.c(t.red)));
    }
    let entry = col()
        .key(format!("ssh-key-{ix}"))
        .w_full()
        .px(10.0)
        .py(6.0)
        .gap(2.0)
        .role("option")
        .label(key.name.clone())
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut GitBro| {
            if let Some(dialog) = &mut s.ssh_dialog {
                dialog.selected = ix;
            }
        })
        .child(head)
        .child(
            text(info)
                .font(xs(k))
                .color(t.c(t.subtext))
                .truncate()
                .w_full(),
        );
    if selected {
        entry.fill(t.c(t.selected))
    } else {
        entry.hover(t.c(t.selected).alpha(0.5))
    }
}

// ---------------------------------------------------------------------------
// Status messages (shown as toasts)
// ---------------------------------------------------------------------------

fn status_text(s: &GitBro) -> String {
    match &s.status {
        Status::Idle => String::new(),
        Status::Busy(msg) | Status::Done(msg) | Status::Failed(msg) => msg.clone(),
    }
}

// ---------------------------------------------------------------------------
// Persistence and startup
// ---------------------------------------------------------------------------

fn state_dir() -> Option<PathBuf> {
    // %LOCALAPPDATA%: HOME is set in some Windows shells (Git Bash) but not from the Start menu.
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("gitbro"))
}

/// Recently opened repositories, most recent first; folders that no longer exist are dropped.
fn load_recent() -> Vec<PathBuf> {
    let Some(dir) = state_dir() else {
        return Vec::new();
    };
    // `last_repo` is where earlier versions kept the single last repository.
    let text = std::fs::read_to_string(dir.join("recent"))
        .or_else(|_| std::fs::read_to_string(dir.join("last_repo")))
        .unwrap_or_default();
    let mut list: Vec<PathBuf> = Vec::new();
    for path in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| PathBuf::from(l).components().collect::<PathBuf>())
    {
        if path.is_dir() && !list.contains(&path) {
            list.push(path);
        }
    }
    list.truncate(MAX_RECENT);
    list
}

fn save_recent(list: &[PathBuf]) {
    let Some(dir) = state_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let text: Vec<_> = list.iter().map(|p| p.to_string_lossy()).collect();
    let _ = std::fs::write(dir.join("recent"), text.join("\n"));
}

/// Repository to open at startup: CLI argument, else the last used one, else the current directory.
fn start_repo() -> Option<PathBuf> {
    if let Some(arg) = rune::extra_args().iter().find(|a| !a.starts_with('-')) {
        return Some(PathBuf::from(arg));
    }
    load_recent().into_iter().next().or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        git2::Repository::discover(&cwd).ok().map(|_| cwd)
    })
}

/// The monospace font Omarchy is configured with, used for diffs.
fn mono_family() -> &'static str {
    let name = std::process::Command::new("omarchy")
        .args(["font", "current"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "monospace".into());
    Box::leak(name.into_boxed_str())
}

fn main() {
    // git and ssh start this binary to ask for a login; see `askpass`.
    askpass::run_if_helper();
    rune::set_app_id("gitbro");
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if !argv.iter().any(|a| a == "--scroll-bars") {
        argv.push("--scroll-bars".into());
        argv.push("always".into());
    }
    rune::App::new(AppSpec::<GitBro> {
        families: ("Inter", mono_family()),
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("GitBro", (1280.0, 800.0), init, view)
    })
    .args(argv)
    .on_focus(on_focus)
    .compositor(fx::Gfx::default())
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toasts_stop_before_git_output() {
        let message = git::explained(
            "No SSH key for github.com",
            "ssh had no key to offer.",
            "git@github.com: Permission denied (publickey).\nfatal: Could not read",
        );
        let (title, detail) = toast_text(&message, false);
        assert_eq!(title, "No SSH key for github.com");
        assert_eq!(detail.as_deref(), Some("ssh had no key to offer."));
    }

    #[test]
    fn long_first_lines_split_where_they_can() {
        let (title, detail) = toast_text(
            "Committed, but the push failed: No SSH key for github.com\nWhy.",
            false,
        );
        assert_eq!(title, "Committed, but the push failed");
        assert_eq!(detail.as_deref(), Some("No SSH key for github.com\nWhy."));

        let (title, detail) = toast_text("Up to date. 3 local commits are not pushed yet.", true);
        assert_eq!(title, "Up to date.");
        assert_eq!(
            detail.as_deref(),
            Some("3 local commits are not pushed yet.")
        );

        // "fatal" names no failure, so the line goes below a plain title.
        let raw = "fatal: unable to access 'https://example.org/a.git/': timeout";
        let (title, detail) = toast_text(raw, false);
        assert_eq!(title, "Failed");
        assert_eq!(detail.as_deref(), Some(raw));

        assert_eq!(
            toast_text("Pushed to origin.", true),
            ("Pushed to origin.".into(), None)
        );
    }
}
