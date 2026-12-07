//! One check per source, target and approval. Edits invalidate an in-flight
//! result immediately. A pull request number is looked up once the player has
//! stopped typing for a moment, or at once on Enter, on leaving the box or on a
//! pick from the list. The list shows the typed number's own row once it is found,
//! or why there is none, never another pull request.
use super::{jobs::SharedWork, releases, wizard};
use crate::UiMutexExt as _;
use crate::{Game, GameStep, MainWindow, Page};
use slint::{ComponentHandle, Model as _};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// How long the box waits after the last keystroke before it looks the number up.
pub(super) const TYPING: Duration = Duration::from_millis(900);
/// How long any other change waits, so that changes made together are checked once.
const SETTLE: Duration = Duration::from_millis(275);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    track: String,
    tag: String,
    release: String,
    pull: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Inputs {
    profile: String,
    source: String,
    target: Target,
    work: String,
    authorized: bool,
}

impl Inputs {
    fn read(ui: &MainWindow) -> Self {
        let g = ui.global::<Game>();
        let track = g.get_track().to_string();
        Self {
            profile: ui.global::<crate::Players>().get_profile_id().to_string(),
            source: g.get_source_path().to_string(),
            work: g.get_work_folder().to_string(),
            authorized: g.get_source_approved() && g.get_typed_number() == g.get_confirm_number(),
            target: Target {
                release: if track == "Earlier release" {
                    g.get_release_choice().to_string()
                } else if track == super::offline::TRACK {
                    g.get_offline_tag().to_string()
                } else {
                    String::new()
                },
                pull: if track == "Pull request" {
                    g.get_number().to_string()
                } else {
                    String::new()
                },
                track,
                tag: g.get_install_tag().to_string(),
            },
        }
    }
    fn ready(&self, g: &Game) -> bool {
        !self.source.is_empty()
            && !g.get_tools_busy()
            && !g.get_tools_failed()
            && (g.get_warning().is_empty() || self.authorized)
            && (!self.target.tag.is_empty()
                || match self.target.track.as_str() {
                    "Earlier release" | "Offline" => !self.target.release.is_empty(),
                    "Pull request" => !self.target.pull.trim().is_empty(),
                    "Stable" => super::STABLE_BUILDS_AVAILABLE,
                    "Nightly" | "Main" => true,
                    _ => false,
                })
    }
}

#[derive(Default)]
pub(super) struct State {
    inputs: Option<Inputs>,
    pub revision: u64,
    pub active: Option<u64>,
    attempted: bool,
    /// When the pull request number last changed by typing; cleared once it is looked up.
    typed_at: Option<Instant>,
}

/// The wait before checking: the rest of the typing delay after a keystroke, else the settle time.
fn wait(typed_at: Option<Instant>, now: Instant) -> Duration {
    typed_at.map_or(SETTLE, |t| {
        TYPING.saturating_sub(now.saturating_duration_since(t))
    })
}

/// What the pull request list shows for the box's text, when it must change.
#[derive(Debug, PartialEq, Eq)]
enum Choice {
    /// Nothing typed.
    Empty,
    /// The text is a row of the list: it was picked there.
    Picked,
    /// A number to look up.
    Looking,
}

/// `shown` is the text whose own row (or reason) the list shows now, if any.
fn choice(pull: &str, shown: Option<&str>, rows: &[String]) -> Option<Choice> {
    if shown == Some(pull) {
        None
    } else if pull.trim().is_empty() {
        Some(Choice::Empty)
    } else if rows.iter().any(|row| row == pull) {
        Some(Choice::Picked)
    } else {
        Some(Choice::Looking)
    }
}

fn number_text(pull: &str) -> String {
    releases::pr_number(pull).map_or_else(|_| pull.trim().to_owned(), |n| format!("#{n}"))
}

