# emulator-storage

## Overview
In-memory emulator for Cloud Storage for Firebase. It serves the `/v0` REST API that the `firebase/storage` web client uses, on its own port (`--storage-host-port` / `FIREBASE_STORAGE_EMULATOR_HOST`). It depends on no other workspace crate.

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

A bucket exists as soon as it is named, and is empty until something is uploaded.

## Not Supported
- The Google Cloud Storage JSON and XML APIs that *server* SDKs such as `@google-cloud/storage` use.
- App Check, persistence, object versioning, and uploads without `X-Goog-Upload-Protocol`.
- Object names with an empty path segment (`a//b`, `a/`) are refused. Cloud Storage for Firebase [does not support them](https://firebase.google.com/docs/reference/js/storage#listall_5672645) either.

## Limits
One object is at most 512 MiB. Unfinished uploads together hold at most 1 GiB, and are dropped after 10 silent minutes or when there are more than 1,000. Stored objects have no limit in total.

## Subdirectories & Boundaries
- `src`: [./src/README.md](./src/README.md) - Routes, upload protocols, and the object store.
- `tests`: Black-box tests of the router, without sockets.
