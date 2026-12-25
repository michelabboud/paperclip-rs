//! The secrets that runs were given, for as long as they work. What a run
//! writes for others must not show them, as its log does not (P95; TS
//! `services/run-secret-redaction.ts`). They are kept nowhere else.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use paperclip_domain::redaction::{REDACTED, redact_text};
use uuid::Uuid;

/// The longest first, as one may be a part of another.
static KNOWN: LazyLock<Mutex<HashMap<Uuid, Vec<String>>>> = LazyLock::new(Mutex::default);

fn known() -> MutexGuard<'static, HashMap<Uuid, Vec<String>>> {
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

fn put(secrets: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    // Programs print them without the end of the line.
    let more = more.into_iter().map(|secret| secret.trim().to_owned());
    secrets.extend(more.filter(|secret| secret.len() >= SHORTEST));
    secrets.sort_by(|one, other| other.len().cmp(&one.len()).then_with(|| one.cmp(other)));
    secrets.dedup();
}

/// Know these secrets of a run until the answer is dropped.
#[must_use]
pub(crate) fn keep(run: Uuid, given: Vec<String>) -> Kept {
    let mut secrets = Vec::new();
    put(&mut secrets, given);
    known().insert(run, secrets);
    Kept(run)
}

/// A run that works got one more, or made it itself.
pub(crate) fn add(run: Uuid, secret: &str) {
    if let Some(secrets) = known().get_mut(&run) {
        put(secrets, [secret.to_owned()]);
    }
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
    replaced(&secrets, text)
}

/// What a run wrote, without its secrets and what looks like one. Nothing when
/// this server does not know them, as it did not start the run.
pub(crate) fn hide(run: Uuid, text: &str) -> Option<String> {
    let secrets = known().get(&run).cloned()?;
    Some(redact_text(&replaced(&secrets, text.to_owned())))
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
}
