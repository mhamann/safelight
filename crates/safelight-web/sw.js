// Safelight's service worker: makes the web app installable and lets it open without
// a connection (it then shows "Offline, reconnecting…" until the server is back).
//
// Only the app itself is cached: the page, its scripts, WebAssembly, styles and
// icons. Photos, previews, renders and the API always come from the server.
const CACHE = "safelight-app-v1";
// Trunk names build outputs with a content hash (`safelight-web-0123456789abcdef.js`):
// those never change, so they're served from the cache first. Everything else in the
// app (the page, the worker scripts, icons) is fetched first and cached as a fallback.
const HASHED = /-[0-9a-f]{16}(_bg)?\.(js|wasm|css)$/;
const APP_FILE = /\.(js|wasm|css|png|svg|webmanifest)$/;
const API = /^\/(ws|auth|health|preview|render|proxy|export|detect|adaptive|look|profile|video)\b/;

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(CACHE).then((c) => c.addAll(["/", "/manifest.webmanifest", "/icons/icon-192.png"])),
  );
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

function remember(request, response) {
  if (response.ok && response.type === "basic") {
    const copy = response.clone();
    caches.open(CACHE).then((c) => c.put(request, copy));
  }
  return response;
}

self.addEventListener("fetch", (event) => {
  const request = event.request;
  const url = new URL(request.url);
  if (request.method !== "GET" || url.origin !== self.location.origin || API.test(url.pathname)) {
    return;
  }
  if (request.mode === "navigate") {
    // The page: fresh when online (it names the current build), cached otherwise.
    event.respondWith(
      fetch(request)
        .then((r) => remember("/", r))
        .catch(() => caches.match("/")),
    );
  } else if (HASHED.test(url.pathname)) {
    event.respondWith(caches.match(request).then((hit) => hit || fetch(request).then((r) => remember(request, r))));
  } else if (APP_FILE.test(url.pathname) && !url.search) {
    event.respondWith(
      fetch(request)
        .then((r) => remember(request, r))
        .catch(() => caches.match(request)),
    );
  }
});
