use std::{convert::Infallible, net::SocketAddr, path::PathBuf};

use reflexo_typst::{error::prelude::*, ImmutStr};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use warp::{Filter, Reply};

use crate::{
    args::ServeArgs,
    project::{Project, ServeEvent, WatchSignal},
    tui_hint,
};

const LIVE_RELOAD_SERVER_EVENT: &str = r#"
<script>
  (() => {
    console.log("Live reload script loaded");
    const scrollKey = "shiroa-live-scroll:" + window.location.pathname;
    const savedScroll = sessionStorage.getItem(scrollKey);
    if (savedScroll !== null) {
      sessionStorage.removeItem(scrollKey);
      const y = Number.parseFloat(savedScroll);
      if (Number.isFinite(y)) {
        requestAnimationFrame(() => window.scrollTo(0, y));
      }
    }

    function syncAttrs(cur, next) {
      for (const attr of Array.from(cur.attributes)) {
        if (!next.hasAttribute(attr.name)) {
          cur.removeAttribute(attr.name);
        }
      }
      for (const attr of Array.from(next.attributes)) {
        if (cur.getAttribute(attr.name) !== attr.value) {
          cur.setAttribute(attr.name, attr.value);
        }
      }
    }

    function morphNode(cur, next) {
      if (cur.nodeType !== next.nodeType || cur.nodeName !== next.nodeName) {
        cur.replaceWith(next.cloneNode(true));
        return;
      }
      if (cur.nodeType === Node.TEXT_NODE || cur.nodeType === Node.COMMENT_NODE) {
        if (cur.textContent !== next.textContent) {
          cur.textContent = next.textContent;
        }
        return;
      }
      if (cur.nodeType !== Node.ELEMENT_NODE) {
        return;
      }
      syncAttrs(cur, next);
      const curChildren = Array.from(cur.childNodes);
      const nextChildren = Array.from(next.childNodes);
      const minLen = Math.min(curChildren.length, nextChildren.length);
      for (let i = 0; i < minLen; i++) {
        morphNode(curChildren[i], nextChildren[i]);
      }
      for (let i = minLen; i < nextChildren.length; i++) {
        cur.appendChild(nextChildren[i].cloneNode(true));
      }
      for (let i = curChildren.length - 1; i >= minLen; i--) {
        cur.removeChild(curChildren[i]);
      }
    }

    let patching = false;
    let pendingPatch = false;
    async function applyLiveUpdate() {
      if (patching) {
        pendingPatch = true;
        return;
      }
      patching = true;
      try {
        const curMain = document.querySelector("main");
        const isDynamic = curMain && curMain.querySelector(".typst-app, .typst-preload-content");
        if (!curMain || isDynamic) {
          sessionStorage.setItem(scrollKey, String(window.scrollY));
          window.location.reload();
          return;
        }
        const resp = await fetch(window.location.href, { cache: "no-store" });
        if (!resp.ok) {
          window.location.reload();
          return;
        }
        const html = await resp.text();
        const doc = new DOMParser().parseFromString(html, "text/html");
        const nextMain = doc.querySelector("main");
        if (!nextMain || nextMain.querySelector(".typst-app, .typst-preload-content")) {
          sessionStorage.setItem(scrollKey, String(window.scrollY));
          window.location.reload();
          return;
        }
        const scrollY = window.scrollY;
        morphNode(curMain, nextMain);
        if (doc.title && document.title !== doc.title) {
          document.title = doc.title;
        }
        window.scrollTo(0, scrollY);
      } catch (err) {
        console.error("Live patch failed, falling back to reload:", err);
        window.location.reload();
      } finally {
        patching = false;
        if (pendingPatch) {
          pendingPatch = false;
          applyLiveUpdate();
        }
      }
    }

    const u = new URL("/live-reload", window.location.origin);
    u.searchParams.set("location", window.location.pathname);
    const eventSource = new EventSource(u);

    eventSource.onmessage = (event) => {
      if (event.data === "reload") {
        applyLiveUpdate();
      }
    };

    const heartbeat = () => {
      const u = new URL("/heartbeat", window.location.origin);
      u.searchParams.set("location", window.location.pathname);
      if (typeof window.getTypstTheme === "function") {
        const theme = window.getTypstTheme();
        if (theme) {
          u.searchParams.set("theme", theme);
        }
      }
      fetch(u).catch((err) => console.error("Failed to send heartbeat:", err));
    };
    heartbeat();
    setInterval(heartbeat, 3000);
  })();
