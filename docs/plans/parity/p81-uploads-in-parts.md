# P81 · Uploading a package in parts

Status: landed 2026-12-25 (67570a2). Written 2026-12-25. Mode: production. **Lane** `lane/p81-uploads-in-parts`, from P80 · **Next** P82 (what an import does not bring in yet)

**What it is.** The page for bringing in a company cuts a large zip file into parts and sends one after the other, so that a broken connection does not mean to begin again.
TS: `/companies/import/transfers` in `routes/companies.ts`, `services/company-import-transfers.ts`, `services/company-transfer-runs.ts`. Finishes P25.

| Address, below `/api/companies/import/transfers` | What it does |
|---|---|
| `POST` | Says what the parts are. The same package goes on where it stopped |
| `GET /{id}` | Which parts are missing |
| `PUT /{id}/parts/{n}` | One part. It is taken when it is as it was declared |
| `POST /{id}/preview` | As for a package that is sent at once. The parts stay |
| `POST /{id}/apply` | The same, with `?async=1`. Then the parts go |

**Threats.**
- Somebody fills the disk. A person has three open uploads, each at most as large as a zip file may be; beginning a fourth gives up the oldest. After a day without a new part an
  upload goes, and with it its files. Only who could bring something in may upload.
  Each part is written once at a time: sending it again stops the connection that sent it before. A person sends at most eight parts at once.
- Somebody reads or changes the upload of another person. It is not there for anybody else.
- A path leads elsewhere. Names of files are made of an id of ours and a number.
- A package comes in twice, or is lost half way. See BB-a.

**Parts.** Migration 0178 (`import_transfers`, `import_transfer_parts`), db `import_transfers.rs`, `services/import_transfers.rs` (files, and `watch`, which tidies up at the start
and each hour), `routes_import_transfers.rs`.

**Decisions.**
- **BB-a** An upload is over in the same change of the database that writes what it brought. The original does one after the other, so that a crash between them has the package come in
  twice. An upload whose import ended without a word, as with the server, brought nothing in for certain. It is given back at the start and each hour.
- **BB-b** An upload whose company was removed counts no longer, and the same package can come again. In the original it has to be exported anew.
- **BB-c** Uploads whose import failed go after a day too. The original keeps their files forever.

**Known limits.** The same large package comes in once for a person, also when they want it in a second company, as in the original.

**Checks.** In each of the files above.
