# Browser-Based File Transfer and Management

*   **Author:** agnan
*   **Status:** Proposed
*   **Date:** 2026-12-19

--------------------------------------------------------------------------------

## Overview

Weftdesk gives users access to a Linux desktop from any browser on their private Tailscale network without installing a client app. This design adds browser-based, bidirectional file transfer and folder management over Weftdesk's existing Tailscale HTTPS server, allowing users on desktop or mobile devices to browse and search `$HOME`, download and upload multi-GB files with resume support, and manage folders directly from the browser.

## The Problem

During a remote desktop session—especially from a phone or a borrowed laptop—users frequently need to move files between the viewing device and the Linux host. Existing Tailscale-adjacent tools break Weftdesk's zero-install, browser-only workflow:

*   **Tailscale Taildrop** is push-only: a user cannot browse or pull a file from the Linux host without opening a remote terminal and running `tailscale file cp`. Receiving files on Linux also requires manually running `sudo tailscale file get` (or maintaining a custom root daemon), and Taildrop does not work on tagged nodes.
*   **SFTP / SSH** requires installing a separate client app and managing SSH keys or passwords on every viewing device.
*   **Syncthing** requires running and pairing a separate background synchronization daemon designed for continuous folder mirroring rather than ad-hoc transfers.

The proposed solution embeds a `/files` web interface and streaming HTTP file API inside the existing Weftdesk binary, reusing its Tailscale and Argon2id password authentication while staying independent of the WebRTC video session.

## Goals

*   **Zero-install bidirectional transfer:** Users can upload files to and download files from the Linux host using any desktop or mobile browser on their tailnet.
*   **Multi-GB reliability:** Downloads support native browser resume (`Range` / `If-Range` / strong `ETag`). Uploads use resumable chunked transfers so a dropped mobile or Wi-Fi connection resumes from the last committed byte instead of restarting from zero.
*   **Full `$HOME` browsing and bounded search:** Users can navigate `$HOME` and search for files by name without saturating disk I/O or stalling active WebRTC desktop sessions.
*   **Basic folder management:** Users can create, rename, and delete folders, with server-enforced explicit confirmation required before deleting non-empty folders.
*   **Strict safety boundaries:** All API routes enforce Weftdesk's existing Tailscale and password authentication, block path traversal, symlink escapes, and non-regular files (FIFOs/sockets), and deny access to sensitive paths (`~/.config/weftdesk/`, `~/.cache/weftdesk/`, `~/.ssh/`, `~/.gnupg/`) and destructive operations on their ancestor directories.

## Non-Goals

*   **Folder ZIP/archive streaming:** On-the-fly archiving for multi-file or folder downloads is deferred to a later phase.
*   **In-browser file preview or editing:** Files are download-only to avoid XSS and MIME-sniffing risks in the Weftdesk origin.
*   **Continuous background sync:** This is an ad-hoc transfer tool, not a replacement for Syncthing or cloud drive mirroring.
*   **External upload protocol frameworks:** Do not pull in a full `tus` server crate; use a 4-endpoint offset-based chunk protocol.

## Open Questions

*   None. Sensitive-path blocking, explicit confirmation for non-empty folder deletion, and default search exclusions are all resolved below.

## Critical User Journeys (CUJs)

### CUJ 1: Pull a multi-GB file from the Linux host to a phone or laptop

*   **Given:** The user is authenticated to Weftdesk in a browser on their tailnet and a 4 GB video file exists in `~/Videos/`.
*   **When:** The user opens `/files`, navigates to `Videos` (or searches for the filename), and taps the file.
*   **Then:** The browser's native download manager streams the file with `Content-Disposition: attachment`. If the connection drops midway, resuming in the browser sends an HTTP `Range` request and completes the download without restarting from byte 0.

### CUJ 2: Upload a multi-GB file across an unstable mobile connection

*   **Given:** The user is on `/files` in a mobile browser and selects a 2 GB archive to upload into `~/Downloads/`.
*   **When:** The connection drops at 60% completion (or the mobile tab is suspended) and the user reconnects.
*   **Then:** The client queries the server for the last committed byte offset, resumes uploading remaining 4 MiB chunks from that offset, and upon completion the server atomically moves the completed file into `~/Downloads/`.

### CUJ 3: Organize folders safely from the browser

