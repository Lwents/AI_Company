//! What each employee's computer shows, for the chairman to watch live: the file being written
//! (real content), commands and their output, the page open in the browser (real screenshots),
//! and what they are thinking. Kept in memory only (last few events per employee).
use crate::store::{now_ms, S};
use crate::types::ServerEvent;
use serde_json::{json, Value};
use std::path::Path;

/// Events kept per employee: a Claude CLI run writes many short lines.
const KEEP: usize = 80;
const MAX_CODE: usize = 120_000;
const MAX_OUTPUT: usize = 12_000;

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() > n { s.chars().take(n).collect::<String>() + "\n…" } else { s.to_string() }
}

fn push(store: &S, emp: &str, project: Option<&str>, mut v: Value) {
    v["ts"] = json!(now_ms());
    if let Some(p) = project {
        v["projectId"] = json!(p);
    }
    {
        let mut all = store.screens.lock().unwrap();
        let list = all.entry(emp.to_string()).or_default();
        // Only the newest screenshot is kept: older ones would just eat memory.
        if v.get("image").is_some_and(|i| !i.is_null()) {
            for old in list.iter_mut() {
                if let Some(o) = old.as_object_mut() {
                    o.remove("image");
                }
            }
        }
        list.push_back(v.clone());
        while list.len() > KEEP {
            list.pop_front();
        }
    }
    store.emit(ServerEvent::Screen { id: emp.to_string(), screen: v });
}

/// Someone has this employee's screen open (the page pings every few seconds).
pub fn watched(store: &S, emp: &str) -> bool {
    store.screen_watch.lock().unwrap().get(emp).is_some_and(|t| now_ms().saturating_sub(*t) < 30_000)
}

pub fn watch(store: &S, emp: &str) {
    store.screen_watch.lock().unwrap().insert(emp.to_string(), now_ms());
}

pub fn history(store: &S, emp: &str) -> Vec<Value> {
    store.screens.lock().unwrap().get(emp).map(|l| l.iter().cloned().collect()).unwrap_or_default()
}

/// Line range (1-based, inclusive) of `needle` inside `text`.
fn lines_of(text: &str, needle: &str) -> Option<(usize, usize)> {
    let needle = needle.trim_matches('\n');
    if needle.is_empty() {
        return None;
    }
    let at = text.find(needle)?;
    let start = text[..at].matches('\n').count() + 1;
    Some((start, start + needle.matches('\n').count()))
}

/// The editor: the whole file as it is on disk now, with the lines just typed / read highlighted.
pub fn code(store: &S, emp: &str, project: Option<&str>, dir: &Path, rel: &str, op: &str, input: &Value) {
    let Ok(path) = crate::tools::safe_path(dir, rel) else { return };
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let range = match op {
        "edit" => input.get("new_text").and_then(Value::as_str).and_then(|t| lines_of(&text, t)),
        "read" => {
            let a = input.get("start_line").and_then(Value::as_u64).map(|n| n as usize);
            let b = input.get("end_line").and_then(Value::as_u64).map(|n| n as usize);
            a.map(|a| (a, b.unwrap_or(a + 120)))
        }
        _ => None,
    };
    push(
        store,
        emp,
        project,
        json!({ "app": "code", "op": op, "path": rel.replace('\\', "/"), "content": cut(&text, MAX_CODE), "from": range.map(|r| r.0), "to": range.map(|r| r.1) }),
    );
}

pub fn terminal(store: &S, emp: &str, project: Option<&str>, command: &str, output: &str, ok: bool) {
    push(store, emp, project, json!({ "app": "terminal", "command": cut(command, 2000), "output": cut(output, MAX_OUTPUT), "ok": ok }));
}

/// The browser: current address, what was done, and the screenshot when there is one.
pub fn browser(store: &S, emp: &str, project: Option<&str>, action: &str, text: &str, input: &Value, image: Option<&(String, String)>) {
    let url = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| text.split("Page URL: ").nth(1).and_then(|s| s.lines().next()).map(|s| s.trim().to_string()));
    let title = text.split("Page Title: ").nth(1).and_then(|s| s.lines().next()).map(|s| s.trim().to_string());
    push(
        store,
        emp,
        project,
        json!({
            "app": "browser",
            "action": action,
            "url": url,
            "title": title,
            "image": image.map(|(mime, data)| format!("data:{mime};base64,{data}")),
            // Full-page screenshots map clicks to page coordinates, viewport ones to the visible area.
            "full": input.get("fullPage").and_then(Value::as_bool).unwrap_or(false),
        }),
    );
}

