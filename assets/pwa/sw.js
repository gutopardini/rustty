const CACHE_NAME = "rustty-pwa-v8";
const SHELL_ASSETS = [
  "/",
  "/style.css",
  "/app.js",
  "/icon-192.png",
  "/icon-maskable-192.png",
  "/icon-512.png",
  "/icon-maskable-512.png",
  "/icon.svg",
];

self.addEventListener("install", (event) => {
  self.skipWaiting();
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(SHELL_ASSETS)).catch(() => {})
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(keys.filter((k) => k !== CACHE_NAME).map((k) => caches.delete(k)))
      )
      .then(() => self.clients.claim())
  );
});

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.pathname.startsWith("/api/")) {
    return;
  }
  event.respondWith(
    fetch(event.request)
      .then((resp) => {
        if (resp && resp.ok && SHELL_ASSETS.includes(url.pathname)) {
          const copy = resp.clone();
          caches.open(CACHE_NAME).then((cache) => cache.put(event.request, copy)).catch(() => {});
        }
        return resp;
      })
      .catch(() => caches.match(event.request))
  );
});

self.addEventListener("push", (event) => {
  let payload = {
    tab_id: 0,
    title: "Rustty",
    body: "Uma sessão aguarda atenção.",
    url: "/",
  };
  if (event.data) {
    try {
      payload = Object.assign(payload, event.data.json());
    } catch {
      payload.body = event.data.text() || payload.body;
    }
  }
  const tabId = Number(payload.tab_id || 0);
  const tag = tabId > 0 ? `rustty-tab-${tabId}` : "rustty-general";
  event.waitUntil(
    self.registration.showNotification(payload.title || "Rustty", {
      body: payload.body || "",
      icon: "/icon-maskable-512.png",
      badge: "/icon-maskable-512.png",
      tag,
      renotify: true,
      data: { tab_id: tabId, url: payload.url || (tabId > 0 ? `/?tab=${tabId}` : "/") },
    })
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const data = event.notification.data || {};
  const tabId = Number(data.tab_id || 0);
  const targetUrl = data.url || (tabId > 0 ? `/?tab=${tabId}` : "/");

  event.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((clients) => {
      for (const client of clients) {
        if ("focus" in client) {
          client.focus();
          client.postMessage({ type: "open_tab", tab_id: tabId });
          return;
        }
      }
      if (self.clients.openWindow) {
        return self.clients.openWindow(targetUrl);
      }
    })
  );
});
