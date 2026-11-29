//! The system maintainer: Claude CLI working on AI Company's own source code. The chairman chats with it the
//! way he would with Claude Code — it reads, fixes, checks, commits and pushes (a push to main deploys the
//! server through GitHub Actions). It only works inside the source folder, as the service user (no sudo).
use crate::store::S;
use crate::types::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio_util::sync::CancellationToken;

/// The maintainer drives OpenAI's Codex CLI instead of the Claude CLI (`AICO_MAINTAINER_CLI=codex`):
/// ~170 MB of RAM instead of ~400, talking to 9router's Responses API.
pub fn uses_codex() -> bool {
    std::env::var("AICO_MAINTAINER_CLI").is_ok_and(|v| v.trim().eq_ignore_ascii_case("codex"))
}

fn codex_env_var(k: &str) -> Option<String> {
    std::env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn codex_bin() -> String {
    codex_env_var("AICO_CODEX_BIN").unwrap_or_else(|| "codex".into())
}

pub fn codex_model() -> String {
    codex_env_var("AICO_CODEX_MODEL").unwrap_or_else(|| "ag/gemini-4-neon-medium".into())
}

fn codex_home() -> PathBuf {
    if let Some(h) = codex_env_var("AICO_CODEX_HOME") {
        return PathBuf::from(h);
    }
    claude_home().unwrap_or_else(std::env::temp_dir).join(".codex")
}

/// Has the terminal an earlier Codex conversation to pick back up?
pub fn codex_has_history() -> bool {
    std::fs::read_dir(codex_home().join("sessions")).is_ok_and(|mut d| d.next().is_some())
}

/// Writes Codex's config (the company's 9router as provider, no approvals: it works unattended in the source
/// folder) and the maintainer's rules as global AGENTS.md, then returns the environment to run it with.
/// The provider key reaches Codex only: its shell commands get the core environment without it.
pub fn codex_setup(dir: &Path, name: &str) -> Vec<(String, String)> {
    let home = codex_home();
    let _ = std::fs::create_dir_all(&home);
    let base = codex_env_var("AICO_CODEX_BASE_URL").unwrap_or_else(|| "http://127.0.0.1:20128/v1".into());
    let config = format!(
        "model = \"{model}\"\nmodel_provider = \"company\"\napproval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n\n[model_providers.company]\nname = \"9router\"\nbase_url = \"{base}\"\nenv_key = \"AICO_CODEX_KEY\"\nwire_api = \"responses\"\n\n[shell_environment_policy]\ninherit = \"core\"\nexclude = [\"AICO_CODEX_KEY\", \"*KEY*\", \"*TOKEN*\", \"*SECRET*\"]\n",
        model = codex_model()
    );
    let _ = std::fs::write(home.join("config.toml"), config);
    let _ = std::fs::write(home.join("AGENTS.md"), rules(dir));
    let key = codex_env_var("AICO_CLAUDE_KEY").or_else(|| codex_env_var("CUSTOM_API_KEY")).unwrap_or_default();
    let who = format!("{name} (Bảo trì AI Company)");
    let mut env = vec![
        ("CODEX_HOME".to_string(), home.display().to_string()),
        ("AICO_CODEX_KEY".to_string(), key),
        ("LANG".to_string(), "C.UTF-8".to_string()),
        ("GIT_AUTHOR_NAME".to_string(), who.clone()),
        ("GIT_COMMITTER_NAME".to_string(), who),
        ("GIT_AUTHOR_EMAIL".to_string(), "maintainer@ai-company.local".to_string()),
        ("GIT_COMMITTER_EMAIL".to_string(), "maintainer@ai-company.local".to_string()),
    ];
    for k in ["PATH", "HOME", "USER", "SYSTEMROOT", "TEMP", "TMP", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        if let Ok(v) = std::env::var(k) {
            env.push((k.to_string(), v));
        }
    }
    if let Some(h) = codex_env_var("AICO_CLAUDE_HOME") {
        env.retain(|(k, _)| k != "HOME");
        env.push(("HOME".into(), h));
    }
    env
}

/// One request may take long (reading, building, fixing), but never forever.
const MAX_RUN: Duration = Duration::from_secs(60 * 60);

fn queue() -> &'static tokio::sync::Mutex<()> {
    static Q: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    Q.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn current() -> &'static Mutex<Option<CancellationToken>> {
    static C: OnceLock<Mutex<Option<CancellationToken>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// The AI Company source folder (a git clone): `AICO_SRC_DIR` on the server, else the app folder when it is a repo.
pub fn src_dir(store: &S) -> Option<PathBuf> {
    if let Ok(d) = std::env::var("AICO_SRC_DIR") {
        let p = PathBuf::from(d.trim());
        return p.join(".git").exists().then_some(p);
    }
    let root = store.data_dir.parent()?.to_path_buf();
    root.join(".git").exists().then_some(root)
}

fn session_file(store: &S) -> PathBuf {
    store.data_dir.join("maintainer.json")
}

fn claude_home() -> Option<PathBuf> {
    std::env::var("AICO_CLAUDE_HOME")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

fn jsonl_has_broken_line(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else { return false };
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match std::io::BufRead::read_line(&mut reader, &mut line) {
            Ok(0) => return false,
            Ok(_) => {
                let t = line.trim();
                if !t.is_empty() && serde_json::from_str::<Value>(t).is_err() {
                    return true;
                }
            }
            Err(_) => return true,
        }
    }
}

fn session_corrupted(sid: &str) -> bool {
    let Some(home) = claude_home() else { return false };
    let projects = home.join(".claude").join("projects");
    let Ok(entries) = std::fs::read_dir(projects) else { return false };
    let target = format!("{sid}.jsonl");
    for entry in entries.flatten() {
        let p = entry.path().join(&target);
        if p.is_file() {
            return jsonl_has_broken_line(&p);
        }
    }
    false
}

fn load_session(store: &S) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(session_file(store)).ok()?).ok()?;
    let sid = v.get("session").and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty())?;
    if !uses_codex() && session_corrupted(&sid) {
        save_session(store, None);
        return None;
    }
    Some(sid)
}