/// Checks a remote-control command from the chairman; returns it cleaned up, or why it was refused.
pub fn check_command(c: &Value) -> Result<Value, String> {
    let num = |k: &str| c.get(k).and_then(Value::as_f64).filter(|v| v.is_finite() && (-20_000.0..=20_000.0).contains(v));
    match c.get("kind").and_then(Value::as_str) {
        Some("click") => {
            let (x, y) = (num("x").ok_or("thiếu x")?, num("y").ok_or("thiếu y")?);
            Ok(json!({ "kind": "click", "x": x.round(), "y": y.round(), "full": c.get("full").and_then(Value::as_bool).unwrap_or(false) }))
        }
        Some("scroll") => Ok(json!({ "kind": "scroll", "dy": num("dy").ok_or("thiếu dy")?.round() })),
        Some("type") => {
            let t = c.get("text").and_then(Value::as_str).filter(|t| !t.is_empty() && t.chars().count() <= 500).ok_or("chữ trống hoặc quá dài")?;
            Ok(json!({ "kind": "type", "text": t }))
        }
        Some("key") => {
            let k = c.get("key").and_then(Value::as_str).unwrap_or_default();
            if k.is_empty() || k.len() > 20 || !k.chars().all(|ch| ch.is_ascii_alphanumeric()) {
                return Err("phím không hợp lệ".into());
            }
            Ok(json!({ "kind": "key", "key": k }))
        }
        Some("goto") => {
            let u = c.get("url").and_then(Value::as_str).map(str::trim).unwrap_or_default();
            if !(u.starts_with("http://") || u.starts_with("https://")) || u.len() > 2000 {
                return Err("chỉ mở được địa chỉ http:// hoặc https://".into());
            }
            Ok(json!({ "kind": "goto", "url": u }))
        }
        Some("back") => Ok(json!({ "kind": "back" })),
        _ => Err("lệnh không hợp lệ".into()),
    }
}

/// The value a browser_evaluate call returned (between "### Result" and the next section).
fn result_of(text: &str) -> String {
    let r = text.split("### Result").nth(1).unwrap_or("").split("\n###").next().unwrap_or("").trim();
    // Playwright prints the value as JSON ("span \"23:59\""): decode it when it is a string.
    let r = serde_json::from_str::<String>(r).unwrap_or_else(|_| r.to_string());
    r.chars().take(60).collect()
}

/// Plays the chairman's queued commands in the employee's own browser, then shows the page.
pub async fn run_remote(store: &S, emp: &str, project: Option<&str>, m: &mut crate::mcp::Session, dir: &Path) {
    let cmds = store.remote.lock().unwrap().remove(emp).unwrap_or_default();
    if cmds.is_empty() || !m.has("browser__browser_evaluate") {
        return;
    }
    let did = apply_commands(m, &cmds).await;
    show_after_remote(store, emp, project, m, dir, &did).await;
}