/// The list's row once a lookup of `pull` failed.
pub(super) fn not_found(ui: &MainWindow, pull: &str, error: &anyhow::Error) -> String {
    use releases::NotOpenWhy::*;
    let language = ui.global::<crate::Locale>().get_language();
    let key = match error.downcast_ref::<releases::NotOpen>().map(|n| n.why) {
        Some(Merged) => crate::i18n::lookup(&language, "{0} is merged, not open"),
        Some(Closed) => crate::i18n::lookup(&language, "{0} is closed, not open"),
        Some(Missing) => crate::i18n::lookup(&language, "There is no pull request {0}"),
        Some(Unlisted) => crate::i18n::lookup(&language, "{0} is open but not listed yet"),
        Some(Unknown) => crate::i18n::lookup(&language, "{0} is not an open pull request"),
        None => crate::i18n::lookup(&language, "Could not look up {0}"),
    };
    key.replace("{0}", &number_text(pull))
}

/// `ready`: a lookup can run (the game files are chosen); until then the list shows only the number.
fn show(ui: &MainWindow, work: &mut super::jobs::Work, pull: &str, choice: Choice, ready: bool) {
    let g = ui.global::<Game>();
    let language = ui.global::<crate::Locale>().get_language();
    let text = match choice {
        Choice::Empty => crate::i18n::lookup(&language, "Choose an open pull request"),
        Choice::Picked => pull.to_owned(),
        Choice::Looking if ready => {
            crate::i18n::lookup(&language, "Looking for {0}…").replace("{0}", &number_text(pull))
        }
        Choice::Looking => number_text(pull),
    };
    // A row being looked up belongs to no text yet, so typing back to a shown number looks it up again.
    work.pull_shown = (choice != Choice::Looking).then(|| pull.to_owned());
    work.pull_found = false;
    g.set_pull_choice(text.into());
}

impl State {
    fn replace(&mut self, inputs: Inputs) -> bool {
        if self.inputs.as_ref() == Some(&inputs) {
            return false;
        }
        self.revision = self.revision.wrapping_add(1);
        self.attempted = false;
        self.inputs = Some(inputs);
        true
    }
}

fn visible(ui: &MainWindow) -> bool {
    !ui.global::<crate::Preferences>().get_changing_folder()
        && ui.get_page() == Page::Build
        && matches!(
            ui.global::<Game>().get_step(),
            GameStep::Files | GameStep::Settings
        )
}

pub(super) fn schedule(ui: &MainWindow, home: &Path, work: &SharedWork, retry: bool) {
    schedule_after(ui, home, work, retry, false);
}

/// Enter or leaving the pull request box: look the number up now, not after the typing delay.
pub(super) fn search_now(ui: &MainWindow, home: &Path, work: &SharedWork) {
    schedule_after(ui, home, work, false, true);
}

fn schedule_after(ui: &MainWindow, home: &Path, work: &SharedWork, retry: bool, now: bool) {
    if !visible(ui) {
        return;
    }
    let g = ui.global::<Game>();
    let mut input = Inputs::read(ui);
    let revision;
    let delay;
    {
        let mut state = work.guard();
        if input.target.track == "Pull request" {
            let typed = state
                .check
                .inputs
                .as_ref()
                .is_some_and(|old| old.target.pull != input.target.pull);
            let rows = g
                .get_pulls()
                .iter()
                .map(|r| r.to_string())
                .collect::<Vec<_>>();
            match choice(&input.target.pull, state.pull_shown.as_deref(), &rows) {
                Some(Choice::Looking) if typed => state.check.typed_at = Some(Instant::now()),
                Some(Choice::Picked) => state.check.typed_at = None,
                _ => (),
            }
            if let Some(choice) = choice(&input.target.pull, state.pull_shown.as_deref(), &rows) {
                let ready = input.ready(&g);
                show(ui, &mut state, &input.target.pull, choice, ready);
            }
        }
        if now {
            state.check.typed_at = None;
        }
        delay = if now {
            Duration::ZERO
        } else {
            wait(state.check.typed_at, Instant::now())
        };
        if state
            .check
            .inputs
            .as_ref()
            .is_some_and(|old| old.target != input.target)
        {
            state.review = None;
            state.pull_found = false;
            g.set_pending_tag("".into());
            g.set_warning("".into());
            g.set_confirm_number("".into());
            g.set_typed_number("".into());
            g.set_source_approved(false);
            input.authorized = false;
        }
        if state.check.replace(input.clone()) {
            if state.check.active.is_some() {
                state.cancel.request();
            }
            state.prepared = None;
            g.set_mod_review_needed(false);
            g.set_step(GameStep::Files);
            g.set_file_error(false);
            g.set_status("".into());
            g.set_status_error(false);
        }
        if retry {
            g.set_mod_review_needed(false);
            state.check.attempted = false;
        }
        if g.get_busy() || state.check.attempted || !input.ready(&g) {
            return;
        }
        revision = state.check.revision;
    }
    let (weak, home, work) = (ui.as_weak(), home.to_owned(), work.clone());
    slint::Timer::single_shot(delay, move || {
        let Some(ui) = weak.upgrade() else { return };
        let g = ui.global::<Game>();
        if !visible(&ui) || g.get_busy() || Inputs::read(&ui) != input || !input.ready(&g) {
            return;
        }
        {
            let mut state = work.guard();
            if state.check.revision != revision || state.check.attempted {
                return;
            }
            state.check.attempted = true;
            state.check.active = Some(revision);
            state.check.typed_at = None;
        }
        if let Err(e) = wizard::check(&ui, &home, &work) {
            let mut state = work.guard();
            state.check.active = None;
            if input.target.track == "Pull request" && !state.pull_found {
                g.set_pull_choice(not_found(&ui, &input.target.pull, &e).into());
                state.pull_shown = Some(input.target.pull.clone());
            }
            g.set_file_error(true);
            g.set_status(format!("{e:#}").into());
            g.set_status_error(true);
        }
    });
}

