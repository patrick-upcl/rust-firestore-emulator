# Security Rules, Web Client SDK, and Cloud Storage

*   **Author:** External contributor
*   **Status:** Proposed (the rules engine, PR 2, is implemented)
*   **Date:** 2026-12-30

--------------------------------------------------------------------------------

## Overview

Today the emulator serves *server* SDKs: every caller is trusted, and there is no Security Rules support, no `Write` stream, only one target per `Listen` stream, and no Cloud Storage. This design adds what an application needs to run its own `@firebase/rules-unit-testing` suite and its browser client against this emulator: Firestore Security Rules, the `firebase/firestore` client in Node and in browsers, and Cloud Storage for Firebase with its rules.

The protocol facts below were recorded by putting a logging proxy between `firebase` 13.1.0 / `@firebase/rules-unit-testing` 6.0.0 and an existing emulator, and checked against the TypeScript sources published in the packages' source maps.

## The Problem

1.  **Client SDK calls do not work.** `setDoc`, `updateDoc`, `deleteDoc` and `writeBatch` use the `Write` stream, which is `unimplemented!` in [`emulator-grpc`](../../crates/emulator-grpc/src/lib.rs). `getDoc`, `getDocs` and `onSnapshot` share *one* `Listen` stream with many targets, while [`listener.rs`](../../crates/emulator-database/src/listener.rs) accepts only target `1`.
2.  **Browsers cannot connect.** They speak WebChannel, not gRPC, and need CORS plus the REST verbs `:batchGet` and `:commit`, which answer `501` today.
3.  **Rules cannot be loaded or enforced**, and credentials in request metadata are ignored.
4.  **There is no Storage service.**

## Goals

