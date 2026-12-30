# emulator-storage

## Overview
In-memory emulator for Cloud Storage for Firebase. It serves the `/v0` REST API that the `firebase/storage` web client uses, and what server SDKs such as the Firebase Admin SDK need of the Cloud Storage JSON API, on its own port (`--storage-host-port` / `FIREBASE_STORAGE_EMULATOR_HOST`). It depends on no other workspace crate. Design: [docs/designs/security-rules-web-sdk-and-storage.md](../../docs/designs/security-rules-web-sdk-and-storage.md).

Every caller has full access; credentials are not read.

## Requests

| Request | Purpose |
| --- | --- |
| `POST /v0/b/{bucket}/o?name=…` | Upload, `multipart` or `resumable` (`X-Goog-Upload-Protocol`) |
| `GET /v0/b/{bucket}/o` | List: `prefix`, `delimiter`, `pageToken`, `maxResults` (at most 1,000) |
| `GET /v0/b/{bucket}/o/{path}` | Metadata, or the data with `?alt=media` (one `Range` is supported) |
| `PATCH /v0/b/{bucket}/o/{path}` | Update metadata; `null` removes a value |
| `DELETE /v0/b/{bucket}/o/{path}` | Delete |
| `POST /internal/reset` | Empty every bucket and drop unfinished uploads |

Server SDKs find the emulator through `STORAGE_EMULATOR_HOST=http://127.0.0.1:9199`, which the Node.js Admin SDK derives from `FIREBASE_STORAGE_EMULATOR_HOST`. For them:

| Request | Purpose |
| --- | --- |
| `POST /upload/storage/v1/b/{bucket}/o?uploadType=…` | Upload, `multipart` or `resumable` (then `PUT` to the returned `Location`) |
| `GET …/b/{bucket}/o` | List with metadata: `prefix`, `delimiter`, `pageToken`, `maxResults` |
| `GET`, `PATCH`, `DELETE …/b/{bucket}/o/{path}` | As with `/v0`; `generation` must be the latest one |

`…` is `/storage/v1`, `/download/storage/v1` or nothing. Everything else is a `501` that names what is missing.

A bucket exists as soon as it is named, and is empty until something is uploaded.

## Not Supported
- From the JSON API: requests about buckets, copying and moving, composing, access control, preconditions (`ifGenerationMatch`), older versions, signed URLs, batches, and choosing the download token.
- App Check, persistence, object versioning, and uploads without `X-Goog-Upload-Protocol`.
- Object names with an empty path segment (`a//b`, `a/`) are refused. Cloud Storage for Firebase [does not support them](https://firebase.google.com/docs/reference/js/storage#listall_5672645) either.

## Limits
One object is at most 512 MiB. Unfinished uploads together hold at most 1 GiB, and are dropped after 10 silent minutes or when there are more than 1,000. Stored objects have no limit in total.

## Subdirectories & Boundaries
- `src`: [./src/README.md](./src/README.md) - Routes, upload protocols, and the object store.
- `tests`: Black-box tests of the router, without sockets.