/// The request being worked on. Left behind when the run was cut off (the server restarted under it — e.g.
/// a deploy after a push), so the next request knows the CLI session ends with an unfinished turn.
fn inflight_file(store: &S) -> PathBuf {
    store.data_dir.join("maintainer.inflight")
}

/// The prompt handed to the CLI. The session is resumed, so it also holds earlier requests (some with
/// image / file paths) and maybe an unfinished one: pin the model to THIS message, otherwise it went back
/// to an older request ("let me look at the image") and repeated work the chairman never asked for again.
fn prompt(text: &str, interrupted: Option<&str>) -> String {
    let mut p = String::new();
    if let Some(old) = interrupted {
        p.push_str(&format!(
            "[Ghi chú hệ thống: lượt trước của em bị NGẮT GIỮA CHỪNG vì máy chủ khởi động lại (yêu cầu khi đó: «{}»). KHÔNG tự làm lại hay trả lời lại yêu cầu cũ đó; nếu cần thì chỉ nhắc một câu rằng việc cũ chưa xong.]
",
            short(old, 200)
        ));
    }
    p.push_str("[Ghi chú hệ thống: chỉ xử lý TIN NHẮN MỚI dưới đây, không trả lời lại các tin cũ trong phiên. Tệp / ảnh chỉ tính khi đường dẫn nằm ngay trong tin nhắn này.]

Tin nhắn của Chủ tịch:
");
    p.push_str(text);
    p
}

fn save_session(store: &S, id: Option<&str>) {
    let _ = std::fs::write(session_file(store), json!({ "session": id.unwrap_or("") }).to_string());
}

/// The rescue page (a separate service) runs the same CLI on the same code: never both at once.
/// It writes the CLI's pid to data/maintainer.busy while working.
fn busy_elsewhere(store: &S) -> bool {
    let Ok(pid) = std::fs::read_to_string(store.data_dir.join("maintainer.busy")) else { return false };
    let pid: u32 = pid.trim().parse().unwrap_or(0);
    pid > 0 && (cfg!(not(unix)) || Path::new(&format!("/proc/{pid}")).exists())
}

fn has_cargo() -> bool {
    std::process::Command::new("cargo").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn rules(dir: &Path) -> String {
    let cargo = if has_cargo() {
        "Có cargo: sửa Rust thì chạy `cargo test --release --manifest-path backend/Cargo.toml`."
    } else {
        "Máy này KHÔNG có cargo: phần Rust do GitHub Actions build + test trước khi deploy (lỗi thì không deploy). Sửa Rust thật cẩn thận, đọc kỹ code xung quanh, giữ đúng kiểu dữ liệu."
    };
    format!(
        "Bạn là nhân viên BẢO TRÌ HỆ THỐNG của AI Company, làm việc trực tiếp trên mã nguồn của chính hệ thống AI Company tại {dir} (repo git, remote origin trên GitHub, nhánh main). Chủ tịch nhắn yêu cầu qua chat (thường từ điện thoại); làm đúng yêu cầu, trả lời ngắn gọn bằng tiếng Việt, xưng \"em\" gọi \"anh/chị\".\n\
PHẠM VI: CHỈ đọc / sửa trong thư mục mã nguồn này. Không đụng hệ điều hành, nginx, systemd, các dịch vụ khác trên máy (9router, xoay-opencode-api, lwent.cloud), không dùng sudo, không đọc hay in ra bí mật (khóa API, mật khẩu, tệp .env).\n\
CẤU TRÚC: backend Rust (backend/src), giao diện React + Vite (web/src), kỹ năng nhân viên (skills/), triển khai (.github/workflows/deploy.yml, deploy/). Dữ liệu đang chạy và dự án của khách KHÔNG ở đây — không commit data/, workspace/, .env.\n\
CÁCH LÀM: đầu mỗi việc `git pull --rebase origin main`. Kiểm tra trước khi push: `npm ci` (nếu chưa có node_modules) rồi `npm run typecheck && npm run build`. {cargo}\n\
ĐỌC ẢNH: khi Chủ tịch gửi ảnh chụp màn hình hoặc ảnh dung lượng lớn (>300 KB), thu nhỏ sang JPEG chất lượng 80 (cạnh dài tối đa 1200px) vào `/tmp/` rồi mới dùng `Read` để tránh làm vỡ tệp lịch sử phiên.\n\
XONG VIỆC SỬA: commit (message tiếng Việt, rõ ràng) rồi `git push origin main` — trừ khi Chủ tịch dặn chưa push. Push lên main thì GitHub Actions tự build, test và deploy lên server trong khoảng 5–10 phút, dịch vụ tự khởi động lại; push xong thì báo lại ngắn gọn (đã sửa gì, commit nào) và KẾT THÚC lượt, không chờ deploy.",
        dir = dir.display()
    )
}

/// Answers a chat message to the maintainer: runs Claude CLI on it and posts what it says.
pub async fn handle(store: &S, msg: &ChatMsg) -> Result<(), String> {
    let emp = store.employee(&msg.to).ok_or("Không có nhân viên")?;
    let pid = msg.project_id.clone();
    let say = |text: &str| {
        store.post_message(pid.as_deref(), &emp.id, "chairman", text.to_string(), "chat");
    };
    if !emp.enabled {
        say("Em đang tắt. Anh/chị bật em ở tab Nhân sự rồi nhắn lại nhé.");
        return Ok(());
    }
    let text = msg.text.trim();
    let lower = text.to_lowercase();
    if ["dừng", "dung", "stop", "hủy", "huỷ", "dừng lại"].contains(&lower.as_str()) {
        let stopped = current().lock().unwrap().as_ref().map(|t| t.cancel()).is_some();
        say(if stopped { "⏹ Em đã dừng việc đang làm." } else { "Em không có việc nào đang chạy." });
        return Ok(());
    }
    if ["phiên mới", "phien moi", "/clear", "/new"].contains(&lower.as_str()) {
        save_session(store, None);
        say("🆕 Đã mở phiên làm việc mới (em bắt đầu lại, không nhớ trao đổi cũ).");
        return Ok(());
    }
    let Some(dir) = src_dir(store) else {
        say("Máy chủ này chưa có thư mục mã nguồn AI Company (AICO_SRC_DIR) nên em chưa sửa được hệ thống.");
        return Ok(());
    };
    let guard = match queue().try_lock() {
        Ok(g) => g,
        Err(_) => {
            say("⏳ Em đang làm việc trước, xong em làm tiếp yêu cầu này ngay.");
            queue().lock().await
        }
    };
    let r = run(store, &emp, pid.as_deref(), &dir, text).await;
    drop(guard);
    store.set_runtime(&emp.id, EmpStatus::Idle, "", None, None);
    if let Err(e) = r {
        say(&format!("⚠️ {e}"));
    }
    Ok(())
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() > n { s.chars().take(n).collect::<String>() + "…" } else { s.to_string() }
}

/// The text of a tool result (a string, or a list of text blocks).
fn result_text(c: &Value) -> String {
    match c.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("
"),
        _ => String::new(),
    }
}

/// What the chat window shows in its header: the folder and the CLI version.
pub async fn info(store: &S) -> Value {
    static VERSION: OnceLock<String> = OnceLock::new();
    let version = match VERSION.get() {
        Some(v) => v.clone(),
        None => {
            let bin = if uses_codex() { codex_bin() } else { std::env::var("AICO_CLAUDE_BIN").unwrap_or_else(|_| "claude".into()) };
            let mut c = tokio::process::Command::new(bin);
            c.arg("--version").env("DISABLE_AUTOUPDATER", "1").stdin(Stdio::null()).kill_on_drop(true);
            #[cfg(windows)]
            c.creation_flags(0x0800_0000);
            let v = tokio::time::timeout(Duration::from_secs(20), c.output())
                .await
                .ok()
                .and_then(Result::ok)
                .map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().last().unwrap_or("").to_string())
                .unwrap_or_default();
            if !v.is_empty() {
                let _ = VERSION.set(v.clone());
            }
            v
        }
    };
    json!({
        "dir": src_dir(store).map(|d| d.display().to_string()).unwrap_or_default(),
        "version": version,
        "model": if uses_codex() { codex_model() } else { std::env::var("AICO_CLAUDE_MODEL").unwrap_or_default() },
        "cli": if uses_codex() { "Codex CLI" } else { "Claude CLI" },
        "busy": current().lock().unwrap().is_some() || busy_elsewhere(store),
        // On the server the CLI session lives in the rescue service (survives deploys / crashes of this app).
        "ptyPath": std::env::var("AICO_PTY_PATH").ok().filter(|p| p.starts_with('/')).unwrap_or_else(|| "/api/maintainer/pty".into()),
    })
}

/// A one-line label for what Claude CLI is doing.
fn describe(name: &str, input: &Value) -> String {
    let g = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    // Shown like the CLI prints its tool calls.
    match name {
        "Bash" => format!("Bash({})", short(&g("command"), 160)),
        "Read" => format!("Read({})", g("file_path")),
        "Edit" | "MultiEdit" => format!("Update({})", g("file_path")),
        "Write" => format!("Write({})", g("file_path")),
        "Grep" => format!("Search(\"{}\")", short(&g("pattern"), 60)),
        "Glob" => format!("Glob({})", g("pattern")),
        "WebSearch" => format!("WebSearch({})", short(&g("query"), 60)),
        "WebFetch" => format!("Fetch({})", short(&g("url"), 80)),
        "TodoWrite" => "TodoWrite".into(),
        other => format!("{other}()"),
    }
}

/// Environment for the Claude CLI, as (name, value) — None removes the variable. On the server (AICO_CLAUDE_HOME
/// set) the caller starts from an empty environment, so the service's own secrets stay out of the CLI's reach.
pub fn cli_env(name: &str) -> Vec<(String, Option<String>)> {
    let mut v: Vec<(String, Option<String>)> = vec![];
    let mut set = |k: &str, val: String| v.push((k.to_string(), Some(val)));
    if let Ok(home) = std::env::var("AICO_CLAUDE_HOME") {
        let _ = std::fs::create_dir_all(&home);
        set("HOME", home);
        set("PATH", std::env::var("PATH").unwrap_or_default());
        set("LANG", "C.UTF-8".into());
    }
    if let Ok(url) = std::env::var("AICO_CLAUDE_BASE_URL") {
        set("ANTHROPIC_BASE_URL", url);
        if let Ok(key) = std::env::var("AICO_CLAUDE_KEY").or_else(|_| std::env::var("CUSTOM_API_KEY")) {
            // A bearer token: the CLI uses it without asking "use this API key?" and ignores any Claude login.
            set("ANTHROPIC_AUTH_TOKEN", key);
        }
    }
    // The /model picker lists the company's own models (through the proxy) instead of Claude's.
    let pick = |var: &str| std::env::var(var).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let main = pick("AICO_CLAUDE_MODEL");
    let mid = pick("AICO_CLAUDE_MID_MODEL").or_else(|| main.clone());
    let small = pick("AICO_CLAUDE_SMALL_MODEL").or_else(|| mid.clone());
    // The same main model thinking harder: "…(medium)" → "…(high)".
    let deep = main.as_ref().map(|m| match m.rfind('(') {
        Some(i) => format!("{}(high)", &m[..i]),
        None => format!("{m}(high)"),
    });
    for (slot, model, note) in [
        ("OPUS", &main, "Mạnh nhất · model của CEO, BA, PM, Tech Lead trong dự án"),
        ("FABLE", &deep, "Neon nghĩ sâu hơn · cho việc khó nhất (chậm hơn)"),
        ("SONNET", &mid, "Cân bằng tốc độ / chất lượng"),
        ("HAIKU", &small, "DeepSeek qua Xoay · nhanh, miễn phí · model của Dev, Tester…"),
    ] {
        if let Some(m) = model {
            set(&format!("ANTHROPIC_DEFAULT_{slot}_MODEL"), m.clone());
            set(&format!("ANTHROPIC_DEFAULT_{slot}_MODEL_NAME"), model_name(m));
            set(&format!("ANTHROPIC_DEFAULT_{slot}_MODEL_DESCRIPTION"), note.to_string());
        }
    }
    // Background chores of the CLI (titles, summaries): a model that always answers quickly.
    if let Some(m) = pick("AICO_CLAUDE_FAST_MODEL").or_else(|| small.clone()) {
        set("ANTHROPIC_SMALL_FAST_MODEL", m);
    }
    set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into());
    // The server CPU lacks SSE4.2; newer (native) Claude CLI builds won't run there, so never auto-update.
    set("DISABLE_AUTOUPDATER", "1".into());
    let who = format!("{name} (Bảo trì AI Company)");
    set("GIT_AUTHOR_NAME", who.clone());
    set("GIT_COMMITTER_NAME", who);
    set("GIT_AUTHOR_EMAIL", "maintainer@ai-company.local".into());
    set("GIT_COMMITTER_EMAIL", "maintainer@ai-company.local".into());
    // Not a child of whatever Claude Code session started this server.
    for (k, _) in std::env::vars() {
        if k.starts_with("CLAUDE_CODE_") && k != "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" {
            v.push((k, None));
        }
    }
    v
}

