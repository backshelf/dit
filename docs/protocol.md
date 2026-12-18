# dit Protocol Specification

This document specifies the storage formats, wire protocols, folder-remote layout, and local IPC protocol used by `dit`. It is verified directly against `crates/dit-core` and `crates/dit-ipc`, and serves as the normative contract tested by `dit-conformance`.

## Contents

1. [Content-Addressed Object Formats](#1-content-addressed-object-formats)
2. [Pack Wire Format](#2-pack-wire-format)
3. [Folder-Remote Layout](#3-folder-remote-layout)
4. [HTTP Hub Protocol](#4-http-hub-protocol)
5. [Local IPC Protocol (`dit-ipc`)](#5-local-ipc-protocol-dit-ipc)

---

## 1. Content-Addressed Object Formats

Every piece of versioned state in `dit` — file leaves, content-defined chunks, document trees, saves, and commits — is stored as an immutable, content-addressed object.

### 1.1 Object Kinds and Identifiers

An object consists of a 1-byte kind discriminant and an arbitrary byte body:

| Kind | Byte (`u8`) | Meaning |
| --- | --- | --- |
| `Blob` | `1` | Leaf bytes (`<= 256 KiB`), a single chunk of a `Chunked` leaf, or a JSON side-list array |
| `Chunked` | `2` | Ordered list of `Blob` chunk object IDs for a leaf larger than `256 KiB` |
| `Tree` | `3` | Binary-encoded DAW document partition (`TreeObject`) |
| `Save` | `4` | UTF-8 JSON `Save` record |
| `Commit` | `5` | UTF-8 JSON `Commit` record |

Any other kind byte (`0`, `6..=255`) is invalid and MUST be rejected.

**Object ID rule:**

```text
ObjectId = SHA-256( kind_byte || body )
```

- Raw representation: 32 bytes.
- Text / JSON representation: 64 lowercase ASCII hexadecimal characters (`^[0-9a-f]{64}$`).
- Reference test vector: an empty `Blob` (`[0x01]`) has ID `4bf5122f344554c53bde2ebb8cd2b7e3d1600ad631c385a5d7cce23c7785459a`.

### 1.2 On-Disk Object Framing

In both local repositories (`.dit/objects/`) and folder remotes (`objects/`), each object is stored at:

```text
<objects-dir>/<id[0..2]>/<id>
```

where `<id>` is the 64-character lowercase hex ID and `<id[0..2]>` is its 2-character shard prefix.

- **Payload:** A single complete Zstandard frame (compressed at level 3 with the decompressed content size written into the frame header) whose decompressed bytes are `kind_byte || body`.
- **Durability:** Objects are written to a sibling temporary file (`.tmp-<pid>-<counter>`) inside the shard directory, flushed to stable storage (`fsync` / `F_FULLFSYNC` barrier), and atomically renamed into place, followed by a shard-directory sync on Unix. Existing object files are never overwritten.
- **Verification on read:** Readers decompress the frame, verify that the first byte is a valid `ObjectKind`, recompute `SHA-256(kind_byte || body)`, and reject any mismatch as corrupt without attempting repair.

### 1.3 Leaves and Content-Defined Chunking (CDC)

A leaf (document text leaf, document binary blob leaf, raw unreadable file, or tracked sample file) is stored as:

- A single `Blob` object when `bytes.len() <= 262_144` (`LEAF_INLINE_MAX = 256 KiB`).
- Otherwise, cut into variable-size chunks using the Gear rolling hash below; each chunk is stored as a `Blob`, and the leaf is represented by a `Chunked` object referencing those chunk IDs in order.

**CDC parameters (part of the storage format; changing any parameter orphans existing chunks):**

- `MIN = 16 * 1024` (16,384 bytes) — no chunk except the final chunk is shorter than `MIN + 1` bytes.
- `MAX = 256 * 1024` (262,144 bytes) — no chunk exceeds `MAX` bytes.
- `MASK = 0xffff_0000` (top 16 bits zero; expected cut ~64 KiB past `MIN`).
- `GEAR: [u32; 256]` — generated once by xorshift32 (`x ^= x << 13; x ^= x >> 17; x ^= x << 5`) from initial state `x = 0x9e37_79b9` (`GEAR[0] = 1_359_758_873`).

**Cut rule** for a chunk starting at offset `start` in `data`:

```text
end = min(data.len(), start + MAX)
if start + MIN >= end:
    return end
hash: u32 = 0
for i in (start + MIN)..end:
    hash = (hash << 1).wrapping_add(GEAR[data[i]])
    if (hash & MASK) == 0:
        return i + 1
return end
```

Streaming writers (`Batch::put_reader`) buffer `MAX + 1` bytes and apply the exact same `next_cut` rule so chunk boundaries are identical regardless of read size.

### 1.4 `Chunked` Body (Kind `2`)

```text
chunked_body = [u8; 32]*   // chunk Blob ObjectIds concatenated in order
```

- A body whose byte length is not a multiple of 32 is malformed.
- Every referenced chunk object MUST have kind `Blob` (`1`); nested `Chunked` objects are invalid.

### 1.5 `Tree` Body (Kind `3`)

A `Tree` partitions a DAW document into ordered `Part`s and `Leaf` entries such that concatenating all leaf bytes in order reconstructs the masked document byte-for-byte. All multi-byte integers are unsigned little-endian.

```text
tree_body = u8 version (= 1) || u32 part_count || part*
part      = u8 part_kind || opt_str tag || opt_str id || u32 leaf_count || leaf*
leaf      = u8 leaf_kind || opt_str tag || [u8; 32] object_id
opt_str   = u8 0
          | u8 1 || u32 byte_len || [u8; byte_len] (valid UTF-8)
```

| Field | Values |
| --- | --- |
| `version` | `1` |
| `part_kind` | `0` = `Gap`, `1` = `Track`, `2` = `Section` |
| `leaf_kind` | `0` = `Text`, `1` = `Blob` |

Decoders MUST reject unknown version/kind/string-marker bytes, invalid UTF-8, truncated bodies, and trailing bytes, and MUST NOT pre-allocate unbounded vectors from untrusted counts.

**Side list:** Each document `Save` pairs its `Tree` with a `side` `Blob` (kind `1`) whose body is a UTF-8 JSON array of strings (`string[]`) containing the volatile values masked out of `Text` leaves in part/leaf traversal order. Unmasking each `Text` leaf with the side list and joining all leaves yields the original DAW document byte-for-byte.

### 1.6 `Save` Body (Kind `4`)

A `Save` body is UTF-8 JSON (`camelCase` field names). A save represents either a parsed/split DAW document (`xmlHash`, `tree`, and `side` present; `raw` omitted) or an unreadable whole file (`raw` present; `xmlHash`, `tree`, `side` omitted; `unreadable: true`, `meta: null`).

| Field | Type | Required / Omission Rule |
| --- | --- | --- |
| `setId` | `string` | Always present. Stable set ID (`^[A-Za-z0-9]{1,64}$`; generated as 16 lowercase hex chars). |
| `branch` | `string` | Always present. Branch name (`"main"` for the set's primary file). |
| `xmlHash` | `string` | Document saves only (omitted when `None`). 64-char lowercase hex SHA-256 of the decoded document XML. |
| `tree` | `ObjectId` | Document saves only (omitted when `None`). Kind `3` (`Tree`). |
| `side` | `ObjectId` | Document saves only (omitted when `None`). Kind `1` (`Blob`) holding the JSON string array side list. |
| `raw` | `ObjectId` | Raw unreadable saves only (omitted when `None`). Kind `1` (`Blob`) or `2` (`Chunked`) holding raw file bytes. |
| `fileUpdatedAt` | `integer` (`i64`) | Always present. File modification time in milliseconds since Unix epoch, floored (or `+1 ms` past latest save when bumped for a sample-only or re-parsed save). |
| `machine` | `string` | Always present. Recording machine name. |
| `meta` | `SetMeta \| null` | Always present (`null` when unreadable or unparseable). |
| `viewOnly` | `boolean` | Always present. `true` when tree (after blob diff normalization) and tracked sample bytes match the previous save. |
| `unreadable` | `boolean` | Always present. `true` when stored raw or when `Daw::parse` failed. |
| `samples` | `SampleRef[]` | Omitted from stored `Save` JSON when empty (`skip_serializing_if = "Vec::is_empty"`). |

**`SampleRef` JSON shape (`camelCase`):**

```json
{
  "path": "Samples/Imported/kick.wav",
  "kind": "project",
  "relative": "Samples/Imported/kick.wav",
  "object": "<64-hex Blob or Chunked id, or null>",
  "size": 123456
}
```

- `kind`: `"project"` | `"outside"` | `"library"`.
- `relative`: omitted when `None`; present only for `"project"` samples verified to reside inside `<project-root>/Samples/` (symlinks followed, normalized to `/`).
- `object` and `size`: `null` when untracked or unreadable.

**`SetMeta` JSON shape (`camelCase`):**

All 9 base keys always serialize (`null` when absent): `tempo` (`string | null`), `timeSignature` (`string | null`), `rootNote` (`string | null`), `scale` (`string | null`), `tracksCount` (`integer | null`), `scenesCount` (`integer | null`), `dawVersion` (`string | null`), `samplePaths` (`string[] | null`), `structure` (`SetStructure | null`). An optional 10th key, `blobDigests` (`Record<string, string>` sorted by key, mapping raw blob leaf `ObjectId` hex to normalized diff digest hex), is omitted when absent.

Inside `structure`: `tracks` (`StructureTrack[]`: `{ kind: "audio"|"midi"|"return"|"group"|"master"|"other", name, devices: string[], id?, groupId?, color? }`), optional `clips: { audio, midi }`, optional `scenes: integer`, optional `plugins: Record<string, { host, manufacturer? }>` (sorted map), optional `truncated: boolean`.

### 1.7 `Commit` Body (Kind `5`)

A `Commit` body is UTF-8 JSON (`camelCase` field names):

```json
{
  "setId": "5b021f3004dcfce3",
  "branch": "main",
  "save": "<64-hex Save ObjectId>",
  "parent": "<64-hex parent Commit ObjectId or null>",
  "mergeParent": "<64-hex second parent Commit ObjectId; omitted when null>",
  "message": "Bump tempo to 128",
  "author": "alice",
  "kind": "user",
  "at": 1761027189604
}
```

| Field | Type | Notes |
| --- | --- | --- |
| `setId` | `string` | Set ID. |
| `branch` | `string` | Branch the commit was recorded on. |
| `save` | `ObjectId` | Kind `4` (`Save`) object this commit names. |
| `parent` | `ObjectId \| null` | First-parent commit ID (`null` for root commit). Always serialized. |
| `mergeParent` | `ObjectId` | Second parent of a 3-way merge commit. Omitted from stored JSON when `None`. |
| `message` | `string` | Commit message. |
| `author` | `string` | Author name (`DIT_AUTHOR`, else `USER`/`USERNAME`, else `"unknown"`, or `"dit"` for checkpoints). |
| `kind` | `"user" \| "checkpoint"` | Who created the commit. |
| `at` | `integer` (`i64`) | Commit timestamp in milliseconds since Unix epoch. |

---

## 2. Pack Wire Format

Packs carry one or more content-addressed objects over HTTP (`Content-Type: application/octet-stream`) in both directions (`POST .../objects` upload and `POST .../objects/fetch` download).

### 2.1 Record Layout

A pack is a flat concatenation of zero or more records with no file header or trailer:

```text
pack   = record*
record = [id: 32 raw bytes]
      || [kind: u8]
      || [frame_length: u32 little-endian]
      || [frame: frame_length bytes]
```

- Fixed record header size: `HEADER_BYTES = 37` bytes (`32 + 1 + 4`).
- `id`: raw 32-byte SHA-256 `ObjectId`.
- `kind`: `ObjectKind` byte (`1..=5`), duplicating the first byte of the decompressed frame so receivers can classify records before decompressing.
- `frame_length`: byte length of the following Zstandard frame (`u32` little-endian).
- `frame`: the object's stored Zstandard frame unchanged (exactly one complete zstd frame, with no trailing bytes or concatenated frames), which decompresses to `kind_byte || body`.

### 2.2 Limits and Verification Rules

| Constant | Value | Meaning |
| --- | --- | --- |
| `MAX_OBJECT_BYTES` | `67,108,864` (64 MiB) | Maximum compressed frame length AND maximum decompressed payload (`kind_byte || body`) per object. |
| `PACK_TARGET_BYTES` | `33,554,432` (32 MiB) | Client target pack split threshold (a single record larger than 32 MiB still goes alone in one pack if within the hub's upload limit). |

Every receiver (hub on upload, client on fetch) MUST verify each record before persisting it:

1. `frame_length <= MAX_OBJECT_BYTES`.
2. `kind` is in `1..=5`.
3. Exactly `frame_length` bytes are available (no truncation mid-header or mid-frame).
4. `frame` is exactly one complete Zstandard frame whose decompressed size does not exceed `MAX_OBJECT_BYTES` (bounded streaming decode to prevent decompression bombs).
5. The first decompressed byte equals the record header's `kind`.
6. `SHA-256(decompressed_bytes) == id`.

On upload, the server verifies records streamingly and commits them in bounded transactional groups (100 objects per transaction). If a record fails verification or hits a storage cap mid-pack, records in completed groups (or earlier in the failing group for storage caps) remain stored; the failing record and any subsequent records are not stored.

On fetch, clients verify every record in memory before writing any object to `.dit/objects/`, and reject missing requested hashes, duplicate hashes, or unsolicited hashes.

---

## 3. Folder-Remote Layout

The folder remote allows `dit` to push, fetch, pull, clone, and restore against a plain directory — a local drive, NAS share, or cloud-synced folder — with no HTTP server. It is a bare, `dit-core` `Store`-compatible layout designed so Wave 1a's `Remote` trait implementation can target it directly.

### 3.1 Directory Structure

A folder remote is a directory (conventionally named `<Repo Name>.dit/` or any initialized path) with the following layout:

```text
<remote-root>/
  dit-remote.toml                     remote manifest (format version, DAW, metadata)
  lock                                advisory writer lock (empty file)
  sets.toml                           [sets] <set_id> = "<relative main path>"
  objects/
    <xx>/<64-hex>                     content-addressed Store (Section 1.2)
  refs/
    sets/<set_id>/<branch>            "<64-hex commit id>\n"
  logs/
    <set_id>/<branch>                 "<64-hex save id>\n" per line (recording order)
  time/
    <set_id>/<machine_id>/<branch>    JSONL time segments written by <machine_id>
```

### 3.2 File Specifications

- **`dit-remote.toml`**:
  ```toml
  format = 1
  daw = "ableton"          # DAW registry id (e.g. "ableton")
  name = "My Song"         # optional human-readable repo name (defaults to folder stem)
  push_samples = false     # optional boolean (default false); controls whether pushes copy sample leaves
  ```
  Readers MUST refuse an unknown `format` integer.
- **`lock`**: Advisory lock file acquired with `File::try_lock` (polling up to the repo's lock timeout) before any mutating write to `sets.toml`, `refs/`, or `logs/`. Readers never lock because all writes are atomic temp-file-then-rename.
- **`objects/`**: Opened directly via `dit_core::store::Store::open(remote.join("objects"))`. Every object pushed to a folder remote uses the exact same zstd-compressed `kind || body` framing as `.dit/objects/`, so pushing an object is a verified copy (or atomic raw frame placement after hash verification).
- **`sets.toml`**: Identical `[sets]` table to `.dit/sets.toml`:
  ```toml
  [sets]
  5b021f3004dcfce3 = "My Song.als"
  ```
  Paths are `/`-separated, relative to the project root, validated against path traversal and DAW managed subfolders. Set IDs MUST satisfy `check_set_id` (`1..=64` ASCII alphanumeric).
- **`refs/sets/<set_id>/<branch>`**: One line containing the 64-char lowercase hex `Commit` `ObjectId` followed by `\n`. Branch names MUST satisfy `check_branch_name` (Section 4.6). Active branches for a set are discovered by listing `refs/sets/<set_id>/` (ignoring `.tmp-*` files).
- **`logs/<set_id>/<branch>`**: Optional newline-delimited list of 64-char lowercase hex `Save` `ObjectId`s in recording order, enabling uncommitted saves and full save history to sync alongside commits.
- **`time/<set_id>/<machine_id>/<branch>`**: Optional newline-delimited JSON (`{"start":i64,"end":i64,"source":"script"|"log"|"title"|"saves"}`), partitioned by `machine_id` (`16..=64` `[A-Za-z0-9_-]`) so two machines syncing via a shared folder never overwrite each other's time spans.

### 3.3 Folder-Remote Operations and Invariants

1. **Initialization (`init_remote`)**: Creates `objects/`, `refs/sets/`, `logs/`, writes `dit-remote.toml` (`format = 1`) and an empty `sets.toml` atomically under `lock`. Idempotent if `dit-remote.toml` already exists with matching `format` and `daw`.
2. **Object durability before ref movement**: A push MUST copy and flush all required objects (`Commit`, `Save`, `Tree`, `side`, `raw`, leaves, chunks, and — when `push_samples = true` — sample leaves/chunks) into `<remote-root>/objects/` via `Store::batch().finish()` **before** updating `sets.toml`, `logs/`, or `refs/sets/<set_id>/<branch>`.
3. **Fast-forward rule**: Under `lock`, updating `refs/sets/<set_id>/<branch>` from `old_head` to `new_head` MUST verify that either `old_head` is absent, `old_head == new_head`, or `old_head` is an ancestor of `new_head` (walking `parent` and `mergeParent` in `<remote-root>/objects/`). Non-fast-forward updates MUST be rejected without moving the ref.
4. **Branch rename & delete**:
   - Rename (`old -> new`): under `lock`, refuses `"main"` (source or target, case-insensitive) and case-insensitive collisions among existing files in `refs/sets/<set_id>/`; atomically writes `refs/sets/<set_id>/<new>` (and `logs/<set_id>/<new>` if present) and removes the old ref/log files.
   - Delete: under `lock`, refuses `"main"` (case-insensitive) and removes `refs/sets/<set_id>/<branch>` (preserving all objects in `objects/` so history and restores remain valid).
5. **Set rename**: Under `lock`, updates `[sets]` `<set_id>` in `sets.toml` to the new relative path without altering `<set_id>`, refs, logs, or objects.
6. **Fetch / Clone / Restore**: Reads `dit-remote.toml`, `sets.toml`, and `refs/sets/<set_id>/*`; walks commit ancestry (`parent` + `mergeParent`), saves, trees, leaves, and chunks from `<remote-root>/objects/`; verifies every object hash as it copies missing objects into local `.dit/objects/`; and updates `.dit/refs/remotes/<set_id>/<branch>`.
7. **Sync-folder safety**: Because `objects/<xx>/<id>` files are immutable and content-addressed, concurrent writes across synced folders converge cleanly. Mutable state (`sets.toml`, `refs/`, `logs/`) uses atomic temp-file-then-rename; per-machine `time/` files eliminate cross-machine write collisions.

---

## 4. HTTP Hub Protocol

The HTTP hub protocol connects `dit` clients to a remote server over `http://` or `https://`. HTTPS certificates verify against the platform's system trust store.

### 4.1 Protocol Versioning and Headers

#### Protocol Version Negotiation

| Header | Direction | Value | Status |
| --- | --- | --- | --- |
| `X-Dit-Protocol-Version` | Request & Response | `"1"` (positive integer string) | Every generic hub client (`dit-core`, `dit-conformance`) sends `X-Dit-Protocol-Version: 1` on requests. Hubs implementing `/api/dit/v1` MUST echo `X-Dit-Protocol-Version: 1` on every `/api/dit/v1/*` response (including errors) and reject unsupported versions with `426 Upgrade Required` (or `400`) and `code: "unsupported_protocol_version"`. |

- Generic hub routes live under `/api/dit/v1/*`.
- Both `dit-core` and `apps/server` exchange `X-Dit-Protocol-Version: 1`, and hub info/repo endpoints (`GET /api/dit/v1/limits`, `GET /api/dit/v1/repos/:id`, `PATCH /api/dit/v1/repos/:id`) include `"protocolVersion": 1`.

#### Standard Request Headers

| Header | Required | Notes |
| --- | --- | --- |
| `Authorization` | All authenticated endpoints | `Bearer <token>`. Missing, invalid, or revoked tokens answer `401`. |
| `X-Dit-Protocol-Version` | Recommended (`"1"`) | Echoed on every `/api/dit/v1/*` response; unsupported values answer `426` (`code: "unsupported_protocol_version"`). |
| `X-Device-Name` | Recommended | Printable ASCII machine name (typographic punctuation normalized to ASCII). Stored on sessions at sign-in. |
| `X-Machine-Id` | Required by Projammr push routes (`saves`, `commits`, `segments`) | 16–64 chars (`^[A-Za-z0-9_-]{16,64}$`). See Section 4.3. |
| `Content-Type` | Requests with bodies | `application/json` for JSON endpoints; `application/octet-stream` for pack uploads (`POST /api/dit/v1/repos/:id/objects`). |
| `Content-Length` | Required on pack uploads | Missing or chunked (`Transfer-Encoding`) pack uploads are rejected with `411 length_required`. |

**Redirects:** Clients MUST NOT follow `3xx` redirects (replaying requests across origins drops `Authorization: Bearer`). A `3xx` response is treated as a relocation error naming the `Location` header.

**Timeouts (client defaults in `dit-core`):**

- DNS resolve & TCP connect: `10 s` each.
- Body-less requests: `30 s`.
- Uploads (JSON or packs): `max(30 s, 120 s + ceil(bytes / 65_536) * 1 s)`.
- Binary downloads (`objects/fetch`): `min(1800 s, 120 s + ceil(max_bytes / 1_048_576) * 1 s)`.

### 4.2 Endpoint Map (`/api/dit/v1`)

Generic dit hub protocol endpoints are mounted at `/api/dit/v1/*`, while auth (`/api/auth/*`) and Projammr-specific binding/product endpoints remain under `/api/*`:

| Operation | Canonical Path | Scope |
| --- | --- | --- |
| Device grant: request code | `POST /api/auth/device/code` (RFC 8628) | Auth |
| Device grant: poll token | `POST /api/auth/device/token` (RFC 8628) | Auth |
| Session identity | `GET /api/auth/get-session` | Auth |
| Sign out | `POST /api/auth/sign-out` | Auth |
| Hub limits / capabilities | `GET /api/dit/v1/limits` | Generic |
| Get repo + sets + branches | `GET /api/dit/v1/repos/:id` | Generic |
| Update repo settings (`pushSamples`) | `PATCH /api/dit/v1/repos/:id` | Generic |
| Adopt / register set in repo | `POST /api/dit/v1/repos/:id/sets` | Generic (Projammr adds optional `sessionId`/`trackId`) |
| Rename set | `POST /api/dit/v1/repos/:id/sets/:setId/rename` | Generic |
| Negotiate missing objects | `POST /api/dit/v1/repos/:id/objects/missing` | Generic |
| Upload object pack | `POST /api/dit/v1/repos/:id/objects` | Generic |
| Fetch object pack | `POST /api/dit/v1/repos/:id/objects/fetch` | Generic |
| Push saves (metadata) | `POST /api/dit/v1/repos/:id/saves` | Generic |
| Push commits | `POST /api/dit/v1/repos/:id/commits` | Generic |
| Push time segments | `POST /api/dit/v1/repos/:id/segments` | Generic |
| List set commits (for DAG walk) | `GET /api/dit/v1/repos/:id/sets/:setId/commits` | Generic |
| List set branches | `GET /api/dit/v1/repos/:id/sets/:setId/branches` | Generic |
| Rename branch | `PATCH /api/dit/v1/repos/:id/sets/:setId/branches/:branch` | Generic |
| Delete branch | `DELETE /api/dit/v1/repos/:id/sets/:setId/branches/:branch` | Generic |
| Commit lookup (for restore) | `GET /api/dit/v1/commits/:id` | Generic |
| List projects / create repo in project / storage check | `GET /api/me/projects`, `POST /api/projects/:id/repos`, `POST /api/projects/:id/repos/storage-check` | Projammr binding |
| Machine heartbeat & presence | `PUT /api/machines/:id`, `DELETE /api/machines/:id` | Projammr-only |
| Media upload limits, renders, covers, archives, set downloads, deep diffs | `/api/uploads/limits`, `/api/sessions/:id/{renders,diff,deep-diff}`, `/api/commits/:id/{set,archive}`, `/api/repos/:id/archive` | Projammr-only |

### 4.3 Authentication and Machine Identity

#### RFC 8628 Device Authorization Grant

1. **Request code** — `POST /api/auth/device/code` (unauthenticated):
   - Request JSON: `{ "client_id": "dit" }`
   - Response `200`: `{ "device_code": string, "user_code": string, "verification_uri": string, "verification_uri_complete": string, "expires_in": integer, "interval"?: integer }` (default `interval = 5` seconds).
2. **Poll token** — `POST /api/auth/device/token` (unauthenticated):
   - Request JSON: `{ "grant_type": "urn:ietf:params:oauth:grant-type:device_code", "device_code": string, "client_id": "dit" }`
   - Success `200`: `{ "access_token": string, ... }`
   - Pending / error `400`: `{ "error": "authorization_pending" | "slow_down" | "access_denied" | "expired_token" }`. On `"slow_down"`, the client adds 5 seconds to its polling interval for all subsequent polls (RFC 8628 §3.5).
3. **Verify session** — `GET /api/auth/get-session` (Bearer):
   - Response `200`: `{ "user": { "id": string, "name": string, "email": string }, ... }` or JSON `null` (which clients treat as `401` signed out).
4. **Sign out** — `POST /api/auth/sign-out` (Bearer):
   - Request JSON: `{}`
   - Response `200` (a `401` is treated as already signed out).

#### Machine Registration (Projammr Hub)

On Projammr, `POST /api/dit/v1/repos/:id/{saves,commits,segments}` inspects `X-Machine-Id`:

- Missing, malformed, or unknown ID: `409` with `code: "machine_not_registered"`. Clients respond by registering once via `PUT /api/machines/:id` with `{ "name": string, "platform": "macOS"|"Windows"|"Linux", "appVersion": string, "openSessionId": null, "repoIds": [] }` (200) and retrying the request once.
- Machine owned by another user: `403`.
- Machine previously removed by the user: `401` (client treats as signed out / re-generates machine ID on login).
- Machine name collision on the same account during `PUT /api/machines/:id`: `409` with `code: "machine_name_taken"`.

Generic hubs that do not track machines ignore `X-Machine-Id` and never return `machine_not_registered`.

### 4.4 Object Negotiation, Upload, and Fetch

#### Hub Limits — `GET /api/dit/v1/limits`

Returns hub protocol capabilities and pack upload constraints:

```json
{
  "protocolVersion": 1,
  "maxBytes": 134217728,
  "pushSamplesEverywhere": false
}
```

Clients split packs so each pack stays within `min(maxBytes, PACK_TARGET_BYTES)` (or a single record `<= maxBytes`).

#### Negotiate Missing Objects — `POST /api/dit/v1/repos/:id/objects/missing`

Determines which objects the client must upload and claims objects already held by other repos the caller has access to.

- **Request JSON:** `{ "hashes": ["<64-hex>", ...] }` — 1 to `10,000` lowercase 64-char hex hashes.
- **Response `200`:**
  ```json
  {
    "missing": ["<64-hex>", ...],
    "claimed": ["<64-hex>", ...]
  }
  ```
- **Semantics:**
  - Input hashes are deduplicated preserving first-seen order.
  - Hashes already held by repo `:id` appear in neither `missing` nor `claimed`.
  - Hashes held by another repo in a project the authenticated caller is a member of are linked into repo `:id` without upload and returned in `claimed`.
  - Hashes held only by projects the caller is NOT a member of MUST remain in `missing` (preventing cross-tenant existence oracle leaks).
  - Non-members of repo `:id`'s project receive `404`; viewers receive `403`.

#### Upload Object Pack — `POST /api/dit/v1/repos/:id/objects`

- **Headers:** `Content-Type: application/octet-stream`, `Content-Length: <bytes>` (required; no `Transfer-Encoding`).
- **Body:** Binary pack (Section 2). An empty body (`Content-Length: 0`) is a valid empty pack (`{ "stored": 0, "known": 0 }`).
- **Response `200`:**
  ```json
  { "stored": 12, "known": 3 }
  ```
  - `stored`: objects newly persisted to the hub's object store.
  - `known`: objects whose bytes the hub already held (either already in this repo, duplicated in the pack, or linked from another repo).
- **Error responses:**
  - `400`: unknown object kind, truncated header/frame, not a single valid zstd frame, frame kind byte disagrees with header kind, or SHA-256 hash mismatch.
  - `411` (`code: "length_required"`): missing `Content-Length` or `Transfer-Encoding` present on a non-empty body.
  - `413` (`code: "pack_too_large"`): pack exceeds `maxBytes`.
  - `413` (`code: "storage_limit"`): storing or linking an object exceeds a project or user storage quota.
  - `413` (plain): an individual object frame or decompressed payload exceeds `64 MiB`.

#### Fetch Object Pack — `POST /api/dit/v1/repos/:id/objects/fetch`

Readable by any project member (including `viewer`).

- **Request JSON:** `{ "hashes": ["<64-hex>", ...] }` — 1 to `10,000` lowercase 64-char hex hashes.
- **Success `200`:** `Content-Type: application/octet-stream`, streaming pack records (Section 2) — one record per unique requested hash, in the order first requested.
- **Missing objects `409`:** If repo `:id` does not hold EVERY requested hash, the hub MUST NOT stream any object bytes and MUST answer before streaming:
  ```json
  {
    "error": "The repo does not hold 2 of the objects asked for",
    "code": "objects_missing",
    "details": {
      "hashes": ["<missing-1>", "<missing-2>"]
    }
  }
  ```
  `details.hashes` lists every missing hash in the order requested.

### 4.5 Pushing Saves, Commits, Lineage, Samples, and Time Segments

#### Repository & Set Setup

- **Get repo** — `GET /api/dit/v1/repos/:id`: returns repo metadata, `protocolVersion: 1`, `pushSamples` (effective boolean), `pushSamplesForced` (instance lock), and `sets[]`: each `{ ditSetId, sessionId, sessionName, relativePath, currentBranch, branches: [{ name, headCommitHash, saveHash, tip: { commitId, message, committedAt } | null }] }`.
- **Toggle samples** — `PATCH /api/dit/v1/repos/:id` with `{ "pushSamples": boolean }`: returns the updated repo (including `protocolVersion: 1`). Refuses turning off with `409` when `pushSamplesForced` is `true`; viewers get `403`.
- **Create or get repo** (Projammr) — `POST /api/projects/:projectId/repos` with `{ "name": string, "localPath"?: string }`: `201` if created, `200` if a repo with that name already existed in the project.
- **Adopt set** — `POST /api/dit/v1/repos/:id/sets` with `{ "ditSetId": string, "fileName": string, "sessionId"?: number, "trackId"?: number, "localPath"?: string, "localFilepath"?: string, "quiet"?: boolean }`: returns `{ "ditSetId": string, "sessionId": number }` (`201` created, `200` already adopted / linked; `409` if `sessionId` is already held by another repo; `400` if both `sessionId` and `trackId` are supplied).
- **Rename set** — `POST /api/dit/v1/repos/:id/sets/:setId/rename` with `{ "newFileName": string, "localFilepath"?: string }`: returns `{ "sessionId": number, "ditSetId": string, "name": string, "localFilepath": string | null }`.

#### Push Saves (Metadata) — `POST /api/dit/v1/repos/:id/saves`

Records save metadata before or between commits. The first mention of a branch name creates that active branch.

- **Request JSON:**
  ```json
  {
    "ditSetId": "5b021f3004dcfce3",
    "branch": "main",
    "localPath": "/Users/alice/Music/My Song Project",
    "localFilepath": "/Users/alice/Music/My Song Project/My Song.als",
    "saves": [
      {
        "hash": "<64-hex Save ObjectId>",
        "xmlHash": "<64-hex XML SHA-256 or null>",
        "tree": "<64-hex Tree ObjectId or null>",
        "side": "<64-hex side Blob ObjectId or null>",
        "raw": "<64-hex Blob/Chunked ObjectId; omit unless unreadable raw save>",
        "fileUpdatedAt": 1761027189576,
        "machineName": "studio-mac",
        "meta": { "...SetMeta or null..." },
        "viewOnly": false,
        "unreadable": false,
        "samples": []
      }
    ]
  }
  ```
- **Limits:** `1..=1000` saves per request (`dit-core` chunks at `200`). `fileUpdatedAt` accepts epoch milliseconds or ISO-8601 date string.
- **Response `200`:** `{ "saved": integer }`.
- **Idempotency:** Upserts by `(session, hash)` (or upgrades an existing content-less save at the same `fileUpdatedAt`). Once a save's content state is `"stored"`, its content-defining columns (`tree`, `side`, `raw`, `xmlHash`) are preserved on re-push.

#### Push Time Segments — `POST /api/dit/v1/repos/:id/segments`

- **Request JSON:**
  ```json
  {
    "ditSetId": "5b021f3004dcfce3",
    "segments": [
      {
        "branch": "main",
        "machineName": "studio-mac",
        "startedAt": 1761027000000,
        "endedAt": 1761027189000,
        "source": "script"
      }
    ]
  }
  ```
- **Limits:** `1..=500` segments per request; `endedAt >= startedAt`; `source` in `"script" | "log" | "title" | "saves"`.
- **Response `200`:** `{ "recorded": integer }`. Upserts on `(session, branch, machineName, machineId, startedAt)`, taking `greatest(endedAt)` so growing spans are safe to re-push.

#### Push Commits — `POST /api/dit/v1/repos/:id/commits`

Records commits on a branch in oldest-first order, linking each covered save's content objects and advancing the branch head.

- **Request JSON:**
  ```json
  {
    "ditSetId": "5b021f3004dcfce3",
    "branch": "main",
    "commits": [
      {
        "hash": "<64-hex Commit ObjectId>",
        "saveHash": "<64-hex Save ObjectId>",
        "parentHash": "<64-hex parent Commit ObjectId or null>",
        "mergeParentHash": "<64-hex second parent Commit ObjectId; optional/nullable>",
        "message": "Initial commit",
        "kind": "user",
        "committedAt": 1761027189604,
        "machineName": "studio-mac",
        "saves": [
          {
            "hash": "<64-hex Save ObjectId>",
            "objects": ["<64-hex Tree>", "<64-hex side>", "<64-hex leaf>", "..."]
          }
        ],
        "sampleObjects": ["<64-hex sample leaf ObjectId>"],
        "lineageObjects": ["<64-hex Save ObjectId>", "<64-hex Commit ObjectId>"]
      }
    ]
  }
  ```
- **Limits:** `1..=500` commits per request; `1..=2000` saves per commit; `<= 100,000` objects per save entry; `<= 10,000` `sampleObjects`; `<= 2` `lineageObjects`. `saveHash` MUST appear in `saves`.
- **Response:** `201` `{ "inserted": n }` when `n > 0` new commits were inserted; `200` `{ "inserted": 0 }` when every commit in the batch was already recorded (idempotent replay).
- **Validation & error rules:**
  - **Fast-forward:** Each fresh commit's `parentHash` MUST equal the branch's current head (or, for a new branch with no head yet, `null` or an existing commit hash of the same session on another branch — the fork point). Otherwise `409` (`"not a fast-forward"`).
  - **Merge parent:** If `mergeParentHash` is non-null, that commit hash MUST exist in the same session (either already stored or earlier in the same batch). Otherwise `409`.
  - **Covered saves:** Every save hash listed in `saves` MUST already be recorded in the session via `POST /saves` (`409` `"Saves not recorded in this session: ..."`), and MUST include its `tree` + `side` (or `raw` for raw saves) in `save.objects` (`409`).
  - **Held objects:** Every hash listed in `saves[].objects` MUST be held by repo `:id` (`409` `"Objects not held by this repo: ..."`). Clients retry once after re-running `objects/missing` + pack upload if objects were reaped mid-push.
  - **Sample objects:** `sampleObjects` are linked best-effort for those referenced by the commit's own save and currently held by the repo (plus any chunks of `Chunked` sample leaves). Replaying an already-recorded commit links samples uploaded after the commit.
  - **Lineage objects:** If `lineageObjects` is provided (the commit's `Save` object kind `4` and `Commit` object kind `5`), every hash MUST be held by repo `:id` or claimable from another of the caller's projects; otherwise `400` with `code: "lineage_not_held"` and `details: { hashes: [...] }`. Replaying an already-recorded commit also links `lineageObjects`.

#### Standard Client Push Phases (Per Branch)

1. Branch ordering: `"main"` first, then other branches alphabetically, deferring any branch forked from another branch until its fork branch has been pushed.
2. **Saves & segments phase:** `POST /saves` (chunks of 200), then `POST /segments` (chunks of 500).
3. **Commits phase:** Group pending commits into runs capped at 500 commits / 2,000 saves / 100,000 objects. For each run: `POST /objects/missing` -> upload missing via `POST /objects` -> `POST /commits`.
4. **Lineage phase:** For commits not yet past the lineage cursor, negotiate + upload their `Save` (kind `4`) and `Commit` (kind `5`) objects, then replay `POST /commits` with `lineageObjects: [saveHash, commitHash]`.
5. **Sample phase (when `pushSamples` or `pushSamplesForced` is enabled and not skipped):** Negotiate + upload sample leaf/chunk objects, then replay `POST /commits` with `sampleObjects`. A `413 storage_limit` stops the sample phase while keeping all already-pushed commits intact.

### 4.6 Branches

#### Branch Name Rules

Valid branch names (enforced identically in `dit-core` and `apps/server`):

- Length: `1..=64` Unicode scalar values.
- Allowed characters: Unicode letters (`\p{L}`), Unicode digits (`\p{N}`), ASCII space (` `), `-`, `_`, `.`.
- Must not start or end with `.` or space.
- Trimmed stem before the first `.` (case-insensitive) must not be a Windows reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `COM¹`–`COM³`, `LPT1`–`LPT9`, `LPT¹`–`LPT³`).
- `"main"` is reserved and MUST be lowercase `"main"` (`"Main"`, `"MAIN"` are rejected).

#### Branch Endpoints

- **List branches (via repo):** `GET /api/dit/v1/repos/:id` returns active `branches[]` on every adopted set.
- **List branches (via set):** `GET /api/dit/v1/repos/:id/sets/:setId/branches` returns:
  ```json
  [
    {
      "id": 1,
      "name": "main",
      "headCommitHash": "<64-hex or null>",
      "isCurrent": true,
      "lastCommitAt": "2026-10-21T06:13:09.604Z",
      "lastSaveAt": "2026-10-21T06:13:09.576Z",
      "commitCount": 2,
      "saveCount": 3
    }
  ]
  ```
- **Rename branch:** `PATCH /api/dit/v1/repos/:id/sets/:setId/branches/:branch` (path segments percent-encoded per RFC 3986):
  - Request JSON: `{ "name": "<new-name>" }`
  - Response `200`: `{ "id": number, "name": string, "headCommitHash": string | null }`
  - Errors: `400` if source or target is `"main"` (any case) or invalid; `404` if set or active branch not found; `409` if another active branch matches `new-name` case-insensitively.
- **Delete branch:** `DELETE /api/dit/v1/repos/:id/sets/:setId/branches/:branch`:
  - Response `204` (empty body). Soft-deletes the branch (`deletedAt`), preserving commits, saves, and time segments, and recalculates `currentBranch`.
  - Errors: `400` if branch is `"main"` (any case); `404` if set or active branch not found.

### 4.7 Fetch, Clone, Pull, and Restore

#### Commit & History Read Endpoints

- **Single commit record** — `GET /api/dit/v1/commits/:commitId`:
  ```json
  {
    "id": 3,
    "hash": "<64-hex Commit ObjectId>",
    "parentHash": "<64-hex or null>",
    "mergeParentHash": "<64-hex or null>",
    "saveHash": "<64-hex Save ObjectId or null>",
    "message": "Bump tempo to 128",
    "kind": "user",
    "committedAt": "2026-10-21T06:13:09.604Z",
    "branch": "main",
    "ditSetId": "5b021f3004dcfce3",
    "repoId": 1,
    "repoName": "My Song Project",
    "projectId": 42,
    "sessionId": 1,
    "sessionName": "My Song"
  }
  ```
- **Set commit history** — `GET /api/dit/v1/repos/:id/sets/:setId/commits?limit=500&branch=<opt>&before=<opt commitId>`:
  - Returns array of commits newest first (max `limit = 500`), each carrying `id`, `hash`, `parentHash`, `mergeParentHash`, `saveHash`, `branch`, `message`, `kind`, `committedAt`, `authorName`, `machineName`, `samplesReferenced`, `samplesHeld`, `timeInSet`, and `saves[]`.

#### Layered Object Fetch & Restore Flow

When restoring a commit or fetching/cloning a repo:

1. **Discover tips & ancestry:**
   - `clone` / `fetch` / `pull` reads `GET /api/dit/v1/repos/:id` for branch tips (`headCommitHash`, `saveHash`).
   - `restore` reads `GET /api/dit/v1/commits/:commitId` to learn `repoId`, `sessionId`, `ditSetId`, `branch`, `hash`, and `saveHash`.
   - For any tip commit not yet in `.dit/objects/`, the client paginates `GET /api/dit/v1/repos/:id/sets/:setId/commits?limit=500` (with `before=<lastId>`) to learn the full ancestor DAG (`parentHash` and `mergeParentHash`) back to commits already held locally (rejecting cycles).
2. **Fetch objects in minimal layered rounds** via `POST /api/dit/v1/repos/:id/objects/fetch` (chunks of at most 10,000 hashes, skipping locally held IDs):
   - Round 1: All missing `Commit` (kind `5`) and `Save` (kind `4`) objects in the ancestor chain. (If ancestry extends past the commit listing, additional rounds follow `commit.parent`/`commit.mergeParent`.)
   - Round 2: For saves to materialize, their `tree` (`Tree`, kind `3`) + `side` (`Blob`, kind `1`), or `raw` (`Blob`/`Chunked`).
   - Round 3: All leaf IDs referenced by those `Tree` objects.
   - Round 4: All chunk `Blob` IDs referenced by any `Chunked` leaf.
   - Optional best-effort sample fetch (for `clone`/`pull`): fetches `sample.object` leaves and chunks; tolerates `409 objects_missing` by retrying with only held hashes.
3. **Verify & persist atomically:** Every fetched record is decompressed and hash-verified in memory before `Store::batch().finish()` writes any file to `.dit/objects/`.
4. **Materialize:**
   - `fetch` updates `.dit/refs/remotes/<setId>/<branch>` without touching working files.
   - `pull` fast-forwards clean, closed working files in place and writes non-destructive `<stem> @hub-<YYYY-MM-DD>.<ext>` siblings whenever a branch has local edits, diverged, is open in the DAW, or an untracked file is in the way.
   - `restore` checks out the commit as a new branch (`<name>` or `restore-<7 hex>`, auto-suffixed `-2`, `-3`, … on conflict) without overwriting existing files.

### 4.8 Error Envelope and Status Semantics

Every non-2xx JSON response uses the shared error envelope:

```json
{
  "error": "Human-readable explanation",
  "code": "optional_machine_readable_code",
  "details": {},
  "requestId": "optional-correlation-id"
}
```

| HTTP Status | Meaning & Notable `code` Values |
| --- | --- |
| `400 Bad Request` | Schema/param validation failure (`code: "invalid_request"`, `details.issues`), malformed/corrupt pack record, `lineage_not_held` (`details.hashes`), protected `"main"` branch mutation, invalid branch name, or unsupported protocol version. |
| `401 Unauthorized` | Missing, expired, or revoked Bearer token, or removed machine. Client treats as signed out. |
| `403 Forbidden` | Authenticated caller lacks required role (e.g. `viewer` attempting a write, or another user's machine ID). |
| `404 Not Found` | Resource does not exist or belongs to a project the caller is not a member of (no existence disclosure). |
| `409 Conflict` | State conflict: `objects_missing` (`details.hashes`), `machine_not_registered`, `machine_name_taken`, non-fast-forward push (`"not a fast-forward"`), missing covered saves/objects (`"Objects not held by this repo: ..."`), branch name collision, locked `pushSamplesForced`, or already-adopted session. |
| `411 Length Required` | `code: "length_required"` — pack upload missing `Content-Length` or using `Transfer-Encoding`. |
| `413 Payload Too Large` | `code: "pack_too_large"` (over instance upload limit), `code: "storage_limit"` (project/user storage cap), or single object > 64 MiB. |
| `426 Upgrade Required` | Client `X-Dit-Protocol-Version` is unsupported by this hub (`code: "unsupported_protocol_version"`). |
| `429 Too Many Requests` | Rate limit exceeded; carries `Retry-After` (seconds). Clients back off and retry. |
| `5xx Server Error` | Transient hub failure; clients retry with exponential backoff. |

---

## 5. Local IPC Protocol (`dit-ipc`)

`dit-ipc` is the local channel between the `dit` CLI (or external local clients such as DAW extensions) and the running desktop app / `ditd` daemon. While the daemon runs, it owns the system keyring, watches repos, and executes CLI commands on behalf of callers so no auth tokens ever cross IPC.

### 5.1 Transport and Addressing

- **Default socket path (`dit_ipc::default_path()`):**
  - If `DIT_CONFIG_DIR` is set and non-empty: `<DIT_CONFIG_DIR>/dit.sock`.
  - Otherwise `<config_dir>/dit/dit.sock` (`~/Library/Application Support/dit/dit.sock` on macOS, `%APPDATA%\dit\dit.sock` on Windows, `$XDG_CONFIG_HOME/dit/dit.sock` or `~/.config/dit/dit.sock` on Linux).
- **Single-instance lock:** Before binding, the server acquires an advisory lock on `<socket-path>.lock` (`dit.sock.lock`) via `File::try_lock` and holds it until shutdown completes (dropping the listener before the lock). If the lock is already held, a second desktop launch connects as a client, sends `show-panel`, and exits.
- **Unix transport (`transport_unix.rs`):**
  - Unix domain stream socket (`AF_UNIX`, `SOCK_STREAM`).
  - Created inside a `0700` staging directory, chmodded `0600`, and atomically renamed to `<socket-path>` so no other local user can connect.
  - Clients treat `NotFound`, `ConnectionRefused` (stale socket), and `InvalidInput` (path exceeding OS `sun_path` limit, e.g., 103 bytes on macOS) as "no server listening" (`Ok(None)`).
- **Windows transport (`transport_windows.rs`):**
  - Named pipe at `\\.\pipe\dit-<32-lowercase-hex>`, where the 32 hex chars are the first 16 bytes of `SHA-256(normalized_socket_path)` (canonicalized parent + filename, `\\?\` stripped, `/` replaced with `\`, lowercased).
  - Byte stream mode (`PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS`), `PIPE_UNLIMITED_INSTANCES`, `64 KiB` kernel buffers, `FILE_FLAG_OVERLAPPED`, protected DACL granting full access only to the current user SID and Local System (`SY`).
  - Clients retry `ERROR_PIPE_BUSY` via `WaitNamedPipeW` up to `1,000 ms`, and treat `ERROR_FILE_NOT_FOUND` as "no server listening" (`Ok(None)`).

### 5.2 Framing and Limits

- **Wire format:** Newline-delimited UTF-8 JSON (`\n`-terminated, one JSON object per line).
- **Maximum request line (`MAX_REQUEST_BYTES`):** `1 MiB` (`1,048,576` bytes).
- **Maximum response line (`MAX_ANSWER_BYTES`):** `256 MiB` (`268,435,456` bytes, as a command's full `stdout` travels in one `done` frame).
- **Protocol version:** `VERSION = 1` (`"v": 1`).
- **Concurrency:** One connection processes requests sequentially in order; the server handles each accepted client connection on its own thread.

### 5.3 Client-to-Server Requests

Every request carries `"v": 1` and a client-chosen monotonic `"id": u64`.

#### Execute CLI Command (`Run`)

```json
{
  "v": 1,
  "id": 1,
  "cwd": "/Users/alice/Music/My Song Project",
  "env": {
    "DIT_AUTHOR": "alice",
    "USER": "alice",
    "DIT_MACHINE": "studio-mac"
  },
  "argv": ["status", "--json"]
}
```

- `cwd`: requester's working directory.
- `env`: optional keys `DIT_AUTHOR`, `USER` (falls back to `USERNAME` on Windows), `DIT_MACHINE` (omitted when unset or empty).
- `argv`: arguments after the program name (`dit`), including `--json`.

#### Control Operations (`Op`)

```json
{"v": 1, "id": 2, "op": "ping"}
{"v": 1, "id": 3, "op": "show-panel"}
```

- `"ping"`: liveness and protocol-version check.
- `"show-panel"`: asks the running desktop app to bring its UI panel to focus.

### 5.4 Server-to-Client Frames

Every frame echoes the request's `"id"`:

1. **Streaming stderr (`Stderr`)** — zero or more frames emitted while a `Run` command executes:
   ```json
   {"id": 1, "stream": "stderr", "text": "Uploading pack...\n"}
   ```
   - Partial UTF-8 sequences split across writes are buffered until complete; any remaining incomplete bytes flush at command completion.
   - Calling `flush()` with no pending bytes sends an empty frame (`"text": ""`) as a peer-liveness probe so long-running commands detect a disconnected (`Ctrl-C`'d) client promptly.
2. **Command completion (`Done`)** — terminal frame for `Run`:
   ```json
   {
     "id": 1,
     "done": {
       "stdout": "{\"sets\":[]}\n",
       "code": 0,
       "refusal": null
     }
   }
   ```
   - `stdout`: complete standard output produced by the command.
   - `code`: process exit code (`0` on success, non-zero on error/refusal).
   - `refusal`: optional final error line to print to stderr after `stdout` (`string | null`).
3. **Operation acknowledgement (`Ok`)** — terminal frame for `Op`:
   ```json
   {"id": 2, "ok": true}
   ```
4. **Protocol/parse refusal (`Error`)** — terminal frame when a request was not run:
   ```json
   {"id": 1, "error": "The dit app speaks protocol 1; this dit speaks 2. Update the older one, or quit the app to run dit without it."}
   ```
   - Returned on version mismatch (connection stays open) or malformed/oversized request line (uses `id: 0` if unreadable; connection closes on framing error).

### 5.5 Timeouts and Error Handling

- **Control ops (`ping`, `show-panel`):** Bounded by `OP_TIMEOUT = 3 s` (configurable via `Client::with_op_timeout`). Timeout returns `IpcError::Io` with `ErrorKind::TimedOut`; after a timeout the client drops the connection.
- **Commands (`run`):** Unbounded timeout; waits until `Done` or `Error` arrives or the server closes the connection (`IpcError::Closed`).
- **Fallback rule:** A CLI client runs locally ONLY when `Client::connect` returns `Ok(None)` (nothing listening). A `Refused`, `Closed`, or `Protocol` error MUST fail the command rather than silently falling back to a local run, preventing two processes from racing on repos or the system keyring.