*   **Given:** The user is browsing `~/Projects/` on `/files`.
*   **When:** The user creates a new folder, renames it, and later attempts to delete a non-empty folder.
*   **Then:** Folder creation and rename succeed; attempting to delete a non-empty folder returns `409 Conflict` (`directory_not_empty`) until the user explicitly confirms recursive deletion, and attempts to access or delete `~/.config/weftdesk/`, `~/.cache/weftdesk/`, `~/.ssh/`, `~/.gnupg/`, their ancestors (`~/.config`, `~/.cache`), or `$HOME` itself are rejected.

## Technical Plan (Architecture)

### High-Level Architecture

File transfer and folder management are implemented as a self-contained Rust module (`src/files.rs`) mounted onto Weftdesk's existing `axum` HTTP/1.1 router behind `tailscale serve`, paired with a standalone vanilla HTML/JS/CSS page (`web/files.html`) embedded via `include_str!`. File routes are independent of `AppState::session` (the single-viewer WebRTC handle), so transfers do not interrupt or require an active remote desktop session.

```text
Browser (/files)
  │
  │ HTTPS over Tailscale WireGuard (tailscale serve -> 127.0.0.1:7443)
  ▼
axum Router (src/main.rs)
  ├── Static UI: GET /files -> web/files.html (verify_tailscale_user + no-store, matching /hosts)
  ├── Metadata & Ops (64 KiB body limit, auth + same-origin on mutations)
  │     ├── GET    /api/files/list?path=...
  │     ├── GET    /api/files/search?path=...&q=...&include_hidden=...
  │     ├── POST   /api/files/mkdir
  │     ├── POST   /api/files/rename
  │     ├── POST   /api/files/delete
  │     ├── POST   /api/files/uploads            (init upload session)
  │     ├── GET    /api/files/uploads/{id}       (query committed offset)
  │     └── DELETE /api/files/uploads/{id}       (cancel & remove staging)
  ├── Streaming Download (auth only; Range / If-Range / strong ETag)
  │     └── GET/HEAD /api/files/download?path=...
  └── Upload Chunk Sub-Router (per-route 8 MiB body limit, auth + same-origin)
        └── PATCH /api/files/uploads/{id}        (append chunk at Upload-Offset)
              │
              ▼
        ~/.cache/weftdesk/uploads/{id}.part + {id}.json (write-once)
              │  (atomic rename on final byte; EXDEV copy+rename fallback)
              ▼
        Target path inside $HOME
```

### Path Resolution & Security Boundary

Every API request passes a relative path (relative to `$HOME`, where `""` or `"/"` means `$HOME`). A central resolver in `src/files.rs` enforces all filesystem invariants before any I/O:

1.  **Component validation:** Reject NUL bytes, leading/embedded `..`, Windows-style backslashes, or non-normal components.
2.  **Canonicalization:**
    *   For read/list targets (`list`, `search`, `download`): canonicalize the target and verify `canonical.starts_with(&home_root)`.
    *   For non-existent targets (`mkdir`, `rename` destination, upload destination) and symlink-preserving mutations (`delete`, `rename` source): canonicalize the *parent* directory, verify `parent.starts_with(&home_root)`, and validate the leaf filename as a single `Component::Normal` segment. Inspect `delete` and `rename` source with `symlink_metadata` so symlinks themselves are deleted or renamed rather than their targets.
3.  **Sensitive-path denylist:** Build the denylist from `auth::config_path` parent directory (respecting `XDG_CONFIG_HOME` when under `$HOME`, defaulting to `~/.config/weftdesk`), `~/.cache/weftdesk`, `~/.ssh`, and `~/.gnupg`. Reject any resolved path equal to or inside a denied path. Also reject `delete` or `rename` on `$HOME` itself or on any ancestor of a denied path (such as `~/.config` or `~/.cache`).
4.  **Regular-file enforcement:** Downloads check `metadata.file_type().is_file()` (after rejecting symlinks escaping `$HOME`) so FIFOs, Unix sockets, and device nodes are never opened.
5.  **Auth & CSRF:**
    *   `GET /files` enforces `verify_tailscale_user` and `Cache-Control: no-store` (matching `serve_hosts_ui` in `src/main.rs`). When password auth is enabled and unauthenticated, `/api/files/*` returns `401 Unauthorized` and `web/files.html` redirects to `/?next=/files`.
    *   Every `/api/files/*` route calls `verify_tailscale_user` and `auth.is_authenticated` (same as `/offer`).
    *   All mutating routes (`POST`, `PATCH`, `DELETE`) call `verify_same_origin` (`Sec-Fetch-Site: same-origin`).
    *   `GET`/`HEAD /api/files/download` intentionally omits `verify_same_origin` so native browser Download Manager resumes (`Sec-Fetch-Site: none`) succeed, and instead sends `Content-Disposition: attachment` (with sanitized `filename` and RFC 5987 `filename*=UTF-8''...`), `X-Content-Type-Options: nosniff`, and `Content-Security-Policy: sandbox`.

