# Building from a plan with a small model

For the model that builds one plan from `docs/plans/parity/`, and for whoever writes such a plan.

## Rules for the builder

1. Read this page, then your plan, then only the files the plan names. Do not search the rest of the repository or the
   original project.
2. Do the steps in order. After each step, run its check. Go on only when it passes.
3. Copy the pattern file the plan names: same imports, same error types, same test setup.
4. If the plan does not answer a question, or a check fails twice for a reason you do not understand, stop. Write
   `ESCALATE:` followed by the question, what you tried and the output. Do not guess and do not work around it.
5. Do not change an existing test unless the plan names it. Do not add a dependency. Do not change other features.
6. No `TODO`, stub, `unwrap()` on input, or ignored error in production code.
7. Do not commit, tag or push. Do not touch `VERSION`, `CHANGELOG.md`, `README.md` or other documents.
8. Use only in-memory databases. Never open an existing database and never use the network.
9. Finish with this report, with the real output lines: files changed; each check and its result line; anything you were
   unsure about.

## House rules that apply to every plan

- **Writes** open a transaction with `self.begin_write().await?`, never `pool.begin()`; clippy rejects the second.
- **SQL** binds every value with `?`. Table and column names are never built from input. Reads list their columns.
- **Times** are text from `fmt_time(now())` in the store, with the `time` crate, never `chrono`. Ids come from `new_id()`.
- **JSON** answers use camelCase names. A missing value is `null`, not an absent key.
- **Errors:** return `ApiError`. A caller without access to a company gets the 404 of `require_company`, even where the
  original answers 403.
- **A migration** needs three edits: the `.sql` file; its entry at the end of the list in `crates/paperclip-db/src/lib.rs`;
  the ordered list and its length in `crates/paperclip-db/tests/phase13_store.rs`; nothing else. Never edit an older
  migration.
- **A new routes file** needs three edits in `crates/paperclip-server/src/lib.rs`: the `pub mod` line, the `.merge(…)`
  line, and one entry per address in the API description list.

## Commands

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo check -j 8 -p paperclip-server
cargo test -j 8 -p paperclip-server --test NAME
cargo test -j 8 -p paperclip-db
cargo fmt --all
cargo clippy -j 8 --workspace --all-targets -- -D warnings
```

## Rules for the plan writer

- State the behavior; do not point at the original and ask the builder to work it out. Give the source line for the
  coordinator's check only.
- Give the migration in full, each function's signature, each answer's exact JSON, and each error's status and text.
- Name one file to copy from. Give the exact place of every shared edit.
- List the tests by name, with input and expected result. Include who is refused, bad input, another company, another
  person and repeated calls.
- Decide every open question in the plan. Record each difference from the original with its reason.
- Keep it under 300 lines. If it grows past that, it is two plans.
