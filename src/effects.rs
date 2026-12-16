//! Feedback effects: one-shot effects on buttons and the HEAD node, toasts, and new
//! commits sliding into the history. `fx.rs` draws the effect slots this module marks.

use std::collections::HashSet;
use std::time::Duration;

use git2::Oid;
use rune::{Color, El, LoopSpec, Tx, col, el};
use rune_kit::{Kit, Toast};

use crate::GitBro;
use crate::theme::Theme;

/// Effect slot marks. `fx::FIELD` (1) is the welcome background.
pub(crate) const MARK_PUSH: u32 = 2;
pub(crate) const MARK_PULL: u32 = 3;
pub(crate) const MARK_COMMIT: u32 = 5;
/// Demo effects (Ctrl+Shift+F toggles them in `fx.rs`).
pub(crate) const MARK_BRANCH: u32 = 8;
pub(crate) const MARK_LOADING: u32 = 9;
pub(crate) const MARK_COMMIT_READY: u32 = 10;
pub(crate) const MARK_PUSH_READY: u32 = 11;
pub(crate) const MARK_PULL_READY: u32 = 12;
pub(crate) const MARK_WARN: u32 = 13;
pub(crate) const MARK_DIALOG: u32 = 14;
const MARK_TOAST_BASE: u32 = 100;

