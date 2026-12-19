# web

## Overview
Embedded vanilla HTML/JS/CSS Progressive Web App (PWA) frontend compiled into the Weftdesk binary via `include_str!` / `include_bytes!`, providing the remote desktop viewer (`/`), Tailscale host switcher (`/hosts`), and file transfer/folder manager (`/files`).

## Interface
- `[web/index.html:boot,connect,send,loginForm,passwdForm,btnLogout,hud-actions]`: Remote desktop viewer using WebRTC (`POST /offer`), `'input'` DataChannel (`{t:'m'|'b'|'w'|'k'}`), auth flows (`/auth/status`, `/login`, `/logout`, `/auth/password`), touch/zoom/keyboard HUD, and navigation links to `/hosts` and `/files`.
- `[web/hosts.html:load]`: Fetches `GET /api/hosts`, renders online/offline host cards, and links to `/` and `/files`.
- `[web/files.html:navigate,runSearch,renderEntries,startUpload,promptMkdir,promptRename,promptDelete]`: Directory browser, 250ms-debounced search, native download links (`GET /api/files/download`), 4 MiB resumable chunked upload queue (`POST`/`GET`/`PATCH`/`DELETE /api/files/uploads`), and folder CRUD modals.
- `[web/manifest.webmanifest:start_url]`: Fullscreen landscape PWA manifest (`start_url: "/"`).
- `[web/sw.js:install,activate]`: Minimal service worker calling `self.skipWaiting()` and `self.clients.claim()`.

## Invariants
- `[web/sw.js:fetch]`: Intentionally registers no `fetch` handler so browser requests bypass the service worker (avoids Firefox SW stalls on WebRTC signaling).
- `[web/hosts.html:load]`, `[web/files.html:apiFetch]`: HTTP `401` responses redirect via `location.replace('/?next=/hosts')` or `location.replace('/?next=/files')`.
- `[web/index.html:loginForm]`: Post-login `next` redirect is only followed when `next.startsWith('/') && !next.startsWith('//')`.
- `[web/files.html:CHUNK_SIZE,promptDelete]`: Uploads chunk at 4 MiB with `[1000, 2000, 4000]` ms retry backoff and reconcile offset on `409`; folder deletion sends `recursive: false` first and only sends `recursive: true` after `409 directory_not_empty` and a second confirmation modal.
- `[web/index.html:setZoom,connect,send]`: Zoom is clamped to `[1, 4]`, cursor coordinates to `[0, 1]`, `/offer` waits for `iceGatheringState === 'complete'`, and DataChannel sends are dropped unless `dc.readyState === 'open'`.

## Side Effects
- `[web/index.html:boot,connect,startStats,btnPaste,btnFs,btnMode]`: Registers `/sw.js`, opens `RTCPeerConnection`/`RTCDataChannel`, polls `pc.getStats()` every 1000ms while HUD is open, reads clipboard via `navigator.clipboard.readText()`, toggles fullscreen, and persists `weftdesk_mode` in `localStorage`.
- `[web/files.html:saveUploadKey,startUpload,promptMkdir,promptRename,promptDelete]`: Persists upload fingerprints in `localStorage` (`weftdesk_uploads_v1`) and mutates remote host files via `/api/files/*`.

## Verification
- Run: `cargo test`