### Streaming Downloads (Multi-GB + Resume)

*   Opens the target via `tokio::fs::File` and streams chunks (64 KiB buffer) through `ReaderStream` into `axum::body::Body::from_stream`—constant memory regardless of file size.
*   Computes a strong `ETag` (`"<inode>-<size>-<mtime_nanos>"`) and advertises `Accept-Ranges: bytes`.
*   Parses single-range `Range: bytes=start-end` (including open-ended `bytes=N-` and suffix `bytes=-N`) and `If-Range`:
    *   Multi-range headers (`bytes=0-10, 20-30`) are ignored and served as `200 OK` with the full file.
    *   Zero-byte files return `200 OK` with `Content-Length: 0` (or `416` if a `Range` header is sent).
    *   If `If-Range` matches the current strong `ETag` (or is absent), seeks to `start`, wraps the file with `AsyncReadExt::take(len)`, and returns `206 Partial Content` with `Content-Range: bytes start-end/total`.
    *   If `If-Range` does not match, returns `200 OK` with the full file so modified files are never silently stitched into corrupted hybrids.
    *   Returns `416 Range Not Satisfiable` with `Content-Range: bytes */total` on invalid or out-of-bounds ranges.

### Resumable Chunked Uploads (Multi-GB + Mobile Resilience)

*   **Staging directory:** `~/.cache/weftdesk/uploads/` (created with mode `0700` on first use). In standard single-mount `$HOME` setups, this sits on the same filesystem as target directories for atomic `rename()`. If `rename()` fails with `EXDEV` (cross-mount subdirectory such as a separate drive at `~/Videos`), finalization falls back to streaming-copying into a hidden temp file inside `dest_dir`, renaming atomically, and removing the staging file.
*   **Filesystem-as-State (write-once metadata):** Each upload creates `<id>.part` and a write-once `<id>.json` (`{ dest_dir, filename, total_size }`), where `{id}` is a 32-character lowercase hex string generated via `getrandom`. Committed progress (`received_bytes`) is always derived from `<id>.part`'s on-disk length (`metadata().len()`), and staleness is derived from `.part` mtime—eliminating per-chunk JSON rewrites and crash desynchronization.
*   **Concurrency & Disk Limits:**
    *   An in-memory `Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>` serializes `PATCH` and `DELETE` per upload ID so concurrent mobile retries cannot interleave writes.
    *   Cap active staged uploads at 16 concurrent sessions. Rather than a TOCTOU-prone `statvfs` pre-flight check (which requires `unsafe` or extra crates), rely on OS `ENOSPC` errors during writes and return `507 Insufficient Storage`.
*   **Protocol:**
    1.  `POST /api/files/uploads` validates `dest_dir` and `filename` against the central path resolver. If `total_size == 0`, creates the empty file directly (auto-renaming on collision) and returns `201 Created` with `{ completed: true, final_path }`. Otherwise creates `<id>.part` + `<id>.json` and returns `201 Created` with `{ id, chunk_size: 4_194_304, completed: false }`.
    2.  `PATCH /api/files/uploads/{id}` validates `{id}` as 32-char lowercase hex, acquires the per-ID lock, verifies `Upload-Offset == part_len` (returning `409 Conflict` with `{ received_bytes: part_len }` on mismatch) and `part_len + chunk.len() <= total_size` (returning `400 Bad Request` on overflow), seeks/truncates `.part` to `Upload-Offset`, and writes the chunk.
    3.  When `new_len == total_size`, re-runs the central path resolver on `dest_dir`, resolves filename collisions by auto-renaming (`name (1).ext`), moves `<id>.part` to the destination, removes `<id>.json`, and returns `200 OK` with `{ received_bytes, completed: true, final_path }`. Intermediate chunks return `200 OK` with `{ received_bytes, completed: false }`.
    4.  `GET /api/files/uploads/{id}` returns `{ id, received_bytes, total_size }` so a client reconnecting after a dropped mobile connection or tab reload (matching `(name, size, lastModified)` in `localStorage`) resumes from the exact committed byte.
    5.  `DELETE /api/files/uploads/{id}` acquires the per-ID lock, removes `<id>.part` and `<id>.json`, and returns `204 No Content`.