/// Plays remote-control commands (checked by `check_command`) in a browser; what was done, in words.
pub async fn apply_commands(m: &mut crate::mcp::Session, cmds: &[Value]) -> Vec<String> {
    let mut did: Vec<String> = vec![];
    for c in cmds {
        let js = |f: String| json!({ "function": f });
        match c["kind"].as_str().unwrap_or_default() {
            "click" => {
                let (x, y, full) = (c["x"].as_f64().unwrap_or(0.0), c["y"].as_f64().unwrap_or(0.0), c["full"].as_bool().unwrap_or(false));
                let f = format!(
                    "() => {{ let x = {x}, y = {y}; if ({full}) {{ window.scrollTo(0, Math.max(0, y - innerHeight / 2)); y = y - scrollY; }} \
                     const el = document.elementFromPoint(x, y); if (!el) return 'chỗ trống'; if (el.focus) el.focus(); el.click(); \
                     const t = (el.innerText || el.value || el.getAttribute('aria-label') || '').trim().slice(0, 30); \
                     return el.tagName.toLowerCase() + (t ? ' \"' + t + '\"' : ''); }}"
                );
                let r = m.call("browser__browser_evaluate", &js(f)).await;
                did.push(format!("bấm {}", result_of(&r.text)));
            }
            "scroll" => {
                let dy = c["dy"].as_f64().unwrap_or(0.0);
                let _ = m.call("browser__browser_evaluate", &js(format!("() => {{ window.scrollBy(0, {dy}); return Math.round(scrollY); }}"))).await;
                did.push(if dy > 0.0 { "cuộn xuống".into() } else { "cuộn lên".into() });
            }
            "type" => {
                let t = serde_json::to_string(c["text"].as_str().unwrap_or_default()).unwrap_or_default();
                let f = format!(
                    "() => {{ const e = document.activeElement; const t = {t}; \
                     if (e && ('value' in e || e.isContentEditable) && document.execCommand('insertText', false, t)) return 'ok'; \
                     if (e && 'value' in e) {{ const s = e.selectionStart ?? e.value.length; const en = e.selectionEnd ?? s; \
                     const set = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(e), 'value')?.set; const v = e.value.slice(0, s) + t + e.value.slice(en); \
                     if (set) set.call(e, v); else e.value = v; \
                     e.dispatchEvent(new Event('input', {{ bubbles: true }})); return 'ok'; }} \
                     if (e && e.isContentEditable) {{ document.execCommand('insertText', false, t); return 'ok'; }} return 'chưa chọn ô nhập'; }}"
                );
                let r = m.call("browser__browser_evaluate", &js(f)).await;
                did.push(format!("gõ \"{}\" ({})", c["text"].as_str().unwrap_or_default().chars().take(20).collect::<String>(), result_of(&r.text)));
            }
            "key" => {
                let k = c["key"].as_str().unwrap_or_default();
                let _ = m.call("browser__browser_press_key", &json!({ "key": k })).await;
                did.push(format!("phím {k}"));
            }
            "goto" => {
                let u = c["url"].as_str().unwrap_or_default();
                let _ = m.call("browser__browser_navigate", &json!({ "url": u })).await;
                did.push(format!("mở {u}"));
            }
            "back" => {
                let _ = m.call("browser__browser_navigate_back", &json!({})).await;
                did.push("quay lại".into());
            }
            _ => {}
        }
    }
    did
}

/// After the chairman drove an employee's browser: the new page on their screen, and a word to them.
async fn show_after_remote(store: &S, emp: &str, project: Option<&str>, m: &mut crate::mcp::Session, dir: &Path, did: &[String]) {
    let shot = m.call("browser__browser_take_screenshot", &json!({ "type": "jpeg" })).await;
    if let Some(rel) = shot.text.split("path: '").nth(1).and_then(|s| s.split('\'').next()) {
        if let Ok(f) = crate::tools::safe_path(dir, &rel.replace("\\\\", "/").replace('\\', "/")) {
            let _ = std::fs::remove_file(f);
        }
    }
    browser(store, emp, project, &format!("👑 Chủ tịch: {}", did.join(", ")), &shot.text, &json!({}), shot.images.first());
    // Let the employee know (at most every 2 minutes): the page they are testing may have changed.
    let now = now_ms();
    let tell = {
        let mut told = store.remote_told.lock().unwrap();
        let due = told.get(emp).is_none_or(|t| now.saturating_sub(*t) > 120_000);
        if due {
            told.insert(emp.to_string(), now);
        }
        due
    };
    if tell {
        store.post_message(
            project,
            "system",
            emp,
            format!("(Chủ tịch vừa tự thao tác trên trình duyệt của bạn: {}.) Trang có thể đã thay đổi: chụp / đọc lại trang trước khi kết luận.", did.join(", ")),
            "chat",
        );
    }
}

/// The employee's Claude CLI terminal, drawn from the CLI's own stream-json events: the task given,
/// each reply, each tool call (with the edit as a diff) and a short view of what it returned.
pub struct CliScreen {
    dir: std::path::PathBuf,
    calls: std::collections::HashMap<String, (String, Value)>,
}

const CLI_OUT_LINES: usize = 6;

fn rel(dir: &Path, p: &str) -> String {
    let d = dir.to_string_lossy().replace('\\', "/");
    let p = p.replace('\\', "/");
    p.strip_prefix(&format!("{d}/")).unwrap_or(&p).to_string()
}

fn one_line(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > n { s.chars().take(n).collect::<String>() + "…" } else { s }
}

/// A few lines of a text, with how many were left out.
fn some_lines(text: &str, n: usize) -> (Vec<String>, usize) {
    let rows: Vec<&str> = text.lines().collect();
    (rows.iter().take(n).map(|l| cut(l, 200).replace('\n', "")).collect(), rows.len().saturating_sub(n))
}