pub(super) fn current(ui: &MainWindow, state: &State, revision: u64) -> bool {
    visible(ui)
        && state.active == Some(revision)
        && state.revision == revision
        && state.inputs.as_ref() == Some(&Inputs::read(ui))
}

pub(super) fn matches_prepared(ui: &MainWindow, work: &SharedWork) -> bool {
    work.guard().check.inputs.as_ref() == Some(&Inputs::read(ui))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_inputs_preserve_attempt_and_source_target_and_consent_invalidate_it() {
        let mut state = State::default();
        let mut key = Inputs {
            profile: "default".into(),
            source: "example.nx".into(),
            work: "cache".into(),
            authorized: false,
            target: Target {
                track: "Pull request".into(),
                tag: String::new(),
                release: String::new(),
                pull: "3".into(),
            },
        };
        assert!(state.replace(key.clone()));
        state.attempted = true;
        assert!(!state.replace(key.clone()));
        assert!(state.attempted);
        let old = state.revision;
        key.authorized = true;
        assert!(state.replace(key.clone()));
        assert_ne!(old, state.revision);
        assert!(!state.attempted);
        key.source = "other.nup".into();
        assert!(state.replace(key.clone()));
        key.profile = "other".into();
        assert!(state.replace(key.clone()));
        key.target.pull = "4".into();
        assert!(state.replace(key));
    }

    #[test]
    fn typing_waits_for_a_pause_and_other_changes_do_not() {
        assert!((800..=1000).contains(&TYPING.as_millis()));
        assert!(SETTLE < TYPING);
        let now = Instant::now();
        assert_eq!(wait(None, now), SETTLE);
        assert_eq!(wait(Some(now), now), TYPING);
        // The delay runs from the last keystroke, not from when the check was scheduled.
        assert_eq!(
            wait(Some(now), now + Duration::from_millis(600)),
            TYPING - Duration::from_millis(600)
        );
        assert_eq!(
            wait(Some(now), now + Duration::from_secs(5)),
            Duration::ZERO
        );
    }

    #[test]
    fn the_list_follows_the_box() {
        let rows = vec!["#2240 · Pin the render thread".to_owned()];
        assert_eq!(choice("", None, &rows), Some(Choice::Empty));
        assert_eq!(choice("", Some(""), &rows), None);
        assert_eq!(choice("", Some("2728"), &rows), Some(Choice::Empty));
        assert_eq!(choice("2728", None, &rows), Some(Choice::Looking));
        assert_eq!(choice("2728", Some("2728"), &rows), None);
        assert_eq!(choice("272", Some("2728"), &rows), Some(Choice::Looking));
        assert_eq!(choice(&rows[0], Some("2728"), &rows), Some(Choice::Picked));
        assert_eq!(number_text(" 2728 "), "#2728");
        assert_eq!(
            number_text("https://git.magicbean.dev/MagicBeanDev/Longshot/pulls/2728"),
            "#2728"
        );
        assert_eq!(number_text("abc"), "abc");
    }
}