*   **Cleanup:** Sweep staging pairs whose `.part` mtime is older than 24 hours on startup and lazily inside `init_upload` (no permanent background timer task).

### Bounded `$HOME` Search

*   `GET /api/files/search?path=...&q=...&include_hidden=false` performs a case-insensitive substring breadth-first walk starting from `path` (default `$HOME`) inside `tokio::task::spawn_blocking`, gated by a `tokio::sync::Semaphore` (2 permits) so overlapping searches cannot saturate disk I/O:
    *   Maximum returned matches: `200`
    *   Maximum visited entries: `20_000`
    *   Maximum wall-clock runtime: `3 seconds`
*   Skips sensitive directories, never follows symlinks during traversal (prevents symlink loops), and skips `.git`, `node_modules`, `.cache`, and `target` by default unless `include_hidden=true`.
*   Returns `{ matches: [{ path, name, kind, size, mtime_ms }], truncated: bool }` so the UI indicates when a cap was hit.

### Folder Management

*   `POST /api/files/mkdir` (`{ path }`) creates a single directory (`tokio::fs::create_dir`) and returns `204 No Content`.
*   `POST /api/files/rename` (`{ from, to }`) validates both paths (preserving symlinks on `from`), rejects overwriting an existing target (`409 Conflict`), executes `tokio::fs::rename`, and returns `204 No Content`.
*   `POST /api/files/delete` (`{ path, recursive }`, defaulting `recursive: false`) rejects `$HOME`, denied paths, and ancestors of denied paths. Removes files, symlinks, or empty directories directly (`204 No Content`). For non-empty directories with `recursive: false`, returns `409 Conflict` with `{ error: "directory_not_empty" }`; when `recursive: true`, removes the directory tree (`tokio::fs::remove_dir_all`) and returns `204 No Content`.

### Frontend (`/files`)

*   Single embedded `web/files.html` matching the existing styling of `web/hosts.html`, with a link added to the menu in `web/index.html` and header in `web/hosts.html`.
*   Provides breadcrumb navigation, quick jumps (`Home`, `Downloads`, `Desktop`), debounced search bar with "Include hidden/build dirs" toggle, drag-and-drop + file-picker upload queue with per-file progress/pause/resume/cancel, and folder actions (`New Folder`, `Rename`, `Delete` with explicit confirmation modal for non-empty folders).

## Alternatives Considered

### Alternative A: Tailscale Taildrop

*   **Pros:** Zero code to maintain in Weftdesk; native Android/iOS share sheet integration; direct peer-to-peer WireGuard transport.
*   **Cons:** Strictly push-only (cannot browse or pull files from a Linux host without running `tailscale file cp` on the host); receiving on Linux requires manually running `sudo tailscale file get` (or a custom root daemon); blocked on tagged nodes and shared devices.
*   **Reason for Rejection:** Rejected by author: does not support pulling files from Linux hosts or receiving files on Linux without manual CLI commands, and fails on tagged nodes.

### Alternative B: SFTP / SSH

*   **Pros:** Mature, fast, supports browsing, resume, and folder operations out of the box.
*   **Cons:** Requires installing a separate SFTP client app and managing SSH keys or passwords on every phone or borrowed laptop.
*   **Reason for Rejection:** Rejected by author: breaks Weftdesk's zero-install, browser-only model.

### Alternative C: Syncthing

*   **Pros:** Resumable, encrypted, cross-platform multi-GB file transfer.
*   **Cons:** Requires running and pairing a separate background synchronization daemon designed for continuous folder mirroring rather than ad-hoc transfers.
*   **Reason for Rejection:** Rejected by author: requires running and pairing a persistent background daemon for ad-hoc transfers during a remote desktop session.

### Alternative D: WebRTC DataChannel (`str0m`)

