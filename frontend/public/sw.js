const CACHE_VERSION = '__SW_BUILD_HASH__';
const CACHE_NAME = `magician-shell-${CACHE_VERSION}`;
const PRECACHE_ASSETS = /*__SW_PRECACHE_ASSETS__*/ [];
const APP_SHELL = [
  '/',
  '/index.html',
  '/manifest.webmanifest',
  '/icon.svg',
  '/icon-192.png',
  '/apple-touch-icon.png',
  ...PRECACHE_ASSETS,
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches
      .open(CACHE_NAME)
      .then((cache) => cache.addAll(APP_SHELL))
      .then(() => self.skipWaiting())
      .catch(() => undefined),
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((key) => key !== CACHE_NAME)
            .map((key) => caches.delete(key)),
        ),
      )
      .then(() => self.clients.claim())
      .catch(() => undefined),
  );
});

self.addEventListener('fetch', (event) => {
  const { request } = event;
  if (request.method !== 'GET') return;

  const url = new URL(request.url);
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return;

  // Never cache API calls; IndexedDB manages offline recipe data.
  if (url.pathname.startsWith('/api/')) return;
  if (url.origin !== self.location.origin) return;

  // Navigation: Stale-While-Revalidate for fast boot + background update, with /index.html fallback.
  if (request.mode === 'navigate') {
    event.respondWith(
      caches
        .open(CACHE_NAME)
        .then(async (cache) => {
          const cached = await cache.match('/index.html');
          const networkPromise = fetch(request)
            .then((response) => {
              if (response.ok) {
                cache.put('/index.html', response.clone()).catch(() => undefined);
              }
              return response;
            })
            .catch(() => null);

          if (cached) {
            event.waitUntil(networkPromise.then(() => undefined).catch(() => undefined));
            return cached;
          }

          const networkResponse = await networkPromise;
          return networkResponse || Response.error();
        })
        .catch(() => Response.error()),
    );
    return;
  }

  // Immutable Vite build assets: Cache-First for true 0ms repeat load.
  if (url.pathname.startsWith('/assets/')) {
    event.respondWith(
      caches
        .open(CACHE_NAME)
        .then(async (cache) => {
          const cached = await cache.match(request);
          if (cached) {
            return cached;
          }
          const response = await fetch(request);
          if (response.ok) {
            event.waitUntil(cache.put(request, response.clone()).catch(() => undefined));
          }
          return response;
        })
        .catch(() => Response.error()),
    );
    return;
  }

  // Other same-origin static files (icons, manifest): Stale-While-Revalidate.
  event.respondWith(
    caches
      .open(CACHE_NAME)
      .then(async (cache) => {
        const cached = await cache.match(request);
        const networkPromise = fetch(request)
          .then((response) => {
            if (response.ok) {
              cache.put(request, response.clone()).catch(() => undefined);
            }
            return response;
          })
          .catch(() => null);

        if (cached) {
          event.waitUntil(networkPromise.then(() => undefined).catch(() => undefined));
          return cached;
        }

        const networkResponse = await networkPromise;
        return networkResponse || Response.error();
      })
      .catch(() => Response.error()),
  );
});
