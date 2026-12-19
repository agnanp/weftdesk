# src

## Overview
Core Rust host service for Weftdesk (`#![forbid(unsafe_code)]`), providing the `axum` HTTP/1.1 server on `127.0.0.1:7443`, Tailscale + Argon2id authentication, Tailscale peer discovery, DRM/KMS and X11 screen capture, OpenH264 encoding, WebRTC (`str0m`) streaming with `/dev/uinput` input injection, and browser-based file transfer/management.

## Interface
- `[src/main.rs:main,LISTEN_ADDR]`: HTTP routes on `127.0.0.1:7443` — UI (`GET /`, `/hosts`, `/files`, static PWA assets), auth (`GET /auth/status`, `POST /auth/password`, `/login`, `/logout`), signaling (`POST /offer`), hosts (`GET /api/hosts`), and files (`GET /api/files/list`, `GET /api/files/search`, `GET|HEAD /api/files/download`, `POST /api/files/uploads`, `GET|PATCH|DELETE /api/files/uploads/{id}`, `POST /api/files/mkdir`, `/rename`, `/delete`).
- `[src/auth.rs:PasswordAuth,MIN_PASSWORD_LEN,session_cookie_header,clear_cookie_header,config_path]`: Argon2id password hashing, constant-time credential/session verification, and `HttpOnly; SameSite=Strict; Secure` cookie helpers.
- `[src/hosts.rs:HostEntry,discover]`: Tailscale peer discovery and TCP port-7443 Weftdesk probing with offline host persistence.
- `[src/files.rs:FileService,UploadId,ApiError,UPLOAD_CHUNK_SIZE]`: `$HOME`-confined directory listing, bounded BFS search, `Range`/`If-Range`/strong-`ETag` streaming downloads, resumable 4 MiB chunked uploads, and folder CRUD.
- `[src/capture.rs:RawFrame,CaptureBackend,connect_best,DrmTapBackend,X11Backend]`: Screen capture abstraction (DRM/KMS with X11 + XFixes cursor fallback).
- `[src/encoder.rs:EncodedFrame,VideoEncoder,OpenH264Encoder]`: Software H.264 Annex-B encoder.
- `[src/input.rs:InputMsg,VirtualInput]`: W3C keyboard/pointer event deserialization and `/dev/uinput` virtual device injection.
- `[src/pipeline.rs:FPS,Pipeline,spawn]`: 30 Hz capture-and-encode worker thread with frame deduplication and keyframe-on-drop signaling.
- `[src/rtc_session.rs:start_session]`: Sans-IO `str0m` WebRTC peer session loop bridging encoded H.264 frames and DataChannel input.

## Invariants
- `[src/main.rs:#![forbid(unsafe_code)]]`: No `unsafe` code is permitted anywhere in the crate.
- `[src/main.rs:main,verify_tailscale_user,verify_same_origin,require_file_auth]`: Fail-closed startup requiring `WEFTDESK_ALLOW_USER`; all routes require matching `Tailscale-User-Login` (`403`); all mutating routes require `Sec-Fetch-Site: same-origin` (`403`); protected API routes require a valid `weftdesk_session` cookie when password auth is enabled (`401`).
- `[src/main.rs:main]`: Global HTTP body limit is 64 KiB; only `PATCH /api/files/uploads/{id}` is mounted on a nested sub-router with an 8 MiB body limit.
- `[src/main.rs:AppState::session,handle_offer]`: Only one active WebRTC viewer session runs at a time; a new `/offer` aborts the previous session.
- `[src/auth.rs:MAX_SESSIONS,MIN_PASSWORD_LEN,ct_str_eq]`: Passwords are at least 4 bytes, hashed with Argon2id, compared in constant time, zeroized on drop, and capped at 8 FIFO sessions.
- `[src/files.rs:UploadId::parse,resolve_read_path,resolve_mutation_path,is_home_or_denied_ancestor,patch_upload_chunk,delete_entry,search_dir,download_file]`: Upload IDs must be 32 lowercase hex chars; all paths stay within canonical `$HOME`; `~/.config/weftdesk`, `~/.cache/weftdesk`, `~/.ssh`, `~/.gnupg`, and `auth::config_path` parent are denied; deleting/renaming `$HOME` or denied ancestors is forbidden; non-empty dir delete requires `recursive: true`; per-ID locks serialize upload `PATCH`/`DELETE`; search is capped at 200 matches / 20,000 entries / 3s / 2 concurrent permits; downloads enforce regular files and `CSP: sandbox`.
- `[src/capture.rs:DrmTapBackend::capture_frame,X11Backend::capture_frame]`, `[src/encoder.rs:OpenH264Encoder::encode]`: Frame dimensions are masked to even sizes and validated before encoding.
- `[src/input.rs:VirtualInput::drop]`, `[src/rtc_session.rs:run_session_loop]`: All held keys/buttons are released on drop; DataChannel messages > 256 bytes are ignored; peers must connect within 30s.

## Side Effects
- `[src/main.rs:main,detect_tailscale_ipv4]`: Binds `127.0.0.1:7443`, executes `tailscale ip -4` when `WEFTDESK_BIND_IP` is unset, sweeps stale uploads on startup, and sleeps 500ms on failed login/password checks.
- `[src/auth.rs:save_credentials]`, `[src/hosts.rs:discover,save_known_hosts]`: Reads/atomically writes `auth.json` (mode `0600`) and `known_hosts.json` under `XDG_CONFIG_HOME/weftdesk` or `~/.config/weftdesk`; executes `tailscale status --json` (5s timeout) and probes peers on TCP 7443 (1s timeout).
- `[src/files.rs:FileService]`: Reads/writes/renames/deletes files under `$HOME`, stages uploads under `~/.cache/weftdesk/uploads` (mode `0700`), and spawns blocking search tasks.
- `[src/capture.rs:DrmTapBackend::connect,X11Backend::connect]`, `[src/input.rs:VirtualInput::new]`, `[src/pipeline.rs:spawn]`, `[src/rtc_session.rs:start_session]`: Opens DRM/KMS or X11 display, creates `/dev/uinput` virtual input device, spawns a 30 Hz capture/encode OS thread, and binds a UDP socket on `tailscale_ip`.

## Verification
- Run: `cargo test`