*   **Pros:** Reuses the existing peer connection without adding HTTP endpoints.
*   **Cons:** Requires custom SCTP chunking and backpressure logic, competes with video/input bandwidth, breaks if the WebRTC session is not active, and cannot use the browser's native download manager or HTTP `Range` resume.
*   **Reason for Rejection:** Rejected: HTTP over existing `tailscale serve` provides native browser downloads, `Range` resume, and zero WebRTC contention with simpler code.

--------------------------------------------------------------------------------

## Non-Functional Requirements

*   **Security & Privacy:**
    *   All `/api/files/*` routes require `Tailscale-User-Login == WEFTDESK_ALLOW_USER` and a valid Argon2id password session cookie (when password auth is enabled).
    *   Mutating routes (`POST`, `PATCH`, `DELETE`) require `Sec-Fetch-Site: same-origin`.
    *   Downloads send `Content-Disposition: attachment` (with sanitized `filename` + RFC 5987 `filename*=UTF-8''...`), `X-Content-Type-Options: nosniff`, and `Content-Security-Policy: sandbox` to prevent stored XSS in the Weftdesk origin.
    *   Paths under `auth::config_path` parent (`~/.config/weftdesk/`), `~/.cache/weftdesk/`, `~/.ssh/`, and `~/.gnupg/` are unconditionally denied; `$HOME` root and ancestors of denied paths cannot be deleted or renamed.
    *   `#![forbid(unsafe_code)]` remains enforced across the entire crate.
*   **Performance & Latency:**
    *   Constant memory footprint (~64 KiB read buffer per download, 4 MiB chunk ceiling per upload) so multi-GB transfers do not OOM low-RAM hosts like a Raspberry Pi.
    *   Search caps (200 results, 20,000 visited entries, 3s timeout, 2-permit concurrency semaphore, default build/VCS exclusions) prevent disk I/O starvation of WebRTC video encoding.
*   **Rollout & Rollback:**
    *   Additive routes only (`/files`, `/api/files/*`); no breaking changes to `/`, `/hosts`, `/offer`, or `/auth/*`.
    *   Rollback is a standard binary downgrade; any orphaned files in `~/.cache/weftdesk/uploads/` can be deleted without affecting user data.

## Future Improvements

*   **Folder ZIP streaming:** Stream-zip a directory on the fly for single-click folder downloads.
*   **Android PWA Share Target:** Add `share_target` to `web/manifest.webmanifest` so Android's system Share sheet can upload directly into Weftdesk.
*   **Clipboard image upload:** Paste an image from the browser clipboard directly into the current remote directory.

--------------------------------------------------------------------------------

## Detailed Implementation Plan

### API Wire Contracts

All error responses use JSON `{ "error": "<code>" }` with the following status mapping:

*   `400 Bad Request`: invalid path syntax (`..`, NUL, backslash), empty search `q`, invalid `{id}` hex, chunk overflow (`offset + len > total_size`), or non-regular file on download.
*   `401 Unauthorized`: missing or invalid password session cookie.
*   `403 Forbidden`: Tailscale user mismatch, missing `Sec-Fetch-Site: same-origin` on mutation, denied sensitive path, or deleting/renaming `$HOME` / denied-path ancestor.
*   `404 Not Found`: path or upload `{id}` does not exist.
*   `409 Conflict`: `Upload-Offset` mismatch (`{ "error": "offset_mismatch", "received_bytes": N }`), non-empty directory delete without `recursive: true` (`{ "error": "directory_not_empty" }`), or `rename` target already exists (`{ "error": "already_exists" }`).
*   `416 Range Not Satisfiable`: invalid or out-of-bounds `Range` header (`Content-Range: bytes */total`).
*   `429 Too Many Requests`: active staged upload session cap (16) exceeded.
*   `507 Insufficient Storage`: OS returned `ENOSPC` during upload write or `EXDEV` copy fallback.

