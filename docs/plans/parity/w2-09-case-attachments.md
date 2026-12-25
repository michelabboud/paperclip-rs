# W2-09 Files of cases

Status: landed 2026-12-25 (f4317a3), written 2026-12-25. Follows W2-07. TS: `routes/cases.ts`, `services/asset-content-access.ts`.

## Goal

People and agents attach files to cases; a case lists its files, and its story says who added which.

## Threats

- A file is as private as its case. It is read by `GET /assets/:id/content`, which asks for every case and task the file
  is attached to and, by its key, for the case it was uploaded for, also when it is attached no more.
- What a run adds comes from its task. The task becomes a source of the case, so a private one makes the case private.
- An upload takes long: whether the caller may change the case is asked before the body is read, and again after it.
- Without trust an agent changes no case, so it attaches nothing either.

## Steps

1. Migration `0154_case_attachments.sql`; `case_attachments.rs` in the database crate: attach (with the event and the
   link to the task of the run), list, the cases of a file.
2. `POST /cases/:id/attachments`; `attachments` of a case.
3. Reading an uploaded file asks for its cases; the logo of a company cannot be a file of a case.

## What differs from TS

- **C-a** The second question whether the caller may change the case comes right before the file is kept, not in the
  transaction that notes it. There a run that was cancelled meanwhile is refused, also when it attaches to a task.
  Whether a person is still in the company is asked once, when the request comes.

Tests: `routes_case_attachments.rs`.
