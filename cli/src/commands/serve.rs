use std::{
    convert::Infallible,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use reflexo_typst::{error::prelude::*, ImmutStr};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use warp::{
    http::{header, HeaderValue, StatusCode},
    Filter, Reply,
};

use crate::{
    args::ServeArgs,
    project::{Project, ServeEvent, WatchSignal},
    tui_hint,
};

const LIVE_RELOAD_JS: &str = include_str!("live_reload.js");
const NO_STORE: &str = "no-store, no-cache, must-revalidate";

struct HoldPathGuard {
    tx: mpsc::UnboundedSender<ServeEvent>,
    path: ImmutStr,
}

impl Drop for HoldPathGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(ServeEvent::HoldPath {
            path: self.path.clone(),
            inc: false,
            theme: None,
            width: None,
        });
    }
}

fn inject_live_reload_script(html: Vec<u8>, rev: u64, server_id: &str) -> Vec<u8> {
    let snippet = format!(
        "\n<script>window.__shiroaInitialRev={rev};window.__shiroaServerId={server_id_json};</script>\n<script>\n{LIVE_RELOAD_JS}\n</script>\n",
        server_id_json = serde_json::to_string(server_id).unwrap_or_else(|_| "\"\"".to_owned()),
    );
    if let Ok(mut text) = String::from_utf8(html) {
        if let Some(idx) = text.rfind("</body>") {
            text.insert_str(idx, &snippet);
        } else {
            text.push_str(&snippet);
        }
        text.into_bytes()
    } else {
        let mut out = Vec::new();
        out.extend_from_slice(snippet.as_bytes());
        out
    }
}