| Method & Path | Request | Success Response |
| :--- | :--- | :--- |
| `GET /api/files/list?path=...` | `path` optional (default `""` = `$HOME`) | `200` `{ path, entries: [{ name, kind: "file"\|"dir"\|"other", size, mtime_ms, is_symlink }] }` |
| `GET /api/files/search?path=...&q=...&include_hidden=false` | `q` required non-empty substring | `200` `{ matches: [{ path, name, kind, size, mtime_ms }], truncated }` |
| `GET` / `HEAD /api/files/download?path=...` | Optional `Range`, `If-Range` | `200` or `206` binary stream + `ETag`, `Accept-Ranges`, `Content-Disposition`, `CSP: sandbox` |
| `POST /api/files/uploads` | `{ dest_dir, filename, total_size }` | `201` `{ id, chunk_size: 4194304, completed: false }` (or `{ completed: true, final_path }` if `total_size == 0`) |
| `GET /api/files/uploads/{id}` | `{id}` 32-char lowercase hex | `200` `{ id, received_bytes, total_size }` |
| `PATCH /api/files/uploads/{id}` | Header `Upload-Offset: N`, raw binary body (`application/octet-stream`, max 4 MiB) | `200` `{ received_bytes, completed: false }` or `{ received_bytes, completed: true, final_path }` |
| `DELETE /api/files/uploads/{id}` | `{id}` 32-char lowercase hex | `204 No Content` |
| `POST /api/files/mkdir` | `{ path }` | `204 No Content` |
| `POST /api/files/rename` | `{ from, to }` | `204 No Content` |
| `POST /api/files/delete` | `{ path, recursive?: false }` | `204 No Content` |

### Target Files to Create/Modify

#### 1. `Cargo.toml` (Modify)

*   **Type / Scope**: Build & Dependency Configuration
*   **Proposed Changes**:
    *   Enable `query` and `json` features on `axum` (alongside existing `http1`, `tokio`) for typed query-parameter and JSON payload extraction on `/api/files/*`.
    *   Enable `fs` and `io-util` features on `tokio` for async file I/O, seeking, and `AsyncReadExt::take`.
    *   Add `tokio-util` (with `io` feature) for `ReaderStream` to stream `tokio::fs::File` into `axum::body::Body::from_stream` without buffering multi-GB files in memory.
    *   Keep `clippy::pedantic = "warn"` and `#![forbid(unsafe_code)]` intact; no `tus` or web-framework crates added.

#### 2. `src/files.rs` (Create)

*   **Type / Scope**: Rust Backend Module (Core File Transfer, Search, and Folder Management)
*   **Proposed Changes**:
    *   **State (`FileService`)**: holds `home_root: PathBuf`, `uploads_dir: PathBuf`, `denied_paths: Vec<PathBuf>` (including `auth::config_path` parent, `~/.cache/weftdesk`, `~/.ssh`, `~/.gnupg`), `upload_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>`, and `search_semaphore: Arc<tokio::sync::Semaphore>` (2 permits).
    *   **Path resolver**: implements `resolve_read_path` (canonicalize target), `resolve_mutation_path` (canonicalize parent + `Component::Normal` leaf, preserving symlinks on `delete`/`rename` source), denylist check, and ancestor-protection check for `delete`/`rename`.
    *   **Listing & Search**: implements `list_dir` and `search_dir` per the wire contract above.
    *   **Streaming Download**: implements `download_file` and `head_file` with strong `ETag`, `Range` / `If-Range`, regular-file check, and sanitized RFC 5987 `Content-Disposition`.
    *   **Resumable Chunked Uploads**: implements `init_upload`, `get_upload_status`, `patch_upload_chunk`, `delete_upload`, `sweep_stale_uploads` (called at startup and lazily in `init_upload`), 32-char lowercase hex `{id}` validation, per-ID lock serialization, write-once `<id>.json`, `.part`-length progress, `EXDEV` copy+rename fallback, and collision auto-rename (`name (1).ext`).
    *   **Folder Operations**: implements `mkdir`, `rename_entry`, and `delete_entry` per the wire contract above.
    *   **Unit Tests (`#[cfg(test)]` in `src/files.rs`)**:
        *   Path traversal (`../`, symlinks escaping `$HOME`, NUL/backslash rejection, sensitive-path denylist, ancestor delete/rename rejection on `~/.config` and `~/.cache`, symlink-only delete without deleting target).
        *   Range parser (`bytes=0-99`, open-ended `bytes=100-`, suffix `bytes=-50`, multi-range -> `200`, 0-byte file, invalid/out-of-bounds `416`, strong `ETag` `If-Range` match vs. mismatch).
        *   Resumable upload lifecycle (init, `total_size == 0`, sequential chunks, offset mismatch `409`, overflow `400`, concurrent `PATCH` serialization, resume after restart, atomic finalize + collision rename, cancel cleanup, 24h mtime sweeper).
        *   Bounded search caps (`max_results`, default `.git`/`node_modules` skip, `include_hidden=true`, empty `q` -> `400`).
        *   Non-empty folder delete `409 directory_not_empty` without `recursive: true` and `204` with `recursive: true`.