/// One mark per toast, so its shot cannot land on the next toast.
pub(crate) fn toast_mark(id: u32) -> u32 {
    MARK_TOAST_BASE + id
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ShotKind {
    /// A green ring out of a button whose operation succeeded.
    Ripple,
    /// Green sparks with the ripple.
    Sparkles,
    /// A button whose operation failed glows red and cools down.
    Error,
    /// A success toast's check icon pops with sparks.
    ToastOk,
    /// A failure toast's warning icon glows red and cools down.
    ToastErr,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Shot {
    pub id: u32,
    pub mark: u32,
    pub kind: ShotKind,
    /// Poll clock; NaN until the next poll stamps it. Only used to drop old shots.
    born: f64,
}

/// A button on a toast.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ToastAction {
    /// Opens the dialog that finds and sets the right SSH key.
    FixSsh,
}

struct ToastMsg {
    id: u32,
    title: String,
    detail: Option<String>,
    /// Complete message, when the toast only shows a shortened version of it.
    full: Option<String>,
    ok: bool,
    action: Option<ToastAction>,
    /// Poll clock at which it goes; NaN until the next poll stamps it.
    until: f64,
}

pub(crate) struct Effects {
    pub shots: Vec<Shot>,
    next: u32,
    /// The slot that shimmers while the running operation is busy.
    pub busy_mark: Option<u32>,
    /// Commits that arrived with the last snapshot, newest first, and a nonce that remounts them.
    fresh: Vec<Oid>,
    pub fresh_nonce: u32,
    /// Poll clock from which the fresh rows show; NaN until the next poll stamps it.
    fresh_from: f64,
    toasts: Vec<ToastMsg>,
    now: f64,
}

impl Default for Effects {
    fn default() -> Self {
        Self {
            shots: Vec::new(),
            next: 1,
            busy_mark: None,
            fresh: Vec::new(),
            fresh_nonce: 0,
            fresh_from: f64::NEG_INFINITY,
            toasts: Vec::new(),
            now: 0.0,
        }
    }
}

impl Effects {
    fn next_id(&mut self) -> u32 {
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn shoot(&mut self, mark: u32, kind: ShotKind) {
        let id = self.next_id();
        self.shots.push(Shot {
            id,
            mark,
            kind,
            born: f64::NAN,
        });
    }

    pub(crate) fn toast(
        &mut self,
        title: String,
        detail: Option<String>,
        full: Option<String>,
        ok: bool,
        action: Option<ToastAction>,
    ) {
        let id = self.next_id();
        self.shoot(
            toast_mark(id),
            if ok {
                ShotKind::ToastOk
            } else {
                ShotKind::ToastErr
            },
        );
        self.toasts.push(ToastMsg {
            id,
            title,
            detail,
            full,
            ok,
            action,
            until: f64::NAN,
        });
        // Three at most.
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
    }

    fn dismiss(&mut self, id: u32) {
        self.toasts.retain(|t| t.id != id);
    }

    /// Drops the toasts whose button leads to `action`, e.g. once it was reached another way.
    pub(crate) fn dismiss_action(&mut self, action: ToastAction) {
        self.toasts.retain(|t| t.action != Some(action));
    }

    /// Notes which commits are new in `next` compared to `prev` of the same repository.
    pub(crate) fn note_fresh(&mut self, prev: &[crate::git::Commit], next: &[crate::git::Commit]) {
        if prev.is_empty() {
            self.fresh.clear();
            return;
        }
        let known: HashSet<Oid> = prev.iter().map(|c| c.oid).collect();
        let fresh: Vec<Oid> = next
            .iter()
            .filter(|c| !c.wip && !known.contains(&c.oid))
            .take(24)
            .map(|c| c.oid)
            .collect();
        if !fresh.is_empty() {
            self.fresh = fresh;
            // The fresh rows mount hidden, then spring in a few frames later.
            self.fresh_nonce = self.fresh_nonce.wrapping_add(1);
            self.fresh_from = f64::NAN;
        }
    }

    pub(crate) fn forget_fresh(&mut self) {
        self.fresh.clear();
    }

    pub(crate) fn fresh_hidden(&self) -> bool {
        !(self.now >= self.fresh_from)
    }

    /// Position of `oid` among the fresh commits, for the stagger delay.
    pub(crate) fn fresh_rank(&self, oid: Oid) -> Option<usize> {
        self.fresh.iter().position(|&o| o == oid)
    }

    pub(crate) fn shimmering(&self, mark: u32, busy: bool) -> bool {
        busy && self.busy_mark == Some(mark)
    }

    /// Stamps and drops shots and toasts: (something changed on screen, the fresh rows show now).
    pub(crate) fn tick(&mut self, time: f64, tx: &mut Tx) -> (bool, bool) {
        let was_hidden = self.fresh_hidden();
        self.now = time;
        let mut changed = false;
        if self.fresh_from.is_nan() {
            // Long enough for the virtual list to build every new row hidden first.
            self.fresh_from = time + 0.2;
            tx.wake_after(Duration::from_millis(210));
        }
        let fresh_shown = was_hidden && !self.fresh_hidden();
        changed |= fresh_shown;
        for shot in &mut self.shots {
            if shot.born.is_nan() {
                shot.born = time;
            }
        }
        let before = self.shots.len();
        self.shots.retain(|s| time - s.born < 4.0);
        changed |= self.shots.len() != before;
        for toast in &mut self.toasts {
            if toast.until.is_nan() {
                // Long enough to read a failure, and longer still to reach its buttons.
                let actionable = toast.action.is_some() || toast.full.is_some();
                toast.until = time
                    + match (toast.ok, actionable) {
                        (true, _) => 4.0,
                        (false, false) => 8.0,
                        (false, true) => 15.0,
                    };
            }
        }
        let before = self.toasts.len();
        self.toasts.retain(|t| time < t.until);
        changed |= self.toasts.len() != before;
        if !self.shots.is_empty() || !self.toasts.is_empty() {
            tx.wake_after(Duration::from_millis(250));
        }
        if self.fresh_hidden() {
            tx.wake_after(Duration::from_millis(20));
        }
        (changed, fresh_shown)
    }
}

/// An effect slot that covers its parent; the compositor decides what it draws.
pub(crate) fn slot(mark: u32) -> El {
    el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .effect(mark)
        .effect_bleed(32.0)
        .inert()
        .transition(rune::Transition::none())
}

/// Like `slot`, but asks Rune for a backdrop copy before drawing (glass/lens effects).
pub(crate) fn glass_slot(mark: u32) -> El {
    slot(mark).effect_backdrop(true)
}

pub(crate) trait Frosted {
    /// The dimmed, frosted layer behind a modal card.
    fn frosted(self) -> El;
}

impl Frosted for El {
    fn frosted(self) -> El {
        self.backdrop_blur(6.0).fill(Color::BLACK.alpha(0.3))
    }
}

/// Results of git operations and the running operation, stacked bottom right.
pub(crate) fn toasts(s: &GitBro, k: &Kit, t: Theme) -> Option<El> {
    let busy = s.busy_label();
    if s.effects.toasts.is_empty() && busy.is_none() {
        return None;
    }
    let mut list = Vec::new();
    if let Some(label) = busy {
        let lead = el().size(16.0, 16.0).child(
            rune::icon(&crate::icons::ARC, 16.0)
                .color(k.c.icon_accent)
                .looping(LoopSpec::rotation(0.9)),
        );
        list.push(
            Toast::new("toast-busy", label.to_owned())
                .lead(lead)
                .build(k)
                .radius(0.0),
        );
    }
    for msg in &s.effects.toasts {
        let id = msg.id;
        let (glyph, color) = if msg.ok {
            (&crate::icons::CHECK, t.c(t.green))
        } else {
            (&crate::icons::WARNING, t.c(t.red))
        };
        let lead = el()
            .size(16.0, 16.0)
            .child(rune::icon(glyph, 16.0).color(color))
            .child(slot(toast_mark(id)));
        let mut toast = Toast::new(format!("toast-{id}"), msg.title.clone())
            .lead(lead)
            .on_close(move |s: &mut GitBro| s.effects.dismiss(id));
        if let Some(detail) = &msg.detail {
            toast = toast.description(detail.clone());
        }
        if let Some(ToastAction::FixSsh) = msg.action {
            toast = toast.action(k, "Fix SSH key…", true, |s: &mut GitBro, _tx| {
                s.open_ssh_fix();
            });
        }
        if let Some(full) = &msg.full {
            let copy = full.clone();
            toast = toast.action(
                k,
                "Copy details",
                false,
                move |s: &mut GitBro, tx: &mut Tx| {
                    tx.copy(copy.clone());
                    s.effects
                        .toast("Details copied".into(), None, None, true, None);
                },
            );
        }
        list.push(toast.build(k).radius(0.0));
    }
    Some(
        col()
            .key("toast-region")
            .pin(None, None, Some(24.0), Some(24.0))
            .gap(12.0)
            .children(list),
    )
}