*   Run an unmodified `rules-unit-testing` suite for Firestore and for Storage.
*   Run the `firebase` web client in Node and in browsers.
*   One rules engine, shared by both services, that never allows a request it cannot prove is allowed.
*   No change for existing users (see [Existing users](#existing-users-are-unaffected)).

## Non-Goals

*   App Check, token signature or expiry checks, custom-token exchange (that is the Auth emulator).
*   Realtime Database, the Emulator Hub, the rules coverage report, Cloud Functions triggers.
*   Most of the Google Cloud Storage JSON/XML API used by *server* Storage SDKs. Of the JSON API, only uploading, reading, listing and deleting objects is covered.
*   Pipelines under rules: denied for non-owner callers while rules are loaded.
*   Persistence of rules or files, and `.fsemu` export of either.
*   Re-checking an open listener when the rules, or a document read through `get()`, change.
*   `hashing.*` in rules (refused when the rules are loaded).

## What the SDKs Send

### `@firebase/rules-unit-testing`

| Purpose | Request | Answer |
| --- | --- | --- |
| Load Firestore rules | `PUT /emulator/v1/projects/{project}:securityRules`, body `{"rules":{"files":[{"content":"…"}]}}`, `content-type: text/plain`, no credentials | `200`; on error `400 {"error":{"code":400,"message":"Error compiling rules:\nL1:12 …","status":"INVALID_ARGUMENT"}}` (the SDK shows the body) |
| Clear Firestore | `DELETE /emulator/v1/projects/{p}/databases/(default)/documents` | exists already |
| Load Storage rules | `PUT /internal/setRules`, body `{"rules":{"files":[{"name":"storage.rules","content":"…"}]}}` | `200 {"message":…}` / `400 {"message":…}` |
| Clear Storage | `clearStorage()` lists and deletes as `owner`; suites also call `POST /internal/reset`, which empties every bucket and keeps the rules | `200` |

Hosts come from the config object or from `FIRESTORE_EMULATOR_HOST` and `FIREBASE_STORAGE_EMULATOR_HOST`; the hub is optional. `assertFails` accepts the code `permission-denied`, or a message containing `permission_denied`, `permission denied` or `unauthorized`.

### Credentials

| Caller | Firestore | Storage |
| --- | --- | --- |
| Signed-in test user | `Authorization: Bearer <jwt>` | `Authorization: Firebase <jwt>` |
| Signed out | no header | no header |
| `withSecurityRulesDisabled`, server SDKs with `FIRESTORE_EMULATOR_HOST` set | `Authorization: Bearer owner` | `Authorization: Firebase owner` |

The JWT is unsigned: base64url header `{"alg":"none","type":"JWT"}`, payload, empty signature. The payload carries `sub`, `user_id`, `firebase.sign_in_provider`, custom claims, and **`iat: 0, exp: 3600`**, so expiry must not be enforced. In rules, `request.auth.uid` is `sub` and `request.auth.token` is the payload. A header that is neither `owner` nor a decodable JWT is `UNAUTHENTICATED`, never "signed out".

### Firestore from Node: gRPC

The Node build uses gRPC on the same port, with credentials in the `authorization` metadata.

*   **`Write` stream.** Client: `{database}`. Server: `{streamId, streamToken}`; the token must be non-empty. Client: `{streamToken, writes}`. Server: `{streamToken, writeResults, commitTime}`. One request is one atomic commit. A denied or failed commit ends the stream with its gRPC status (`7`, `5`, …), and the client opens a new one. On shutdown the client sends an empty `writes` with the last token and half-closes; the server answers with a token and status `0`.
*   **`Listen` stream.** The client picks even target ids (`1002`, `1004`, …) and adds or removes targets at any time. Per target: `ADD`, then `documentChange` or `documentDelete`, then `CURRENT` with a resume token, then a target-less `NO_CHANGE` carrying `readTime`. `removeTarget` is answered by `REMOVE`. A denied target gets `ADD`, then `REMOVE` with `cause.code = 7`; the stream and its other targets live on.
*   **Transactions** never call `BeginTransaction`. They send `BatchGetDocuments` without a transaction id, then `Commit` with `updateTime` or `exists: false` preconditions; `FAILED_PRECONDITION` triggers a retry.
*   Counts use `RunAggregationQuery`. `limitToLast` arrives as reversed order plus limit.

### Firestore from browsers: WebChannel and REST

`Listen` and `Write` run over WebChannel (version 8) at `/google.firestore.v1.Firestore/{Listen|Write}/channel`:

1.  **Open:** `POST ?VER=8&database=…&RID=<n>&CVER=22&X-HTTP-Session-Id=gsessionid`. The form body has `headers=<CRLF-separated request headers, including Authorization>`, `count`, `ofs` and `req0___data__=<JSON>`. Answer: `<length>\n[[0,["c","<SID>","",8,12,30000]]]`.
2.  **Back channel:** `GET ?RID=rpc&SID=…&AID=<last array id seen>&CI=0|1&TYPE=xmlhttp`. The server streams `<length>\n[[<id>,[<proto JSON>]],…]` chunks and `["noop"]` keep-alives. `CI=1` means long polling: answer one batch, then end the response. Batches after `AID` must be resent when a back channel reconnects.
3.  **Forward:** `POST ?SID=…&RID=<n+1>&AID=…` with more `reqN___data__`. Answer: `<length>\n[<back channel present 0|1>,<last array id>,<outstanding bytes>]`.
4.  **Error:** `[[<id>,[{"error":{"message":"…","status":"PERMISSION_DENIED"}}]]]`. **Close:** `POST …&TYPE=terminate`.

Payloads are the ProtoJSON that [`googleapis`](../../crates/googleapis) already (de)serialises. `<length>` counts UTF-16 code units, not bytes. Unary calls use REST: `documents:batchGet`, `:commit`, `:runAggregationQuery` with `content-type: text/plain`. CORS: reflect `Origin`, allow credentials, and allow `authorization, google-cloud-resource-prefix, x-goog-api-client, x-goog-api-key, x-goog-request-params` on `OPTIONS`.

### Storage: REST

| Operation | Request on `/v0/b/{bucket}/o` |
| --- | --- |
| Upload up to 256 KiB | `POST ?name=…`, `X-Goog-Upload-Protocol: multipart`, `multipart/related` with a JSON part and a data part |
| Larger upload | `POST ?name=…`, `X-Goog-Upload-Protocol: resumable`, `X-Goog-Upload-Command: start` → headers `X-Goog-Upload-URL` and `X-Goog-Upload-Status: active`; then `POST` to that URL with `upload`, `upload, finalize`, `finalize`, `query` or `cancel` and `X-Goog-Upload-Offset` |
| Metadata / download | `GET /{path}`, `GET /{path}?alt=media[&token=…]` (`Range` → `206`) |
| Update metadata / delete | `PATCH /{path}`, `DELETE /{path}` |
| List | `GET ?prefix=…&delimiter=/&pageToken=…&maxResults=…` → `{prefixes, items: [{name, bucket}], nextPageToken}` |

`{path}` is one percent-encoded segment. Metadata JSON has `bucket`, `name`, `generation`, `metageneration`, `size` (string), `contentType`, `md5Hash`, `crc32c`, `etag`, `downloadTokens`, `metadata`, `timeCreated`, `updated`, and the other content headers. `403` becomes `storage/unauthorized`, `404` becomes `storage/object-not-found`, `401` becomes `storage/unauthenticated`. A bucket exists as soon as it is named. CORS is `*` and exposes the `x-goog-upload-*` headers.

## Technical Plan

### Crates

```text
emulator-rules      new, no workspace dependencies: text → Ruleset → Decision
   ▲        ▲
   │        └────── emulator-storage   new: Axum router, buckets, own port
   │
emulator-database   holds the ruleset per project, enforces it
   ▲        ▲
   │        └────── emulator-http      rules endpoint, REST verbs, CORS, WebChannel
emulator-grpc       credentials from metadata, Write stream
```

### Rules engine (`emulator-rules`)

```rust
let rules = Ruleset::parse(Service::Firestore, source)?;       // Err(LoadError { line, column, message })
let mut budget = LookupBudget::single_document();              // or multi_document(), storage()
match rules.evaluate(&request, &documents, &mut budget) {
    Outcome::Decided(Decision { allowed, reason }) => …,       // reason: "false for 'get' @ L12:7"
    Outcome::NeedsDocument(lookup) => …,                       // fetch it, then evaluate again
}
```

*   **`Request`** holds the method (`get`, `list`, `create`, `update`, `delete`), path, `auth`, `time`, `resource`, the new resource, and `query`/`params`, as engine `Value`s. Each service converts its own data; the engine knows no protobuf.
*   **`Documents`** is a synchronous trait with one method, answering `Found`, `Missing` or `Pending` for a path in its *before* or *after* state. The engine does no I/O: on `Pending` it stops and returns `NeedsDocument`, so async callers fetch and call again. Evaluation is pure, so repeating it is safe.
*   **Errors** in a condition deny, except where `&&` or `||` is decided by the other side. Exceeding a limit denies the whole request and cannot be recovered.
*   **Loading refuses** unknown functions, methods, types, variables and syntax, wrong argument counts, invalid literal regular expressions, recursion, and everything listed as unsupported in the crate README, with line and column.
*   **Queries** are judged against what *could* match, as [documented](https://firebase.google.com/docs/firestore/security/rules-query), not against stored documents. The caller passes `RequestPath::collection` or `RequestPath::collection_group` and builds `resource` with `query_resource` from the query's filters. A field no filter constrains is *undetermined*: using it is an error, so it denies unless `&&`/`||` decides without it. For `or`, `in` and `array-contains-any` the caller expands the filter to a disjunction and evaluates once per branch; all must allow.

### Enforcement in Firestore

`FirestoreProject` gains `rules: Option<Arc<Ruleset>>`. Transport layers turn credentials into `Caller::Owner` or `Caller::Client { auth }` and pass it down; `emulator-database` decides. `Owner`, or no ruleset, skips everything below.

| RPC | Method and moment |
| --- | --- |
| `GetDocument`, `BatchGetDocuments` | `get` per document, with the document as read; `resource` is `null` when missing. `BatchGet` shares one `multi_document` budget. |
| `RunQuery`, `ListDocuments`, `RunAggregationQuery` | `list`, before running. `request.query` has `limit`, `offset`, `orderBy`; leave out what the query does not set, so that `request.query.limit <= 10` denies a query without a limit. |
| `Listen` | Document target: `get` when added and again for every new version. Query target: `list` when added. Denied: `REMOVE` with `cause`. |
| `Commit`, `Write`, `CreateDocument`, `UpdateDocument`, `DeleteDocument` | Per write: `create` if the document does not exist, `update` if it does, `delete`. One denial refuses the whole commit. |
| `BatchWrite` | As above, but each write stands alone. |
| `ListCollectionIds`, `PartitionQuery`, `ExecutePipeline` | Owner only. |

**Writes** are checked at the end of `apply_sealed_commit_writes`, where all write leases are held and transforms have been applied at the real `commit_time`, so `request.time == request.resource.data.updatedAt` holds for a server timestamp. Three points matter:

*   Stage *all* writes first, then evaluate each: `resource` is the state before the commit, `getAfter()` the state after all writes. When one document is written twice in a commit, each write is judged on the state it saw.
*   `apply_sealed_commit` runs a synchronous closure holding content guards. Documents read by `get()` must be fetched *before* it: run the rules once on provisional staged state in the async part, collecting `NeedsDocument`, then decide inside the closure from those values. Reading other documents while holding guards can deadlock two commits. If the closure still meets `NeedsDocument`, abort and retry the commit.
*   Rules run before preconditions are reported, so a denied caller cannot probe for existence.

### Web client protocol

WebChannel is a transport adapter in `emulator-http/src/webchannel/`. It keeps sessions (`SID` → outgoing array buffer, back channel, credentials from the opening `POST`), and feeds the *same* `Listen` and `Write` stream handlers as gRPC. It contains no Firestore semantics, so it needs only their stream-in/stream-out signature. Idle sessions expire.

### Storage (`emulator-storage`)

A separate crate with its own Axum router and port: `--storage-host-port` / `FIREBASE_STORAGE_EMULATOR_HOST`. Without the option nothing is bound. Files live in memory, per bucket. Rules are loaded per server, or per bucket when an entry names one. As in the official tooling, **Storage without rules refuses non-owner requests** with a message saying how to load them.

*   `GET` is `get`; list is `list` on the prefix path; upload is `create` for a new name; `PATCH` is `update`; `DELETE` is `delete`. The path is `/b/{bucket}/o/{object path}`.
*   For an **overwrite** the documentation and observed production behaviour disagree on `create` or `update`. Until settled, require *both* to allow.
*   Check an upload once, when all bytes have arrived, because rules may use `size` and `md5Hash`. Store nothing before that.
*   `firestore.get()` / `firestore.exists()` read from the `FirestoreProject` in the same process, through a small trait implemented in `src/`, so that the crate does not depend on `emulator-database`.
*   A download URL with a valid `token` bypasses the rules.

### Existing users are unaffected

*   Until rules are loaded, no credentials are parsed and no rule code runs. Rules are loaded only by the `PUT` above or the new `--rules <file>` flag.
*   With rules loaded, server SDKs keep full access: with `FIRESTORE_EMULATOR_HOST` set they send `Bearer owner` (`@google-cloud/firestore`, `build/src/index.js`).
*   With rules loaded, a call *without* credentials is a signed-out user, as in production. That affects hand-written REST calls and this repository's web UI, which must start sending `Bearer owner`.
*   The multi-target `Listen` keeps the message order of today's single target.
*   Storage opens no port unless asked.

## Detailed Implementation Plan

Sizes are lines including tests: S < 400, M < 1,000, L < 2,500, XL more.

| PR | Content | Size | Touches | Needs |
| --- | --- | --- | --- | --- |
| 1 | This document | S | `docs/` | – |
| 2 | Rules engine | XL, in reviewable commits | `crates/emulator-rules/` (new) | – |
| 3 | gRPC `Write` stream | M | `emulator-grpc` (`write`, new `write_stream.rs`) | – |
| 4 | Multi-target `Listen` | L | `emulator-database/src/listener.rs` | – |
| 5 | REST `:batchGet`, `:commit`; CORS | M | `emulator-http/src/routes/projects/` | – |
| 6 | WebChannel | L | `emulator-http/src/webchannel/` (new), one route in `lib.rs` | 3 (stream signature) |
| 7 | Storage service, owner and open access only | L | `crates/emulator-storage/` (new), `src/` flag | – |
| 8 | Load rules, credentials, enforce on reads, queries, listeners | L | `emulator-database/src/rules.rs` (new), `project.rs`, handlers in `emulator-grpc` and `emulator-http`, `routes/emulator.rs`, `ui/` header | 2, 4, 5 |
| 9 | Enforce on writes, `getAfter` | L | `emulator-database/src/database/commit.rs`, `rules.rs` | 3, 8 |
| 10 | Storage rules | M | `emulator-storage` | 2, 7 |

**In parallel from today: 2, 3, 4, 5 and 7** touch disjoint files. PR 6 can start against the existing `listen` signature. PRs 8 and 10 can start against the engine's public API. Shared files where a conflict is possible but trivial: root `Cargo.toml`, `crates/README.md`, `src/main.rs`.

**Boundaries to keep:** only `emulator-database` and `emulator-storage` call the engine; the engine never depends on them. Transports only produce a `Caller`. WebChannel only moves messages.

## Verification Plan

*   **Engine:** unit tests per feature quoting the documentation page for the expected value; property tests that parsing and evaluation never panic; hostile inputs in a thread with a 1.5 MiB stack.
*   **Protocols:** black-box tests in [`emulator-tests`](../../crates/emulator-tests) replaying the exchanges described above.
*   **End to end:** a client suite in [`test-suite/`](../../test-suite) using `firebase` and `rules-unit-testing`, run by `just sdk-test`. PRs 3 to 6 without rules can also run against Cloud Firestore. Running rules against the cloud needs deploying a ruleset to the test project; that is a maintainer decision.

## Open Questions

Only production can settle these. The engine now takes the stricter or the documented answer.

1.  Call depth: the language page says 20, the conditions page says 10. *Now 20.*
2.  How is the limit of 1,000 expressions counted, and is it per write or per batch? *Now every evaluated operation except literals, per write.*
3.  Storage overwrite: `create` or `update`? *Now both must allow (PR 10).*
4.  Storage `list`: is the rule matched against the prefix itself? *Now yes.*
5.  Queries: does a `!=` or `not-in` filter prove anything to a rule? Is the type of a numeric equality known (`where('n','==',1)` also matches `1.0`)? Can a `<` filter return `NaN`? What is `request.path`? *Now no, no, no, and undetermined.*
6.  The language page says overlapping `read` and `get` in one block "would fail", but also that rules combine by OR. *Now OR.*
7.  `replace()`: is `\1` or `$1` in the substitution special? *Now literal.* `split()`: are trailing empty strings kept? *Now kept.* `size()`: code points or UTF-16 units? *Now code points.* `math.round(-2.5)`: `-3` or `-2`? *Now `-3`.*
8.  Does an unused `let` or argument whose expression fails also fail the function? *Now yes.*
9.  `request.resource` on `delete`: `null` or absent? *Now `null`; absent on reads, where the reference says it is not present.*
10. Are functions before the `service` block allowed? *Now yes.* Is a duplicate key in a map literal an error? *Now yes.*

## Alternatives Considered

*   **Evaluate queries on the matching documents.** Simpler, but it allows queries that production refuses, which is precisely the mistake rule tests must catch.
*   **An async document lookup in the engine.** It would force the commit closure to be async, or a blocking bridge inside it.
*   **A generic CEL library.** Rules differ from CEL in types, paths, error handling and limits; the evaluator is the smaller part of the work.
*   **Storage on the Firestore port.** The client SDK configures the two hosts separately, and `/v0` plus `/internal` routes would mix with the fallback UI.
