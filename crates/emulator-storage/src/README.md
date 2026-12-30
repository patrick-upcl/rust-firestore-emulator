# emulator-storage (`src`)

## Overview
`lib.rs` has the routes and the resumable upload commands, `upload.rs` receives and parses request bodies, `json_api.rs` translates the JSON API of server SDKs to the handlers of `lib.rs`, `object.rs` holds the metadata of one object, and `store.rs` the buckets.

## Interface
- `[lib.rs:router]` — `pub fn router() -> Router`: the service, with its own empty set of buckets.

## Invariants
- `[lib.rs:Emulator::finish_upload]`: an object is stored only when all its bytes have arrived.
- `[lib.rs:Emulator::continue_upload]`: a chunk counts only when it arrived completely, so `X-Goog-Upload-Size-Received` is always a safe offset to resume from. A finished upload is remembered for a client that missed the last response.
- `[upload.rs:Emulator::receive]`: every byte of an unfinished upload holds a permit of `Emulator::pending`, and a body that is silent for a minute is dropped. Read large bodies only through this function.
- `[store.rs:Store::next_generation]`: generations never repeat, also not after a reset.
- `[json_api.rs:check]`: a parameter, method or path that is not implemented is a `501`, never ignored.
- `[lib.rs:download]`: header values come from clients; a value that is not valid in a header is left out.
- Locks are never held across an `.await`.

## Side Effects
- Keeps all data in memory, and logs with `tracing`. Nothing else.

## Verification
- Run: `cargo nextest run -p emulator-storage`
- Run (web client and server SDK against the built binary): `just sdk-test`, or `15-storage.test.ts` alone.
