# W2-06 and P27 Uploaded files, and the logo of a company

Status: landed 2026-12-25 (f4317a3), written 2026-12-25. TS: `routes/assets.ts`, `storage/`, `attachment-types.ts`,
`services/asset-content-access.ts`, `routes/companies.ts` (branding), `routes/access.ts` (logo for an invite).

## Goal

People and agents upload files, and a company has a logo. Files of tasks (W2-07) and of cases (W2-09) build on this.

## Threats

- An uploaded page or SVG runs a script with the rights of whoever opens it. Only types that run nothing are shown;
  others are downloads with a sandbox policy. SVGs are written anew without scripts, links and foreign parts.
- Somebody reads a file of a private task by its id. The key says what the file is for, and who may not read that task or
  case gets 404. A draft is only for who uploaded it until it is attached.
- A name or namespace leads out of the folder. Keys are made here from letters, digits and `._-`, and checked again
  before each read.
- A huge upload fills the memory. Who may not write to the company is refused before the body is read, and a file is
  dropped once it is over the limit.
- The logo is for all, also for who has an invite. So only a file that was uploaded as a logo can become one.
- A small SVG that takes the server much memory or time to read. How large it is, how many namespaces it declares and how
  many attributes an element has are limited before it is read.

## Steps

1. Migration 0152 `company_logos`; `assets.rs` in the database crate.
2. `services/storage.rs`, `services/svg.rs`, `services/file_types.rs`; three settings in `config.rs`.
3. `POST /companies/:id/assets/images`, `POST /companies/:id/logo`, `GET /assets/:id/content`,
   `PATCH /companies/:id/branding`, `GET /invites/:token/logo`; `logoAssetId` and `logoUrl` of companies.

## What differs from TS

- **A-a** Files are kept on the disk of the server only. With `PAPERCLIP_STORAGE_PROVIDER=s3` the server starts with a
  warning and takes no files. S3 is in the backlog.
- **A-b** A logo has to be a picture that was uploaded as one, and is not attached to a task. TS takes any file of the
  company, and deletes it with the next logo. One of another company answers 404, not 422.
- **A-c** With the old logo its file goes too. TS leaves the file.
- **A-d** A file name with other than ASCII letters is kept as it is; TS garbles it.
- **A-e** An SVG with own entities is refused. `bytes=-N` with N over the size gives the whole file, as RFC 9110 says; TS
  answers 416.
- **A-f** The name of a file for a case is not in the activity log either, as that of one for a task.
- **A-g** An SVG may have 1 MB, 200 namespaces and 500 attributes in an element.
- **A-h** An SVG logo comes with the policy of any other SVG, also with an invite. Pages show it all the same.
- **A-i** The logo is gone from an invite once somebody has accepted it, as the rest of the invite is.

Tests: `routes_assets.rs`, `services/storage.rs`, `services/svg.rs`, `services/file_types.rs`, `config.rs`.
