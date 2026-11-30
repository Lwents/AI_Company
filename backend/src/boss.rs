//! The chairman's own computer: a real browser on the server for surfing any site. It starts only
//! when the chairman opens it and closes itself after 15 minutes unused, so it costs nothing otherwise.
use crate::store::S;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Closed after this long without being used.
const IDLE: Duration = Duration::from_secs(15 * 60);
/// Bing: other search engines ask a browser on a server to prove it is not a bot.
const HOME: &str = "https://www.bing.com/";

struct Live {
    m: crate::mcp::Session,
    used: Instant,
    dir: PathBuf,
    /// Page size in the browser (phone or computer, like the chairman's screen).
    view: (u32, u32),
}

/// A sensible page size for the chairman's screen width.
fn view_for(width: u32) -> (u32, u32) {
    if width < 760 { (412, 820) } else { (1280, 800) }
}

fn slot() -> &'static Mutex<Option<Live>> {
    static SLOT: OnceLock<Mutex<Option<Live>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Closes the browser once it sits unused for `IDLE`; ends when it is closed.
fn watch_idle() {
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut g = slot().lock().await;
            match g.as_ref() {
                None => return,
                Some(l) if l.used.elapsed() >= IDLE => {
                    // Dropping the session stops the browser and everything it started.
                    *g = None;
                    return;
                }
                _ => {}
            }
        }
    });
}

/// Whether the browser is running, and for how long it stays open unused.
pub async fn status() -> Value {
    let g = slot().lock().await;
    match g.as_ref() {
        Some(l) => json!({ "open": true, "closesInSec": IDLE.saturating_sub(l.used.elapsed()).as_secs() }),
        None => json!({ "open": false, "closesInSec": 0 }),
    }
}

/// Runs one command (or none: just look) in the chairman's browser, starting it if needed; returns the page.
pub async fn act(store: &S, cmd: Option<Value>, screen_width: Option<u32>) -> Result<Value, String> {
    let mut g = slot().lock().await;
    let fresh = g.is_none();
    if fresh {
        let root = store.data_dir.parent().map(|x| x.to_path_buf()).unwrap_or_default();
        let dir = store.data_dir.join("boss-browser");
        let _ = std::fs::create_dir_all(&dir);
        let m = crate::mcp::Session::start_one(&root, &dir, "browser").await?;
        if !m.has("browser__browser_navigate") || !m.has("browser__browser_take_screenshot") {
            return Err("Không mở được trình duyệt trên máy chủ".into());
        }
        *g = Some(Live { m, used: Instant::now(), dir, view: (1280, 800) });
        watch_idle();
    }
    let live = g.as_mut().expect("just started");
    live.used = Instant::now();
    if let Some(v) = screen_width.map(view_for).filter(|v| *v != live.view) {
        let _ = live.m.call("browser__browser_resize", &json!({ "width": v.0, "height": v.1 })).await;
        live.view = v;
    }
    let mut did = vec![];
    match cmd {
        Some(c) => did = crate::screen::apply_commands(&mut live.m, &[c]).await,
        None if fresh => {
            let _ = live.m.call("browser__browser_navigate", &json!({ "url": HOME })).await;
        }
        None => {}
    }
    // A click may start loading a new page: give it a moment before the picture.
    if !did.is_empty() {
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    let shot = live.m.call("browser__browser_take_screenshot", &json!({ "type": "jpeg" })).await;
    if let Some(rel) = shot.text.split("path: '").nth(1).and_then(|s| s.split('\'').next()) {
        if let Ok(f) = crate::tools::safe_path(&live.dir, &rel.replace("\\\\", "/").replace('\\', "/")) {
            let _ = std::fs::remove_file(f);
        }
    }
    let info = live.m.call("browser__browser_evaluate", &json!({ "function": "() => JSON.stringify([location.href, document.title])" })).await;
    // Playwright prints the returned string as JSON after "### Result".
    let raw = info.text.split("### Result").nth(1).unwrap_or("").split("\n###").next().unwrap_or("").trim();
    let pair = serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_string());
    let (url, title) = serde_json::from_str::<(String, String)>(&pair).unwrap_or_default();
    let image = shot.images.first().map(|(mime, data)| format!("data:{mime};base64,{data}"));
    if image.is_none() {
        return Err(format!("Không chụp được trang: {}", shot.text.chars().take(200).collect::<String>()));
    }
    Ok(json!({ "image": image, "url": url, "title": title, "did": did, "closesInSec": IDLE.as_secs() }))
}

/// Closes the browser now.
pub async fn close() {
    *slot().lock().await = None;
}