/// "ag/gemini-4-neon-xhigh(medium)" → "Gemini 4 Neon xhigh (medium)"; "oc/deepseek-v4.1-flash-free" → "DeepSeek v4.1 flash".
fn model_name(id: &str) -> String {
    let base = id.rsplit('/').next().unwrap_or(id).replace('(', " (");
    base.split('-')
        .filter(|w| *w != "free")
        .map(|w| match w {
            "gemini" => "Gemini".to_string(),
            "deepseek" => "DeepSeek".to_string(),
            "neon" | "carbon" | "argon" | "hydrogen" => {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn command(dir: &Path, text: &str, session: Option<&str>, emp: &Employee) -> tokio::process::Command {
    let bin = std::env::var("AICO_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("-p").arg(text).args(["--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions"]);
    cmd.arg("--append-system-prompt").arg(rules(dir));
    if let Some(s) = session {
        cmd.arg("--resume").arg(s);
    }
    if let Ok(m) = std::env::var("AICO_CLAUDE_MODEL") {
        cmd.arg("--model").arg(m);
    }
    cmd.current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if std::env::var("AICO_CLAUDE_HOME").is_ok() {
        cmd.env_clear();
        cmd.env("TERM", "dumb");
    }
    for (k, v) in cli_env(&emp.name) {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

async fn run(store: &S, emp: &Employee, pid: Option<&str>, dir: &Path, text: &str) -> Result<(), String> {
    let say = |t: &str| {
        store.post_message(pid, &emp.id, "chairman", t.to_string(), "chat");
    };
    if busy_elsewhere(store) {
        return Err("Khôi đang làm một việc khác từ trang cứu hộ. Đợi xong hoặc bấm Dừng ở trang cứu hộ (/rescue/).".into());
    }
    store.set_runtime(&emp.id, EmpStatus::Working, "Claude CLI đang đọc yêu cầu", None, None);
    let session = load_session(store);
    let marker = inflight_file(store);
    let interrupted = std::fs::read_to_string(&marker).ok().filter(|_| session.is_some());
    if let Some(old) = &interrupted {
        say(&format!("ℹ️ Lần trước em bị ngắt giữa chừng do máy chủ khởi động lại (đang làm: «{}»). Em làm yêu cầu mới này; việc cũ cần làm tiếp thì anh/chị nhắn lại nhé.", short(old, 120)));
    }
    let _ = std::fs::write(&marker, text);
    if uses_codex() {
        return run_codex(store, emp, pid, dir, &prompt(text, interrupted.as_deref()), session.as_deref(), &marker).await;
    }
    let mut child = command(dir, &prompt(text, interrupted.as_deref()), session.as_deref(), emp).spawn().map_err(|e| {
        let _ = std::fs::remove_file(&marker);
        format!("Không chạy được Claude CLI: {e}")
    })?;
    let busy = store.data_dir.join("maintainer.busy");
    let _ = std::fs::write(&busy, child.id().unwrap_or(0).to_string());
    let stop = CancellationToken::new();
    *current().lock().unwrap() = Some(stop.clone());
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });
    let started = std::time::Instant::now();
    let mut last_text = String::new();
    let mut result: Option<Value> = None;
    let deadline = tokio::time::sleep(MAX_RUN);
    tokio::pin!(deadline);
    let mut stopped = None;
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = stop.cancelled() => { stopped = Some("Chủ tịch bảo dừng"); break; }
            _ = &mut deadline => { stopped = Some("quá 60 phút"); break; }
        };
        let Ok(Some(line)) = line else { break };
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(sid) = ev.get("session_id").and_then(Value::as_str) {
            if session.as_deref() != Some(sid) {
                save_session(store, Some(sid));
            }
        }
        match ev.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for c in ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default() {
                    match c.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                            if !t.is_empty() {
                                say(&t);
                                crate::screen::note(store, &emp.id, pid, &t);
                                last_text = t;
                            }
                        }
                        Some("tool_use") => {
                            let label = describe(c.get("name").and_then(Value::as_str).unwrap_or(""), c.get("input").unwrap_or(&Value::Null));
                            store.log_activity(&emp.id, pid, "tool", &label);
                            store.set_runtime(&emp.id, EmpStatus::Working, short(&label, 120), None, None);
                            crate::screen::note(store, &emp.id, pid, &label);
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for c in ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default() {
                    if c.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let out = result_text(&c);
                        let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
                        let mut shown = lines.iter().take(4).map(|l| short(l, 160)).collect::<Vec<_>>().join("
");
                        if lines.len() > 4 {
                            shown.push_str(&format!("
… +{} dòng", lines.len() - 4));
                        }
                        store.log_activity(&emp.id, pid, "result", if shown.is_empty() { "(không có kết quả)".to_string() } else { shown });
                    }
                }
            }
            Some("result") => {
                result = Some(ev);
                break;
            }
            _ => {}
        }
    }
    *current().lock().unwrap() = None;
    let _ = std::fs::remove_file(&busy);
    // Reached only while this server is alive: the turn ended (done, stopped or failed), it was not cut off.
    let _ = std::fs::remove_file(&marker);
    if stopped.is_some() {
        let _ = child.kill().await;
    }
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.ok().and_then(Result::ok);
    let err = err_task.await.unwrap_or_default();
    let mins = started.elapsed().as_secs_f64() / 60.0;
    if let Some(why) = stopped {
        say(&format!("⏹ Đã dừng ({why}) sau {mins:.1} phút. Phần đã sửa vẫn nằm trong thư mục mã nguồn (chưa push nếu em chưa kịp push)."));
        return Ok(());
    }
    let Some(r) = result else {
        let tail: String = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(format!("Claude CLI dừng giữa chừng{}{}", status.map(|s| format!(" (mã {})", s.code().unwrap_or(-1))).unwrap_or_default(), if tail.is_empty() { String::new() } else { format!(":\n{tail}") }));
    };
    let inp = r.pointer("/usage/input_tokens").and_then(Value::as_u64).unwrap_or(0)
        + r.pointer("/usage/cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0)
        + r.pointer("/usage/cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let out = r.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0);
    store.add_usage(&emp.id, pid, inp, out);
    let final_text = r.get("result").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let failed = r.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let footer = format!("⏱ {mins:.1} phút");
    if failed {
        say(&format!("⚠️ Claude CLI báo lỗi: {}\n{footer}", short(if final_text.is_empty() { r.get("subtype").and_then(Value::as_str).unwrap_or("") } else { &final_text }, 1500)));
    } else if !final_text.is_empty() && final_text != last_text {
        say(&format!("{final_text}\n\n{footer}"));
    } else if last_text.is_empty() {
        say(&format!("✅ Xong. {footer}"));
    }
    // Otherwise the answer is already in the chat: no extra "done" message after it.
    Ok(())
}

/// One chat request through Codex CLI (`codex exec --json`, resuming the maintainer's session).
async fn run_codex(store: &S, emp: &Employee, pid: Option<&str>, dir: &Path, text: &str, session: Option<&str>, marker: &Path) -> Result<(), String> {
    let say = |t: &str| {
        store.post_message(pid, &emp.id, "chairman", t.to_string(), "chat");
    };
    let mut cmd = tokio::process::Command::new(codex_bin());
    cmd.arg("exec");
    if let Some(s) = session {
        cmd.args(["resume", s]);
    }
    cmd.args(["--json", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", "-"]);
    cmd.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    cmd.env_clear();
    for (k, v) in codex_setup(dir, &emp.name) {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn().map_err(|e| {
        let _ = std::fs::remove_file(marker);
        format!("Không chạy được Codex CLI: {e}")
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(text.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let busy = store.data_dir.join("maintainer.busy");
    let _ = std::fs::write(&busy, child.id().unwrap_or(0).to_string());
    let stop = CancellationToken::new();
    *current().lock().unwrap() = Some(stop.clone());
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });
    let started = std::time::Instant::now();
    let deadline = tokio::time::sleep(MAX_RUN);
    tokio::pin!(deadline);
    let mut stopped = None;
    let mut said_any = false;
    let mut failure: Option<String> = None;
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = stop.cancelled() => { stopped = Some("Chủ tịch bảo dừng"); break; }
            _ = &mut deadline => { stopped = Some("quá 60 phút"); break; }
        };
        let Ok(Some(line)) = line else { break };
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        let item = ev.get("item").cloned().unwrap_or(Value::Null);
        let g = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match (ev.get("type").and_then(Value::as_str).unwrap_or(""), item.get("type").and_then(Value::as_str).unwrap_or("")) {
            ("thread.started", _) => {
                if let Some(id) = ev.get("thread_id").and_then(Value::as_str) {
                    if session != Some(id) {
                        save_session(store, Some(id));
                    }
                }
            }
            ("item.completed", "agent_message") => {
                let t = g("text").trim().to_string();
                if !t.is_empty() {
                    say(&t);
                    crate::screen::note(store, &emp.id, pid, &t);
                    said_any = true;
                }
            }
            ("item.started", "command_execution") => {
                let label = format!("Bash({})", short(&g("command"), 160));
                store.log_activity(&emp.id, pid, "tool", &label);
                store.set_runtime(&emp.id, EmpStatus::Working, short(&label, 120), None, None);
                crate::screen::note(store, &emp.id, pid, &label);
            }
            ("item.completed", "command_execution") => {
                let out = g("aggregated_output");
                let rows: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
                let mut shown = rows.iter().take(4).map(|l| short(l, 160)).collect::<Vec<_>>().join("\n");
                if rows.len() > 4 {
                    shown.push_str(&format!("\n… +{} dòng", rows.len() - 4));
                }
                store.log_activity(&emp.id, pid, "result", if shown.is_empty() { "(không có kết quả)".to_string() } else { shown });
            }
            ("item.completed", "file_change") => {
                for c in item.get("changes").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let label = format!("Update({})", c.get("path").and_then(Value::as_str).unwrap_or(""));
                    store.log_activity(&emp.id, pid, "tool", &label);
                    store.set_runtime(&emp.id, EmpStatus::Working, short(&label, 120), None, None);
                }
            }
            ("item.started", "web_search") => store.log_activity(&emp.id, pid, "tool", format!("WebSearch({})", short(&g("query"), 60))),
            ("turn.completed", _) => {
                let u = |k: &str| ev.pointer(&format!("/usage/{k}")).and_then(Value::as_u64).unwrap_or(0);
                store.add_usage(&emp.id, pid, u("input_tokens"), u("output_tokens") + u("reasoning_output_tokens"));
            }
            ("turn.failed", _) | ("error", _) => {
                failure = ev.pointer("/error/message").or_else(|| ev.get("message")).and_then(Value::as_str).map(str::to_string);
            }
            _ => {}
        }
    }
    *current().lock().unwrap() = None;
    let _ = std::fs::remove_file(&busy);
    let _ = std::fs::remove_file(marker);
    if stopped.is_some() {
        let _ = child.kill().await;
    }
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.ok().and_then(Result::ok);
    let err = err_task.await.unwrap_or_default();
    let mins = started.elapsed().as_secs_f64() / 60.0;
    let footer = format!("⏱ {mins:.1} phút");
    if let Some(why) = stopped {
        say(&format!("⏹ Đã dừng ({why}) sau {mins:.1} phút. Phần đã sửa vẫn nằm trong thư mục mã nguồn (chưa push nếu em chưa kịp push)."));
        return Ok(());
    }
    if let Some(f) = failure {
        // A session Codex cannot open any more: start a fresh one next time.
        if session.is_some() && (f.contains("not found") || f.contains("No session")) {
            save_session(store, None);
        }
        say(&format!("⚠️ Codex CLI báo lỗi: {}\n{footer}", short(&f, 1500)));
        return Ok(());
    }
    if !status.is_some_and(|s| s.success()) && !said_any {
        let tail: String = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(format!("Codex CLI dừng giữa chừng{}{}", status.map(|s| format!(" (mã {})", s.code().unwrap_or(-1))).unwrap_or_default(), if tail.is_empty() { String::new() } else { format!(":\n{tail}") }));
    }
    if !said_any {
        say(&format!("✅ Xong. {footer}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_pins_the_new_message() {
        let p = super::prompt("sửa nút đăng nhập", None);
        assert!(p.ends_with("Tin nhắn của Chủ tịch:
sửa nút đăng nhập"));
        assert!(!p.contains("NGẮT"));
        let p = super::prompt("xin chào", Some("xem ảnh /data/uploads/chat/a.png"));
        assert!(p.contains("NGẮT GIỮA CHỪNG") && p.contains("xem ảnh") && p.ends_with("xin chào"));
    }

    #[test]
    fn labels_cli_actions() {
        assert_eq!(describe("Bash", &json!({ "command": "git push origin main" })), "Bash(git push origin main)");
        assert_eq!(describe("Edit", &json!({ "file_path": "web/src/App.tsx" })), "Update(web/src/App.tsx)");
        assert_eq!(result_text(&json!({ "content": [{ "type": "text", "text": "a
b" }] })), "a
b");
        assert!(rules(Path::new("/opt/src")).contains("git push origin main"));
        assert_eq!(model_name("ag/gemini-4-neon-xhigh(medium)"), "Gemini 4 Neon xhigh (medium)");
        assert_eq!(model_name("oc/deepseek-v4.1-flash-free"), "DeepSeek v4.1 flash");
        let tmp = std::env::temp_dir().join(format!("aico-jsonl-test-{}.jsonl", std::process::id()));
        std::fs::write(&tmp, "{\"ok\":1}\n{\"ok\":2}\n").unwrap();
        assert!(!jsonl_has_broken_line(&tmp));
        std::fs::write(&tmp, "{\"ok\":1}\n{\"broken\"\n").unwrap();
        assert!(jsonl_has_broken_line(&tmp));
        let _ = std::fs::remove_file(&tmp);
    }
}