impl CliScreen {
    /// A new CLI run: its banner and the task typed into it.
    pub fn start(store: &S, emp: &str, project: Option<&str>, dir: &Path, model: &str, prompt: &str, resume: bool) -> Self {
        push(
            store,
            emp,
            project,
            json!({ "app": "cli", "kind": "start", "model": model, "cwd": dir.to_string_lossy().replace('\\', "/"), "resume": resume, "text": cut(prompt.trim(), 1500) }),
        );
        CliScreen { dir: dir.to_path_buf(), calls: Default::default() }
    }

    fn line(&self, store: &S, emp: &str, project: Option<&str>, mut v: Value) {
        v["app"] = json!("cli");
        push(store, emp, project, v);
    }

    /// How a tool call is written in the CLI: `Read(src/app.js)`, `Bash(npm test)`, `company - submit_work (…)`.
    fn call(&self, name: &str, input: &Value) -> (String, String) {
        let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let path = || rel(&self.dir, &s("file_path"));
        match name {
            "Read" => ("Read".into(), path()),
            "Write" => ("Write".into(), path()),
            "Edit" | "MultiEdit" => ("Update".into(), path()),
            "Bash" => ("Bash".into(), one_line(&s("command"), 200)),
            "Glob" => ("Search".into(), format!("pattern: \"{}\"", s("pattern"))),
            "Grep" => ("Search".into(), format!("pattern: \"{}\"", one_line(&s("pattern"), 80))),
            "TodoWrite" => ("Update Todos".into(), String::new()),
            "WebFetch" => ("Fetch".into(), one_line(&s("url"), 120)),
            "Task" | "Agent" => ("Task".into(), one_line(&s("description"), 100)),
            "Skill" => ("Skill".into(), s("skill")),
            n => match n.strip_prefix("mcp__").and_then(|r| r.split_once("__")) {
                Some((server, tool)) => {
                    let args = input
                        .as_object()
                        .map(|o| o.iter().map(|(k, v)| format!("{k}: {}", one_line(&v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()), 60))).collect::<Vec<_>>().join(", "))
                        .unwrap_or_default();
                    (format!("{server} - {tool} (MCP)"), one_line(&args, 160))
                }
                None => (n.to_string(), String::new()),
            },
        }
    }

    /// Feeds one stream-json event of the CLI.
    pub fn event(&mut self, store: &S, emp: &str, project: Option<&str>, ev: &Value) {
        let content = || ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
        match ev.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for c in content() {
                    match c.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("").trim();
                            if !t.is_empty() {
                                self.line(store, emp, project, json!({ "kind": "text", "text": cut(t, 3000) }));
                            }
                        }
                        Some("tool_use") => {
                            let name = c.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                            let input = c.get("input").cloned().unwrap_or(Value::Null);
                            let (title, arg) = self.call(&name, &input);
                            let mut v = json!({ "kind": "tool", "title": title, "arg": arg, "id": c.get("id") });
                            let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("");
                            match name.as_str() {
                                "Edit" => v["diff"] = json!({ "del": some_lines(s("old_string"), 8), "add": some_lines(s("new_string"), 8) }),
                                "TodoWrite" => {
                                    v["todos"] = json!(input
                                        .get("todos")
                                        .and_then(Value::as_array)
                                        .map(|a| a.iter().map(|t| json!({ "text": one_line(t.get("content").and_then(Value::as_str).unwrap_or(""), 120), "status": t.get("status") })).collect::<Vec<_>>())
                                        .unwrap_or_default())
                                }
                                _ => {}
                            }
                            self.line(store, emp, project, v);
                            if let Some(id) = c.get("id").and_then(Value::as_str) {
                                self.calls.insert(id.to_string(), (name, input));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for c in content() {
                    if c.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let out = match c.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Array(a)) => a
                            .iter()
                            .map(|x| if x.get("type").and_then(Value::as_str) == Some("image") { "[Ảnh chụp màn hình]" } else { x.get("text").and_then(Value::as_str).unwrap_or("") })
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    let ok = !c.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    let id = c.get("tool_use_id").cloned().unwrap_or(Value::Null);
                    let call = id.as_str().and_then(|id| self.calls.remove(id));
                    let n = |t: &str| t.lines().count();
                    let summary = match call.as_ref().map(|(n, i)| (n.as_str(), i)) {
                        _ if !ok => None,
                        Some(("Read", _)) => Some(format!("Read {} lines", n(&out))),
                        Some(("Write", i)) => Some(format!("Wrote {} lines to {}", n(i.get("content").and_then(Value::as_str).unwrap_or("")), rel(&self.dir, i.get("file_path").and_then(Value::as_str).unwrap_or("")))),
                        Some(("Edit" | "MultiEdit", i)) => Some(format!("Updated {}", rel(&self.dir, i.get("file_path").and_then(Value::as_str).unwrap_or("")))),
                        Some(("TodoWrite", _)) => Some(String::new()),
                        Some(("Glob", _)) => Some(format!("Found {} files", out.lines().filter(|l| !l.trim().is_empty()).count())),
                        _ => None,
                    };
                    let mut v = match summary {
                        Some(s) if s.is_empty() => continue,
                        Some(s) => json!({ "kind": "out", "ok": true, "lines": [s], "more": 0 }),
                        None => {
                            let (lines, more) = some_lines(out.trim(), CLI_OUT_LINES);
                            json!({ "kind": "out", "ok": ok, "lines": if lines.is_empty() { vec!["(No content)".to_string()] } else { lines }, "more": more })
                        }
                    };
                    v["id"] = id;
                    self.line(store, emp, project, v);
                }
            }
            Some("result") => {
                let secs = ev.get("duration_ms").and_then(Value::as_u64).unwrap_or(0) / 1000;
                let turns = ev.get("num_turns").and_then(Value::as_u64).unwrap_or(0);
                let ok = ev.get("subtype").and_then(Value::as_str) == Some("success") && !ev.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                self.line(store, emp, project, json!({ "kind": "done", "ok": ok, "text": format!("{}m {}s · {turns} lượt", secs / 60, secs % 60) }));
            }
            _ => {}
        }
    }
}

