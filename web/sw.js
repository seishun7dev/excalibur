// Excalibur Service Worker — minimal.
//
// We register a Service Worker only so the app remains installable as a PWA.
// We deliberately do NOT cache assets here: the server already sends
// Cache-Control: no-cache on critical files, and a SW caching layer would
// fight those headers and reintroduce stale-asset bugs. The browser's normal
// cache discipline handles freshness correctly.
//
// On install, also wipe any caches that older SW versions left behind.

self.addEventListener('install', (event) => {
    event.waitUntil((async () => {
        try {
            const names = await caches.keys();
            await Promise.all(names.map(n => caches.delete(n)));
        } catch (e) { /* ignore */ }
        await self.skipWaiting();
    })());
});

self.addEventListener('activate', (event) => {
    event.waitUntil(self.clients.claim());
});

// No fetch handler → browser handles every request normally with no SW
// interception. The SW registration alone satisfies the PWA-install criterion.
