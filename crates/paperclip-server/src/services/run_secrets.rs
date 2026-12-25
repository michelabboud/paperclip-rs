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

/// Know these secrets of a run until the answer is dropped.
#[must_use]
pub(crate) fn keep(run: Uuid, mut secrets: Vec<String>) -> Kept {
    secrets.retain(|secret| !secret.is_empty());
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    known().insert(run, secrets);
    Kept(run)
}

/// What a run wrote, without its secrets and what looks like one.
pub(crate) fn hide(run: Uuid, text: &str) -> String {
    let secrets = known().get(&run).cloned().unwrap_or_default();
    let text = secrets.iter().fold(text.to_owned(), |text, secret| {
        text.replace(secret.as_str(), REDACTED)
    });
    redact_text(&text)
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
            vec!["plum".into(), String::new(), "plum-tree-42".into()],
        );
        let shown = hide(run, said);
        assert_eq!(
            shown,
            format!("It said {REDACTED}, then {REDACTED}, and {REDACTED}.")
        );
        // Of another run only what looks like one.
        assert!(hide(other, said).contains("plum-tree-42"));
        assert!(!hide(other, said).contains("ghp_"));
        drop(kept);
        assert!(!known().contains_key(&run));
    }
}
