// No Cache Storage. Never intercept pairing, media, clipboard, or file requests.
// Only a fresh navigation from the home icon gets an offline retry page.
self.addEventListener("fetch", event => {
  const request = event.request;
  if (request.mode !== "navigate" || request.method !== "GET" ||
      request.url !== self.location.origin + "/connect") return;
  event.respondWith(fetch(request).catch(() => new Response(
    `<!doctype html><html lang="zh-CN"><meta charset="utf-8">
     <meta name="viewport" content="width=device-width, initial-scale=1">
     <meta name="color-scheme" content="light dark"><title>JWM Remote</title>
     <main><p>JWM Remote</p><h1>电脑暂时离线</h1>
     <p>请检查手机网络和电脑端共享。如电脑刚刚锁屏或解锁，请稍后重试。</p>
     <p><a href="/connect">重新连接</a></p></main></html>`, {
      headers: {
        "Content-Type": "text/html; charset=utf-8",
        "Content-Security-Policy": "default-src 'none'; frame-ancestors 'none'; base-uri 'none'",
        "Cache-Control": "no-store",
      },
    })));
});
