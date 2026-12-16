// Minimal service worker so mobile browsers offer PWA installation.
// All requests pass through to the network (live WebRTC signaling is never cached).
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));
self.addEventListener("fetch", (e) => e.respondWith(fetch(e.request)));
