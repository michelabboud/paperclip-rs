//! The secrets that runs were given, for as long as they work. What a run
//! writes for others must not show them, as its log does not (P95; TS
//! `services/run-secret-redaction.ts`). They are kept nowhere else.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use paperclip_domain::redaction::{REDACTED, redact_text};
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
struct Secrets {
    /// The longest first, as one may be a part of another.
    all: Arc<[String]>,
    /// There are more than are kept.
    is_full: bool,
}

static KNOWN: LazyLock<Mutex<HashMap<Uuid, Secrets>>> = LazyLock::new(Mutex::default);

fn known() -> MutexGuard<'static, HashMap<Uuid, Secrets>> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets the secrets of a run when it is dropped.
#[derive(Debug)]
pub(crate) struct Kept(Uuid);

impl Drop for Kept {
    fn drop(&mut self) {
        known().remove(&self.0);
    }
}

/// Shorter ones are parts of ordinary words.
const SHORTEST: usize = 4;

/// So much of what a run gets or makes itself is kept, as each piece of its
/// output is searched for all of it.
const MOST: usize = 1024 * 1024;

fn sorted(secrets: impl Iterator<Item = String>) -> Arc<[String]> {
    // Programs print them without the end of the line.
    let secrets = secrets.map(|secret| secret.trim().to_owned());
    let mut secrets: Vec<_> = secrets.filter(|one| one.len() >= SHORTEST).collect();
    secrets.sort_by(|one, other| other.len().cmp(&one.len()).then_with(|| one.cmp(other)));
    secrets.dedup();
    secrets.into()
}

/// Know these secrets of a run until the answer is dropped.
#[must_use]
pub(crate) fn keep(run: Uuid, given: Vec<String>) -> Kept {
    let all = sorted(given.into_iter());
    let is_full = false;
    known().insert(run, Secrets { all, is_full });
    Kept(run)
}

/// A run that works got one more, or made it itself.
pub(crate) fn add(run: Uuid, secret: &str) {
    let mut known = known();
    let Some(had) = known.get_mut(&run) else {
        return;
    };
    let secret = secret.trim();
    if had.all.iter().any(|one| one == secret) {
        return;
    }
    let size: usize = had.all.iter().map(String::len).sum();
    if size + secret.len() > MOST {
        had.is_full = true;
        return;
    }
    let more = std::iter::once(secret.to_owned());
    had.all = sorted(had.all.iter().cloned().chain(more));
}

fn replaced(secrets: &[String], text: String) -> String {
    secrets.iter().fold(text, |text, secret| {
        if text.contains(secret.as_str()) {
            text.replace(secret.as_str(), REDACTED)
        } else {
            text
        }
    })
}

/// This text without the secrets of a run, as far as they are known.
pub(crate) fn without(run: Uuid, text: String) -> String {
    let secrets = known().get(&run).cloned().unwrap_or_default();
    replaced(&secrets.all, text)
}

/// What a run wrote, without its secrets and what looks like one. Nothing when
/// this server does not know them all, as it did not start the run or there are
/// too many.
pub(crate) fn hide(run: Uuid, text: &str) -> Option<String> {
    let secrets = known().get(&run).cloned()?;
    if secrets.is_full {
        return None;
    }
    Some(redact_text(&replaced(&secrets.all, text.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_shows_none_of_its_secrets_while_it_works() {
        let (run, other) = (Uuid::now_v7(), Uuid::now_v7());
        let said = "It said plum-tree-42, then plum, and ghp_abcdefghijkl1234.";
        let kept = keep(
            run,
            vec!["plum".into(), "id".into(), "plum-tree-42\n".into()],
        );
        let shown = hide(run, said).unwrap();
        assert_eq!(
            shown,
            format!("It said {REDACTED}, then {REDACTED}, and {REDACTED}.")
        );
        add(run, "pear-tree-7");
        assert_eq!(
            without(run, "A pear-tree-7".into()),
            format!("A {REDACTED}")
        );
        // Nobody knows what another one was given.
        add(other, "plum-tree-42");
        assert_eq!(hide(other, said), None);
        assert_eq!(without(other, said.into()), said);
        drop(kept);
        assert_eq!(hide(run, said), None);
    }

    #[test]
    fn a_run_with_too_many_secrets_says_nothing() {
        let run = Uuid::now_v7();
        let _kept = keep(run, vec!["plum-tree-42".into()]);
        let half = MOST / 2;
        add(run, &"a".repeat(half));
        // The same again is not more.
        add(run, &"a".repeat(half));
        assert!(hide(run, "Hm.").is_some());
        add(run, &"b".repeat(half));
        assert_eq!(hide(run, "Hm."), None);
        assert_eq!(without(run, "plum-tree-42".into()), REDACTED);
    }
}
