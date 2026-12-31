# emulator-storage

## Overview
In-memory emulator for Cloud Storage for Firebase. It serves the `/v0` REST API that the `firebase/storage` web client uses, and what server SDKs such as the Firebase Admin SDK need of the Cloud Storage JSON API, on its own port (`--storage-host-port` / `FIREBASE_STORAGE_EMULATOR_HOST`). Security Rules come from [`emulator-rules`](../emulator-rules/README.md). Design: [docs/designs/security-rules-web-sdk-and-storage.md](../../docs/designs/security-rules-web-sdk-and-storage.md).

## Access

| `Authorization` header | Caller |
| --- | --- |
| `Firebase owner` or `Bearer owner` | Full access, rules do not apply |
| `Firebase <ID token>` or `Bearer <ID token>` | `request.auth` in rules. Signature and expiry are not checked. |
| none | Signed out: `request.auth` is `null` |
| anything else | `401` |

Server SDKs send no header to an emulator. They use [another API](#requests), where a missing header means full access, except for browsers (`Origin` or `Sec-Fetch-Site` header). An ID token is refused there.

**Without rules, everyone but the owner is refused.** Rules stay in memory; load them with `@firebase/rules-unit-testing`, or with:

```shell
jq -n --rawfile rules storage.rules '{rules: {files: [{name: "storage.rules", content: $rules}]}}' |
  curl -X PUT --data-binary @- http://127.0.0.1:9199/internal/setRules
```

A file with a `resource` applies to the bucket of that name only. Each request replaces all loaded rules, or changes nothing when a file does not compile.

- `GET` is `get`, a listing is `list` on its folder, an upload is `create`, `PATCH` is `update`, `DELETE` is `delete`.
- An upload over an existing object needs both `create` and `update`: the documentation and reports about production disagree.
- `request.resource` has every property of `resource`. The documentation leaves out `generation`, `metageneration`, `etag`, `timeCreated` and `updated`, which real rules use.
- Listings by clients need `delimiter=/`, as the SDK sends it. A prefix that ends inside a name is judged as its parent folder.
- A download URL with the right `token` needs no permission.
- `firestore.get()` and `firestore.exists()` read the Firestore emulator of the same process, in the project that the token names (`aud`). For signed-out callers it is the only project that has the database; the request is refused when there are several.

## Requests

| Request | Purpose |
| --- | --- |
| `POST /v0/b/{bucket}/o?name=…` | Upload, `multipart` or `resumable` (`X-Goog-Upload-Protocol`) |
| `GET /v0/b/{bucket}/o` | List: `prefix`, `delimiter`, `pageToken`, `maxResults` (at most 1,000) |
| `GET /v0/b/{bucket}/o/{path}` | Metadata, or the data with `?alt=media` (one `Range` is supported) |
| `PATCH /v0/b/{bucket}/o/{path}` | Update metadata; `null` removes a value |
| `DELETE /v0/b/{bucket}/o/{path}` | Delete |
| `POST /internal/reset` | Empty every bucket and drop unfinished uploads; keeps the rules |
| `PUT /internal/setRules` | Load rules |

Server SDKs find the emulator through `STORAGE_EMULATOR_HOST=http://127.0.0.1:9199`, which the Node.js Admin SDK derives from `FIREBASE_STORAGE_EMULATOR_HOST`. For them:

| Request | Purpose |
| --- | --- |
| `POST /upload/storage/v1/b/{bucket}/o?uploadType=…` | Upload, `multipart` or `resumable` (then `PUT` to the returned `Location`) |
| `GET …/b/{bucket}/o` | List with metadata: `prefix`, `delimiter`, `pageToken`, `maxResults` |
| `GET`, `PATCH`, `DELETE …/b/{bucket}/o/{path}` | As with `/v0`; `generation` must be the latest one |

`…` is `/storage/v1`, `/download/storage/v1` or nothing. Everything else is a `501` that names what is missing.

A bucket exists as soon as it is named, and is empty until something is uploaded.

## Import
`--import` also loads the `storage_export` folder of a `firebase emulators:export` folder, with the metadata, the versions and all download tokens of every object, so stored download URLs stay valid. An object without a download token gets one. The size and the MD5 hash of every object are checked: a damaged or missing file and an unknown metadata field stop the start with an error that names the file. Git can cause this when it changes the line endings of text files (`* -text` in `.gitattributes` prevents it). A data file without a metadata file has no name and is not loaded, and the log says so.

There is no export. Objects are kept in memory, so an import needs about as much memory as the objects are large.

## Not Supported
- From the JSON API: requests about buckets, copying and moving, composing, access control, preconditions (`ifGenerationMatch`), older versions, signed URLs, batches, and choosing the download token.
- App Check, saving data to disk, object versioning, and uploads without `X-Goog-Upload-Protocol`.
- Object names with an empty path segment (`a//b`, `a/`) are refused. Cloud Storage for Firebase [does not support them](https://firebase.google.com/docs/reference/js/storage#listall_5672645) either.

## Limits
One object is at most 512 MiB. Unfinished uploads together hold at most 1 GiB, and are dropped after 10 silent minutes or when there are more than 1,000. Stored objects have no limit in total.

## Subdirectories & Boundaries
- `src`: [./src/README.md](./src/README.md) - Routes, access checks, upload protocols, and the object store.
- `tests`: Black-box tests of the router, without sockets.
