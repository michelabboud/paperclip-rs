//! The secrets that runs were given, for as long as they work. What a run
//! writes for others must not show them, as its log does not (P95; TS
//! `services/run-secret-redaction.ts`). They are kept nowhere else.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use paperclip_domain::redaction::{REDACTED, redact_text};
use uuid::Uuid;

use crate::error::ApiError;

/// The longest first, as one may be a part of another.
type Secrets = Arc<[String]>;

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

/// A run gets and makes no more, as each piece of its output is searched for all
/// of them.
const MOST_BYTES: usize = 1024 * 1024;
const MOST: usize = 1_000;

fn sorted(secrets: impl Iterator<Item = String>) -> Secrets {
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
    known().insert(run, sorted(given.into_iter()));
    Kept(run)
}

/// A run that works gets one more, or makes it itself. Refused when it has too
/// many: what is not known could be shown.
pub(crate) fn add(run: Uuid, secret: &str) -> Result<(), ApiError> {
    let mut known = known();
    let Some(had) = known.get_mut(&run) else {
        return Ok(());
    };
    let secret = secret.trim();
    if had.iter().any(|one| one == secret) {
        return Ok(());
    }
    let size: usize = had.iter().map(String::len).sum();
    if had.len() >= MOST || size + secret.len() > MOST_BYTES {
        return Err(ApiError::too_many_requests(
            "This run has used too many secrets. Another run can go on.",
        ));
    }
    let more = std::iter::once(secret.to_owned());
    *had = sorted(had.iter().cloned().chain(more));
    Ok(())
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
        add(run, "pear-tree-7").unwrap();
        assert_eq!(
            without(run, "A pear-tree-7".into()),
            format!("A {REDACTED}")
        );
        // Nobody knows what another one was given.
        add(other, "plum-tree-42").unwrap();
        assert_eq!(hide(other, said), None);
        assert_eq!(without(other, said.into()), said);
        drop(kept);
        assert_eq!(hide(run, said), None);
    }

    #[test]
    fn a_run_gets_only_so_many() {
        let run = Uuid::now_v7();
        let _kept = keep(run, Vec::new());
        let half = MOST_BYTES / 2;
        assert!(add(run, &"a".repeat(half)).is_ok());
        assert!(add(run, &"b".repeat(half)).is_ok());
        assert!(add(run, "plum-tree-42").is_err());
        // The same again is not more.
        assert!(add(run, &"a".repeat(half)).is_ok());

        let _kept = keep(run, (0..MOST).map(|n| format!("secret-{n}")).collect());
        assert!(add(run, "plum-tree-42").is_err());
    }
}