</script>
"#;

// todo: clean code here, but I'm tired.
pub async fn serve(args: ServeArgs) -> Result<()> {
    // #[cfg(feature = "tokio-console")]
    // console_subscriber::init();

    let mut proj = Project::new(args.compile)?;

    let http_addr: SocketAddr = args
        .addr
        .clone()
        .parse()
        .map_err(map_string_err("ParseServeAddr"))?;
    let dest_dir = proj.dest_dir.clone();

    let (hb_tx, hb_rx) = tokio::sync::mpsc::unbounded_channel();
    let (backend_tx, _) = tokio::sync::broadcast::channel(128);
    let btx = backend_tx.clone();

    #[derive(Serialize, Deserialize)]
    struct LocationQuery {
        location: String,
        #[serde(default)]
        theme: Option<String>,
    }

    #[derive(Deserialize)]
    struct LiveEditRequest {
        path: String,
        #[serde(default)]
        content: Option<String>,
    }

    let live_reload = warp::path("live-reload").and(warp::get()).map(move || {
        let mut backend_rx = btx.subscribe();
        warp::sse::reply(warp::sse::keep_alive().stream(async_stream::stream! {
            while let Ok(WatchSignal::Reload) = backend_rx.recv().await {
                // tui_hint!("Live reload triggered");
                yield Ok::<warp::sse::Event, Infallible>(warp::sse::Event::default().data("reload"));
            }
        }))
    });

    let live_edit_tx = hb_tx.clone();
    let live_edit = warp::path("live-edit")
        .and(warp::post())
        .and(warp::body::content_length_limit(16 * 1024 * 1024))
        .and(warp::body::json())
        .map(move |req: LiveEditRequest| {
            let _ = live_edit_tx.send(ServeEvent::ShadowFile {
                path: PathBuf::from(req.path),
                content: req.content,
            });
            warp::reply::with_status("", warp::http::StatusCode::OK)
        });

    let heartbeat = warp::path("heartbeat")
        .and(warp::get())
        .and(warp::query::<LocationQuery>())
        .map(move |query: LocationQuery| {
            let location = ImmutStr::from(query.location);
            let theme = query.theme.map(ImmutStr::from);
            let _ = hb_tx.send(ServeEvent::HoldPath(location.clone(), true, theme.clone()));
            let hb_tx = hb_tx.clone();
            tokio::spawn(async move {
                // Simulate some work
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                let _ = hb_tx.send(ServeEvent::HoldPath(location, false, theme));
            });
            warp::reply::with_status("", warp::http::StatusCode::OK)
        });
    let fallback = warp::fs::dir(dest_dir).map(|reply: warp::filters::fs::File| {
        if reply.path().extension().is_some_and(|ext| ext == "html") {
            let file = match std::fs::File::open(reply.path()) {
                Ok(file) => file,
                Err(e) => {
                    tui_hint!("Failed to open file: {e}");
                    return warp::reply::with_status(
                        "File not found",
                        warp::http::StatusCode::NOT_FOUND,
                    )
                    .into_response();
                }
            };
            let body = tokio::fs::File::from_std(file);

            let stream =
                tokio_util::io::ReaderStream::new(body.chain(LIVE_RELOAD_SERVER_EVENT.as_bytes()));

            let mut resp = warp::reply::Response::new(warp::hyper::body::Body::wrap_stream(stream));
            resp.headers_mut()
                .insert("Content-Type", "text/html".parse().unwrap());
            resp
        } else {
            reply.into_response()
        }
    });

    let server = live_reload.boxed().or(live_edit.boxed()).or(heartbeat
        .boxed()
        .or(fallback.boxed())
        .with(warp::compression::gzip()));

    let (addr, server) = warp::serve(server).bind_ephemeral(http_addr);
    tui_hint!("Server started at http://{addr}");

    // Build the book if it hasn't been built yet
    if !args.no_build {
        tokio::spawn(async move { proj.watch(hb_rx, backend_tx, Some(addr)).await });
    };

    server.await;

    Ok(())
}