fn is_dynamic_artifact(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".multi.sir.in")
        || name.ends_with(".html")
        || name == "searchindex.js"
        || name == "searchindex.json"
}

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
    let latest_revision = Arc::new(AtomicU64::new(0));
    let server_id: Arc<str> = Arc::from(format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));

    #[derive(Serialize, Deserialize)]
    struct ClientQuery {
        #[serde(default)]
        location: String,
        #[serde(default)]
        theme: Option<String>,
        #[serde(default)]
        width: Option<f64>,
        #[serde(default)]
        last_rev: Option<u64>,
    }

    #[derive(Deserialize)]
    struct LiveEditRequest {
        path: String,
        #[serde(default)]
        content: Option<String>,
        #[serde(default)]
        seq: Option<u64>,
    }

    #[derive(Serialize)]
    struct SyncMessage<'a> {
        rev: u64,
        server_id: &'a str,
    }

    #[derive(Serialize)]
    struct ReloadMessage<'a> {
        rev: u64,
        server_id: &'a str,
        meta_changed: bool,
        paths: Vec<String>,
    }

    let btx = backend_tx.clone();
    let sse_hb_tx = hb_tx.clone();
    let sse_rev = latest_revision.clone();
    let sse_server_id = server_id.clone();
    let live_reload = warp::path("live-reload")
        .and(warp::get())
        .and(warp::query::<ClientQuery>())
        .map(move |query: ClientQuery| {
            let mut backend_rx = btx.subscribe();
            let rev_counter = sse_rev.clone();
            let sid = sse_server_id.clone();

            let location = ImmutStr::from(query.location);
            let theme = query.theme.filter(|t| !t.is_empty()).map(ImmutStr::from);
            let width = query.width;

            let _ = sse_hb_tx.send(ServeEvent::HoldPath {
                path: location.clone(),
                inc: true,
                theme,
                width,
            });
            let hold_guard = HoldPathGuard {
                tx: sse_hb_tx.clone(),
                path: location,
            };

            warp::sse::reply(warp::sse::keep_alive().stream(async_stream::stream! {
                let _guard = hold_guard;

                let initial = rev_counter.load(Ordering::Acquire);
                if let Ok(payload) = serde_json::to_string(&SyncMessage {
                    rev: initial,
                    server_id: &sid,
                }) {
                    yield Ok::<warp::sse::Event, Infallible>(
                        warp::sse::Event::default().event("sync").data(payload),
                    );
                }

                loop {
                    match backend_rx.recv().await {
                        Ok(WatchSignal::Reload(info)) => {
                            if let Ok(payload) = serde_json::to_string(&ReloadMessage {
                                rev: info.rev,
                                server_id: &sid,
                                meta_changed: info.meta_changed,
                                paths: info.paths,
                            }) {
                                yield Ok::<warp::sse::Event, Infallible>(
                                    warp::sse::Event::default().event("reload").data(payload),
                                );
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            let latest = rev_counter.load(Ordering::Acquire);
                            if let Ok(payload) = serde_json::to_string(&ReloadMessage {
                                rev: latest,
                                server_id: &sid,
                                meta_changed: true,
                                paths: Vec::new(),
                            }) {
                                yield Ok::<warp::sse::Event, Infallible>(
                                    warp::sse::Event::default().event("reload").data(payload),
                                );
                            }
                        }
                        Err(RecvError::Closed) => break,
                    }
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
                seq: req.seq,
            });
            let mut resp =
                warp::reply::with_status("{\"ok\":true}", StatusCode::OK).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
            resp
        });

    let health_rev = latest_revision.clone();
    let health_sid = server_id.clone();
    let health = warp::path("health").and(warp::get()).map(move || {
        let rev = health_rev.load(Ordering::Acquire);
        let body = format!(
            "{{\"ok\":true,\"rev\":{rev},\"server_id\":{}}}",
            serde_json::to_string(&*health_sid).unwrap_or_else(|_| "\"\"".to_owned())
        );
        let mut resp = warp::reply::with_status(body, StatusCode::OK).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
        resp
    });

    let heartbeat_tx = hb_tx.clone();
    let heartbeat = warp::path("heartbeat")
        .and(warp::get())
        .and(warp::query::<ClientQuery>())
        .map(move |query: ClientQuery| {
            let location = ImmutStr::from(query.location);
            let theme = query.theme.filter(|t| !t.is_empty()).map(ImmutStr::from);
            let _ = heartbeat_tx.send(ServeEvent::ClientState {
                path: location,
                theme,
                width: query.width,
            });
            let mut resp = warp::reply::with_status("", StatusCode::OK).into_response();
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
            resp
        });

    let fallback_rev = latest_revision.clone();
    let fallback_sid = server_id.clone();
    let fallback = warp::fs::dir(dest_dir).map(move |reply: warp::filters::fs::File| {
        if reply.path().extension().is_some_and(|ext| ext == "html") {
            let html = match std::fs::read(reply.path()) {
                Ok(bytes) => bytes,
                Err(e) => {
                    tui_hint!("Failed to open file: {e}");
                    return warp::reply::with_status("File not found", StatusCode::NOT_FOUND)
                        .into_response();
                }
            };
            let rev = fallback_rev.load(Ordering::Acquire);
            let body = inject_live_reload_script(html, rev, &fallback_sid);

            let mut resp = warp::reply::Response::new(warp::hyper::body::Body::from(body));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
            resp
        } else {
            let dynamic = is_dynamic_artifact(reply.path());
            let mut resp = reply.into_response();
            if dynamic {
                resp.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
                resp.headers_mut().remove(header::ETAG);
                resp.headers_mut().remove(header::LAST_MODIFIED);
            }
            resp
        }
    });

    let server = live_reload
        .boxed()
        .or(live_edit.boxed())
        .or(health.boxed())
        .or(heartbeat.boxed())
        .or(fallback.boxed().with(warp::compression::gzip()));

    let (addr, server) = warp::serve(server).bind_ephemeral(http_addr);
    tui_hint!("Server started at http://{addr}");

    // Build the book if it hasn't been built yet
    if !args.no_build {
        let watch_rev = latest_revision.clone();
        tokio::spawn(async move { proj.watch(hb_rx, backend_tx, watch_rev, Some(addr)).await });
    } else {
        latest_revision.store(1, Ordering::Release);
    }

    server.await;

    Ok(())
}
