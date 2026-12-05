---
title: File uploads
section: Guides
order: 140
summary: Storing files on disk or in S3, Azure or Google Cloud - file fields on forms, uploads through the API, and resumable uploads.
---

Set `uploads.storage_url` in the settings to turn uploads on. The address chooses where
files are kept:

| Address | Where | Cargo feature |
|---|---|---|
| `file:///absolute/path` | a folder on the server | built in |
| `s3://bucket/prefix` | Amazon S3 and compatible services | `s3` |
| `az://container/prefix` | Azure Blob Storage | `azure` |
| `gs://bucket/prefix` | Google Cloud Storage | `gcs` |

```rust
uploads: UploadSettings {
    storage_url: Some("file:///var/lib/blog/media".into()),
    ..Default::default()
},
```

Cloud credentials are read from the usual environment variables (`AWS_ACCESS_KEY_ID`,
`AWS_REGION`, `AWS_ENDPOINT`, `AZURE_STORAGE_ACCOUNT_NAME`, ...). Each cloud backend is a
feature: `cadmus add s3` (or `azure`, `gcs`), which is
`cadmus = { version = "0.7", features = ["s3"] }` in `Cargo.toml`. Without the feature,
such a `storage_url` stops the server at startup.

An S3-compatible store on your machine (MinIO, SeaweedFS, LocalStack) usually listens on
plain `http://`: set `AWS_ENDPOINT=http://localhost:9000` (with its keys and any
`AWS_REGION`), and plain HTTP is allowed for that endpoint. `AWS_ALLOW_HTTP=false` refuses
it. For Azure's emulator, Azurite, set `AZURE_STORAGE_USE_EMULATOR=true`.

Files over 5 MiB go to the cloud in parts. If the request sending one is cut off (its time
limit, or the client leaving), the parts already sent are thrown away; if the server itself
stops at that moment, they stay until the bucket's own clean-up removes them, so give it a
rule that removes unfinished multipart uploads after a day or so (S3 and Google Cloud call
it a lifecycle rule).

## Limits

`uploads.max_file_bytes` (default 1 GiB) and `uploads.max_chunk_bytes` (default 8 MiB, for
resumable uploads). Whether the time limit (`server.request_timeout`, 30 seconds by default)
applies depends on the way in:

| Way in | Largest request | Time limit |
|---|---|---|
| A file field on an admin form | `max_file_bytes` | yes: the whole form must arrive in time |
| `POST /api/files` | `max_file_bytes` | no |
| `POST /api/uploads`, each `PATCH` piece, finishing | `max_chunk_bytes` per piece | no |
| `GET /api/files/{id}/content` (downloads) | | no |
| Your own routes | axum's default (2 MiB) unless you set one | yes |

So very large files should go through the API, ideally as resumable uploads.

## File fields on forms

```sh
cadmus generate model Product name:string photo:file
```

A file field holds a file's id. On the admin form it is a file picker that shows the current
file, a preview for PNG, JPEG, GIF, WebP and AVIF images, and "Remove the file". Lists show
the file's name, linked to it. Anyone who may view the record may download its file. Files
from a form that is then rejected are removed, and so are those of a form cut off before it
is saved (by the time limit, or the browser leaving), a couple of seconds later.

A hand-written integer field becomes a file field with `ModelOptions::file_fields(["photo"])`.

Files sent through an admin form must finish within `server.request_timeout` (see
[Limits](#limits)), so very large files should go through the API. Replacing or removing a file on a
form leaves the old one stored (it is still listed at `/api/files`).

## Through the API

| Request | What it does |
|---|---|
| `POST /api/files` (multipart form, field `file`) | uploads a file; answers `201` with its record |
| `GET /api/files`, `GET /api/files/{id}` | file details |
| `GET /api/files/{id}/content` | downloads the file |
| `DELETE /api/files/{id}` | deletes it; `409` while a record's file field still names it |

To fill a file field through the API, upload the file, then send its `id` in the field.
Uploads need the `files` permissions (see [Accounts and permissions](accounts.md)).

Because anyone who may view a record may download its file, a file field only accepts a file
the account uploaded itself, any file if it has the `files` view permission, or the file the
record already has. Any other id, including one that names no file, answers `422` with code
`invalid_field`.

## Resumable uploads

Large files can be sent in pieces, and the upload continues after a dropped connection:

1. `POST /api/uploads` with `{"filename", "size", "content_type"}` gives an upload `id`.
2. `PATCH /api/uploads/{id}` with the header `Upload-Offset: N` and the next bytes, in
   order. A wrong offset gets `409` with the right one.
3. `GET /api/uploads/{id}` tells how much has arrived: that is where a client resumes.
4. The piece that completes the file answers `201` with the file's record. If that answer
   is lost, `GET` says `"complete": true` with the record in `file`, and an empty `PATCH`
   at the final offset answers `201` with it again.
5. `DELETE /api/uploads/{id}` cancels.

Uploads survive server restarts and can continue on another server. Stored names are chosen
by the server; the original file name is kept only as a label.

An upload is kept for a day after it last changed (`uploads.expire_after`): an unfinished
one is then removed with its pieces, and a finished one forgets which file it made (the file
stays). Asking about it then answers `404`; start again. Expired uploads are removed a few at
a time as new ones start; `Uploads::remove_expired` removes them all, for instance from a
[command of your own](commands.md#commands-of-your-own) run on a schedule.

## In your own code

`Storage` (`put`, `get`, `delete`, `sink`) and `Uploads` are available for your own
handlers; see the [API reference](https://docs.rs/cadmus).