/// A thought / short note from the model between tool calls.
pub fn note(store: &S, emp: &str, project: Option<&str>, text: &str) {
    let t = text.trim();
    if !t.is_empty() {
        push(store, emp, project, json!({ "app": "note", "text": cut(t, 1500) }));
    }
}

#[cfg(test)]
mod remote_tests {
    use super::check_command;
    use serde_json::json;

    #[test]
    fn accepts_safe_commands_only() {
        assert_eq!(check_command(&json!({ "kind": "click", "x": 10.4, "y": 20.6 })).unwrap()["x"], 10.0);
        assert!(check_command(&json!({ "kind": "scroll", "dy": 300 })).is_ok());
        assert!(check_command(&json!({ "kind": "goto", "url": "https://example.com" })).is_ok());
        assert!(check_command(&json!({ "kind": "goto", "url": "file:///etc/passwd" })).is_err());
        assert!(check_command(&json!({ "kind": "goto", "url": "javascript:alert(1)" })).is_err());
        assert!(check_command(&json!({ "kind": "key", "key": "Enter" })).is_ok());
        assert!(check_command(&json!({ "kind": "key", "key": "a'); x" })).is_err());
        assert!(check_command(&json!({ "kind": "type", "text": "" })).is_err());
        assert!(check_command(&json!({ "kind": "type", "text": "x".repeat(600) })).is_err());
        assert!(check_command(&json!({ "kind": "click", "x": "1" })).is_err());
        assert!(check_command(&json!({ "kind": "run", "cmd": "rm -rf /" })).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::lines_of;

    #[test]
    fn cli_calls_read_like_the_terminal() {
        let sc = super::CliScreen { dir: "/w/p".into(), calls: Default::default() };
        assert_eq!(sc.call("Read", &serde_json::json!({ "file_path": "/w/p/src/a.js" })), ("Read".into(), "src/a.js".into()));
        assert_eq!(sc.call("Edit", &serde_json::json!({ "file_path": "/w/p/x.html" })).0, "Update");
        assert_eq!(sc.call("Bash", &serde_json::json!({ "command": "npm   test
" })), ("Bash".into(), "npm test".into()));
        assert_eq!(sc.call("mcp__company__submit_work", &serde_json::json!({ "summary": "xong" })), ("company - submit_work (MCP)".into(), "summary: xong".into()));
        assert_eq!(super::some_lines("a
b
c", 2), (vec!["a".to_string(), "b".to_string()], 1));
    }

    #[test]
    fn finds_edited_lines() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(lines_of(text, "c\nd"), Some((3, 4)));
        assert_eq!(lines_of(text, "b"), Some((2, 2)));
        assert_eq!(lines_of(text, "zzz"), None);
    }
}
