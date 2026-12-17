// Minimal service worker so mobile browsers offer PWA installation.
// No fetch handler: let the browser handle network requests directly (avoids Firefox SW stalls on WebRTC signaling).
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));
