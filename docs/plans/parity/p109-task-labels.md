# P109 · Labels on tasks

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p109-task-labels`, from P108 · **Next** see `HANDOFF.md`

**What it is.** A company can have labels, but the board could not put one on a task. `labelIds` can be said of a new task and in a change of one; tasks show `labels` and `labelIds`; the list, the count of blocked tasks and the search take `labelId`, and the inbox tells the labels. A label alone does not bring in what is only in a channel.

**How.** `paperclip-db/src/task_labels.rs` over the table `issue_labels`, which posts and imports use already. A change replaces all labels in the write that saves the rest. The feed tells `changes.labelIds`.

**Threats.** A label of another company on a task: refused with 422, and looked at again in the write. Who may change a task may label it; no more rights come with that.

**Checks.** `services::task_data::tests::a_task_has_the_labels_of_its_company`.