#### 3. `src/main.rs` (Modify)

*   **Type / Scope**: Rust Router & Application Wiring
*   **Proposed Changes**:
    *   Declare `mod files;` and embed `const FILES_HTML: &str = include_str!("../web/files.html");`.
    *   Initialize `files::FileService` in `AppState` (running initial stale-upload sweep on startup).
    *   Mount `GET /files` serving `FILES_HTML` with `verify_tailscale_user` and `Cache-Control: no-store` (matching `serve_hosts_ui`).
    *   Mount metadata, search, download, and folder-op routes under `/api/files/*` on the main router (keeping global `DefaultBodyLimit::max(64 * 1024)`).
    *   Mount `PATCH /api/files/uploads/{id}` on a nested sub-router with `DefaultBodyLimit::max(8 * 1024 * 1024)`.
    *   Apply `verify_tailscale_user` + `auth.is_authenticated` to all `/api/files/*` routes, and `verify_same_origin` to all `POST`/`PATCH`/`DELETE` routes (excluding `GET`/`HEAD /api/files/download`).

#### 4. `web/files.html` (Create)

*   **Type / Scope**: Vanilla HTML/JS/CSS Frontend Page (Desktop & Mobile PWA)
*   **Proposed Changes**:
    *   Match visual theme and responsive layout of `web/hosts.html` with touch-friendly targets; redirect to `/?next=/files` on any `401` response from `/api/files/*`.
    *   Breadcrumb bar + quick-jump pills (`Home`, `Downloads`, `Desktop`) + back link to `/` and `/hosts`.
    *   Debounced search input with "Include hidden/build dirs" checkbox and truncation notice when search hits caps.
    *   Directory listing table/cards with file size, modified time, download link (`<a href="/api/files/download?path=..." download>`), rename button, and delete button.
    *   Drag-and-drop zone + file picker button wired to a 4 MiB chunked upload queue:
        *   Persists `{ uploadId, destDir, name, size, lastModified }` in `localStorage` so interrupted mobile uploads resume by re-selecting the same file.
        *   Shows per-file progress bar, transfer speed, pause/resume, and cancel (`DELETE /api/files/uploads/{id}`).
        *   Retries transient network errors up to 3 times with exponential backoff (`1s`, `2s`, `4s`), querying `GET /api/files/uploads/{id}` to resync the committed offset before retrying.
    *   Folder action modals: `New Folder`, `Rename`, and `Delete` (showing an explicit warning and confirmation button when the server returns `409` `directory_not_empty`).

#### 5. `web/index.html` and `web/hosts.html` (Modify)

*   **Type / Scope**: Frontend Navigation Links
*   **Proposed Changes**:
    *   Add a **Files** menu entry in `web/index.html` opening `/files`.
    *   Add a **Files** link in the header of `web/hosts.html` for direct access before starting a desktop session.

#### 6. `README.md` (Modify)

*   **Type / Scope**: User Documentation
*   **Proposed Changes**:
    *   Document the `/files` browser file transfer and folder management feature under `## Usage`.

### Verification Plan

*   **Compilation/Build:** `cargo build` and `cargo build --release` succeed with `#![forbid(unsafe_code)]`.
*   **Static Analysis & Linting:** `cargo clippy --all-targets` passes with zero warnings under `clippy::pedantic`.
*   **Unit Tests:** `cargo test` passes all new unit tests in `src/files.rs`.
*   **Manual E2E Verification:**
    *   Download a >1 GB file in desktop Chrome and mobile Chrome; interrupt network midway and verify native browser resume completes with matching SHA-256 checksum.
    *   Upload a >1 GB file; drop Wi-Fi/mobile data midway, reconnect, and verify upload resumes from last committed chunk and matches SHA-256 checksum on host.
    *   Verify `GET /api/files/list?path=.ssh`, `path=.config/weftdesk`, and `path=.cache/weftdesk` return `403 Forbidden`, and `POST /api/files/delete` on `.config` returns `403 Forbidden`.
    *   Verify deleting a non-empty folder returns `409 directory_not_empty` and prompts for explicit confirmation before removing it.
    *   Verify running a search on `$HOME` completes within 3 seconds and does not stall an active WebRTC desktop stream.

--------------------------------------------------------------------------------

*Drafted and reviewed with EGM*
