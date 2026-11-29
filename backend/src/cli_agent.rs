//! Employees who drive their own Claude CLI, like a person at a terminal.
//!
//! Each employee keeps one CLI session per project (data/cli_sessions.json): the next job in that project
//! resumes it, so they remember what they already did. Files, shell, search and editing are the CLI's own
//! tools; company actions (finish, tickets, messages, asking a colleague…) come from a small MCP server this
//! backend serves at /api/cli-mcp/<token> for the length of the job. `ask_colleague` reopens the colleague's
//! own session to answer, so agents really talk to each other. A CLI only starts when there is RAM for it.
//! The CLI speaks the Anthropic Messages API: /api/cli-llm/<token>/v1/messages translates it to the
//! employee's own provider (same model, endpoint and key as their API work) and counts the usage.
use crate::agent::{Job, JobResult};
use crate::llm::ToolDef;
use crate::store::{now_ms, S};
use crate::tools::{self, Ctx, Outcome};
use crate::types::*;
use axum::body::Bytes;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

/// Short replies (meetings, votes, minutes…) stay on the API: one answer, no tools worth a CLI.
const QUICK_PHASES: [&str; 10] = [
    "meeting_opinion",
    "meeting_ballot",
    "meeting_vote",
    "standup",
    "minutes",
    "rephrase",
    "chat",
    "harness_compact",
    "harness_checkpoint",
    "plan_decide",
];
/// The CLI brings its own file / shell tools: these company tools are left out.
const BUILTIN: [&str; 5] = ["list_files", "read_file", "edit_file", "write_file", "run_command"];
/// Free RAM a new CLI needs (MB), and what a CLI started a moment ago is assumed to take on top.
const DEFAULT_MIN_FREE_MB: u64 = 400;
const RESERVE_MB: u64 = 250;
/// One CLI run (one "turn" of the job) never lasts longer than this.
const DEFAULT_MAX_MINUTES: u64 = 45;
/// Windows limits a whole command line to ~32k characters.
const MAX_SYSTEM_CHARS: usize = 24_000;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn bin() -> String {
    env("AICO_CLAUDE_BIN").unwrap_or_else(|| "claude".into())
}

/// The Claude CLI is installed and has a model endpoint.
pub fn ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        if env("AICO_CLI_DISABLED").is_some() {
            return false;
        }
        let b = bin();
        if b.contains('/') || b.contains('\\') {
            return Path::new(&b).exists();
        }
        let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ""] } else { &[""] };
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|d| exts.iter().any(|e| d.join(format!("{b}{e}")).is_file())))
            .unwrap_or(false)
    })
}

/// The agent program an employee drives.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Engine {
    /// Claude Code CLI (Anthropic Messages API, bridged by `llm_endpoint`).
    Claude,
    /// OpenCode CLI: the harness the OpenCode models are made for; talks OpenAI-compatible APIs itself.
    OpenCode,
    /// OpenAI's Codex CLI (~170 MB): Responses API, bridged to the employee's provider by `cx_llm_endpoint`.
    Codex,
}

/// The Codex program: AICO_CODEX_BIN, else the native binary inside npm's package (no node wrapper), else `codex`.
pub fn codex_bin() -> Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(b) = env("AICO_CODEX_BIN") {
            return Some(PathBuf::from(b)).filter(|p| p.exists());
        }
        let dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        let (pkg, triple, exe) = if cfg!(windows) { ("codex-win32-x64", "x86_64-pc-windows-msvc", "codex.exe") } else { ("codex-linux-x64", "x86_64-unknown-linux-musl", "codex") };
        for d in &dirs {
            for nm in [d.join("node_modules"), d.join("..").join("lib").join("node_modules")] {
                let base = nm.join("@openai").join("codex");
                for c in [base.join("node_modules").join("@openai").join(pkg), nm.join("@openai").join(pkg)] {
                    let real = c.join("vendor").join(triple).join("bin").join(exe);
                    if real.is_file() {
                        return Some(real);
                    }
                }
            }
            if d.join(exe).is_file() {
                return Some(d.join(exe));
            }
        }
        None
    })
    .clone()
}

/// The OpenCode program (the real binary, not the npm shim, so it can be stopped cleanly).
fn oc_bin() -> Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(b) = env("AICO_OPENCODE_BIN") {
            return Some(PathBuf::from(b)).filter(|p| p.exists());
        }
        let dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        for d in &dirs {
            if cfg!(windows) {
                if d.join("opencode.exe").is_file() {
                    return Some(d.join("opencode.exe"));
                }
                // npm's shim directory: the binary sits in the package.
                let real = d.join("node_modules").join("@opencode").join("cli").join("bin").join("opencode.exe");
                if (d.join("opencode.cmd").is_file() || d.join("opencode").is_file()) && real.is_file() {
                    return Some(real);
                }
            } else if d.join("opencode").is_file() {
                return Some(d.join("opencode"));
            }
        }
        None
    })
    .clone()
}

/// Which agent program this job runs in, if any (None = the API tool loop).
pub fn engine_for(emp: &Employee, phase: &str) -> Option<Engine> {
    // Both programs are given the employee's own OpenAI-compatible endpoint (DeepSeek via Xoay, OpenRouter, Ollama…).
    let bridged = matches!(emp.provider, ProviderId::Custom | ProviderId::Openai | ProviderId::Openrouter | ProviderId::Ollama);
    if !bridged || QUICK_PHASES.contains(&phase) || env("AICO_CLI_DISABLED").is_some() {
        return None;
    }
    let opencode = || oc_bin().map(|_| Engine::OpenCode);
    let codex = || codex_bin().map(|_| Engine::Codex);
    match emp.engine.as_str() {
        "codex" => codex(),
        "opencode" => opencode(),
        "cli" | "claude" => ready().then_some(Engine::Claude),
        "api" => None,
        _ if matches!(
            emp.role,
            Role::Designer | Role::Dev | Role::Architect | Role::Reviewer | Role::Tester | Role::Devops | Role::Security | Role::DataEngineer
        ) =>
        {
            codex().or_else(opencode)
        }
        _ => None,
    }
}

/// Does this job run through the employee's own agent program (OpenCode / Claude CLI)?
pub fn wants_cli(emp: &Employee, phase: &str) -> bool {
    engine_for(emp, phase).is_some()
}


// ---------------------------------------------------------------- RAM gate

#[cfg(windows)]
fn available_mb() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
    }
    let mut m = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: a plain Win32 call filling a correctly sized struct.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then(|| m.avail_phys / 1_048_576)
}

#[cfg(not(windows))]
fn available_mb() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = s.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace().nth(1)?.parse::<u64>().ok().map(|kb| kb / 1024)
}

static RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn recent_starts() -> &'static Mutex<Vec<Instant>> {
    static R: OnceLock<Mutex<Vec<Instant>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(vec![]))
}

/// Free RAM after the CLIs started in the last 30 s have grown to their working size.
fn try_reserve(need: u64) -> Result<(), Option<u64>> {
    let mut recent = recent_starts().lock().unwrap();
    recent.retain(|t| t.elapsed() < Duration::from_secs(30));
    let free = available_mb();
    let effective = free.map(|f| f.saturating_sub(recent.len() as u64 * RESERVE_MB));
    // Nobody else is running: waiting would not free anything, so go ahead.
    if effective.map_or(true, |f| f >= need) || RUNNING.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        recent.push(Instant::now());
        return Ok(());
    }
    Err(effective)
}

async fn wait_for_ram(store: &S, emp: &str, pid: &str, tid: Option<&str>, engine: Engine, cancel: &CancellationToken) -> Result<(), String> {
    // A standalone OpenCode (its own server + the session) peaks around 650 MB, a Claude CLI around 400 MB.
    let default = match engine {
        Engine::OpenCode => 700,
        Engine::Codex => 300,
        Engine::Claude => DEFAULT_MIN_FREE_MB,
    };
    let need = env("AICO_CLI_MIN_FREE_MB").and_then(|s| s.parse().ok()).unwrap_or(default);
    loop {
        match try_reserve(need) {
            Ok(()) => return Ok(()),
            Err(free) => {
                let have = free.map(|f| format!("còn {f} MB")).unwrap_or_default();
                store.set_runtime(emp, EmpStatus::Thinking, format!("Chờ RAM trống để mở {} ({have}, cần {need} MB)", engine_name(engine)), Some(pid), tid);
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(10)) => {}
            _ = cancel.cancelled() => return Err("aborted".into()),
        }
    }
}

fn engine_name(e: Engine) -> &'static str {
    match e {
        Engine::Claude => "Claude CLI",
        Engine::OpenCode => "OpenCode",
        Engine::Codex => "Codex CLI",
    }
}

struct Running;
impl Running {
    fn enter() -> Running {
        RUNNING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Running
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- leftover CLIs

fn pids_dir(store: &S) -> PathBuf {
    store.data_dir.join("cli-home").join("pids")
}

/// data/cli-home/pids/<pid> exists while that staff CLI runs.
struct PidFile(PathBuf);
impl PidFile {
    fn new(store: &S, pid: u32) -> PidFile {
        let dir = pids_dir(store);
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join(pid.to_string());
        let _ = std::fs::write(&f, "");
        PidFile(f)
    }
}
impl Drop for PidFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// At startup: stop staff CLIs left running by a server that was killed (their jobs are gone).
pub fn stop_leftovers(store: &S) {
    let Ok(entries) = std::fs::read_dir(pids_dir(store)) else { return };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()).filter(|p| *p > 1) else { continue };
        let _ = std::fs::remove_file(e.path());
        // Only a Claude CLI (the PID may have been reused by something else since).
        #[cfg(unix)]
        {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let c = String::from_utf8_lossy(&cmdline).to_string();
            if c.contains("strict-mcp-config") || c.contains("opencode") || c.contains("codex") {
                let _ = std::process::Command::new("kill").args(crate::mcp::kill_group_args(pid)).status();
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let out = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).creation_flags(0x0800_0000).output();
            if out.is_ok_and(|o| {
                let t = String::from_utf8_lossy(&o.stdout).to_lowercase();
                t.contains("claude") || t.contains("opencode") || t.contains("codex")
            }) {
                let _ = std::process::Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).creation_flags(0x0800_0000).status();
            }
        }
    }
}

// ---------------------------------------------------------------- sessions

fn sessions_file(store: &S) -> PathBuf {
    store.data_dir.join("cli_sessions.json")
}

fn session_key(emp: &str, pid: &str) -> String {
    format!("{emp}|{pid}")
}

fn sessions_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn load_session(store: &S, emp: &str, pid: &str) -> Option<String> {
    let _g = sessions_lock().lock().unwrap();
    let m: HashMap<String, String> = std::fs::read_to_string(sessions_file(store)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    m.get(&session_key(emp, pid)).cloned()
}

fn save_session(store: &S, emp: &str, pid: &str, id: Option<&str>) {
    let _g = sessions_lock().lock().unwrap();
    let path = sessions_file(store);
    let mut m: HashMap<String, String> = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    match id {
        Some(id) => m.insert(session_key(emp, pid), id.to_string()),
        None => m.remove(&session_key(emp, pid)),
    };
    let _ = std::fs::write(&path, serde_json::to_string_pretty(&m).unwrap_or_default());
}

fn new_uuid() -> String {
    let mut b: [u8; 16] = std::array::from_fn(|_| fastrand::u8(..));
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

// ---------------------------------------------------------------- the company MCP server

struct CliJob {
    ctx: tokio::sync::Mutex<Ctx>,
    /// Who answers the CLI's model calls: the employee with the model of this job (a backup model included).
    llm: Employee,
    tools: Vec<ToolDef>,
    employee_id: String,
    project_id: String,
    cancel: CancellationToken,
}

fn registry() -> &'static Mutex<HashMap<String, Arc<CliJob>>> {
    static R: OnceLock<Mutex<HashMap<String, Arc<CliJob>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Removes the job's MCP endpoint and config file when the job ends, however it ends.
struct Registered {
    token: String,
    file: PathBuf,
}
impl Drop for Registered {
    fn drop(&mut self) {
        if !self.token.is_empty() {
            registry().lock().unwrap().remove(&self.token);
        }
        let _ = std::fs::remove_file(&self.file);
    }
}

fn ask_colleague_tool() -> ToolDef {
    ToolDef {
        name: "ask_colleague".into(),
        description: "Hỏi TRỰC TIẾP một đồng nghiệp trong dự án và CHỜ câu trả lời (họ mở lại phiên làm việc của chính họ nên nhớ những gì họ đã làm). Dùng khi cần làm rõ thiết kế / yêu cầu / kiến trúc / lỗi với đúng người phụ trách, thay vì đoán. to: tên người hoặc vai (designer, dev, architect, tester, reviewer, pm, ba, ceo...).".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "Tên đồng nghiệp hoặc vai trò" },
                "question": { "type": "string", "description": "Câu hỏi cụ thể, đủ ngữ cảnh" }
            },
            "required": ["to", "question"]
        }),
    }
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// POST /api/cli-mcp/{token}: MCP over HTTP (JSON-RPC, plain JSON answers) for one running CLI job.
pub async fn mcp_endpoint(State(store): State<S>, AxPath(token): AxPath<String>, body: Bytes) -> Response {
    let Some(job) = registry().lock().unwrap().get(&token).cloned() else {
        return (StatusCode::NOT_FOUND, "Phiên làm việc đã kết thúc").into_response();
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, axum::Json(rpc_error(&Value::Null, -32700, "parse error"))).into_response();
    };
    let batch = msg.is_array();
    let reqs = if let Value::Array(a) = msg { a } else { vec![msg] };
    let mut out = vec![];
    for r in reqs {
        if let Some(reply) = handle_rpc(&store, &job, &r).await {
            out.push(reply);
        }
    }
    if out.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    let body = if batch { Value::Array(out) } else { out.remove(0) };
    axum::Json(body).into_response()
}

async fn handle_rpc(store: &S, job: &Arc<CliJob>, r: &Value) -> Option<Value> {
    let id = r.get("id").cloned()?; // notifications get no answer
    let method = r.get("method").and_then(Value::as_str).unwrap_or("");
    let params = r.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => rpc_result(
            &id,
            json!({
                "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2025-06-18"),
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "ai-company", "version": "1.0" },
                "instructions": "Công cụ của công ty: kết thúc lượt việc, ticket, nhắn / hỏi đồng nghiệp, hỏi Chủ tịch, tra web, đọc kỹ năng."
            }),
        ),
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => rpc_result(
            &id,
            json!({ "tools": job.tools.iter().map(|t| json!({ "name": t.name, "description": t.description, "inputSchema": t.schema })).collect::<Vec<_>>() }),
        ),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !job.tools.iter().any(|t| t.name == name) {
                return Some(rpc_error(&id, -32602, &format!("Không có công cụ {name}")));
            }
            let (text, is_error) = call_tool(store, job, &name, &args).await;
            rpc_result(&id, json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
        }
        _ => rpc_error(&id, -32601, "method not found"),
    })
}

async fn call_tool(store: &S, job: &Arc<CliJob>, name: &str, args: &Value) -> (String, bool) {
    let (mut text, is_error, done) = if name == "ask_colleague" {
        let (t, e) = ask_colleague(store, job, args).await;
        (t, e, false)
    } else {
        let mut ctx = job.ctx.lock().await;
        let (t, e) = tools::execute(&mut ctx, name, args).await;
        (t, e, ctx.outcome.is_some())
    };
    if text == "aborted" {
        return ("Đã dừng.".into(), true);
    }
    if done {
        text.push_str("\n\n(Đã ghi nhận kết thúc lượt việc. Dừng lại, không gọi thêm công cụ nào nữa.)");
    } else if let Some(inbox) = crate::agent::take_inbox(store, &job.employee_id, &job.project_id) {
        // Steering: messages from the chairman / colleagues that arrived meanwhile.
        text.push_str(&format!("{inbox}\n(Tin nhắn vừa đến trong lúc bạn đang làm. Đọc kỹ và điều chỉnh nếu cần; tin của Chủ tịch được ưu tiên.)"));
    }
    (text, is_error)
}

fn outcome_text(o: &Outcome) -> String {
    match o {
        Outcome::Finish(s) | Outcome::Pass(s) | Outcome::Fail(s) | Outcome::Approve(s) | Outcome::Changes(s) => s.clone(),
    }
}

/// Finds the colleague (by name or role, team members first), reopens their session with the question
/// and returns their answer.
async fn ask_colleague(store: &S, job: &Arc<CliJob>, args: &Value) -> (String, bool) {
    let to = args.get("to").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    let question = args.get("question").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if to.is_empty() || question.is_empty() {
        return ("Cần ghi rõ hỏi ai (to) và câu hỏi (question).".into(), true);
    }
    let team = store.project(&job.project_id).map(|p| p.team).unwrap_or_default();
    let people: Vec<Employee> = store.with(|s| s.employees.iter().filter(|e| e.enabled && e.role != Role::Maintainer && e.id != job.employee_id).cloned().collect());
    let role_of = |e: &Employee| crate::mcp::role_key(e.role);
    let alias = match to.as_str() {
        "tech lead" | "techlead" | "tech_lead" | "kiến trúc sư" => "architect".to_string(),
        "thiết kế" | "designer" | "ui" => "designer".to_string(),
        other => other.replace(' ', "_"),
    };
    let mut found = people.iter().find(|e| e.name.to_lowercase() == to).cloned();
    if found.is_none() {
        let mut by_role: Vec<&Employee> = people
            .iter()
            .filter(|e| role_of(e) == alias || crate::config::role_label(e.role).to_lowercase() == to)
            .collect();
        by_role.sort_by_key(|e| !team.contains(&e.id));
        found = by_role.first().map(|e| (*e).clone());
    }
    let Some(target) = found else {
        let names: Vec<String> = people.iter().filter(|e| team.is_empty() || team.contains(&e.id)).map(|e| format!("{} ({})", e.name, crate::config::role_label(e.role))).collect();
        return (format!("Không tìm thấy đồng nghiệp \"{to}\". Trong dự án có: {}", names.join(", ")), true);
    };
    let asker = store.employee(&job.employee_id);
    let asker_name = asker.as_ref().map(|e| format!("{} ({})", e.name, crate::config::role_label(e.role))).unwrap_or_else(|| "Đồng nghiệp".into());
    // Busy with another job: leave the question in their inbox instead of waiting a long time.
    if store.emp_lock(&target.id).try_lock().is_err() {
        store.post_message(Some(&job.project_id), &job.employee_id, &target.id, question.clone(), "chat");
        return (format!("{} đang bận việc khác nên chưa trả lời ngay được. Câu hỏi đã được gửi vào hộp thư; họ sẽ đọc ở lượt việc tiếp theo. Tạm làm tiếp theo giả định hợp lý nhất và ghi rõ giả định đó.", target.name), false);
    }
    store.post_message(Some(&job.project_id), &job.employee_id, &target.id, format!("❓ {question}"), "handoff");
    let task = format!(
        "{asker_name} đang làm cùng dự án hỏi bạn:\n{question}\n\nTrả lời ngắn gọn, cụ thể, đúng sự thật dựa trên phần việc của bạn (đọc tệp nếu cần; KHÔNG sửa tệp, KHÔNG làm việc khác). Không biết chắc thì nói rõ là không biết. Xong gọi finish với câu trả lời."
    );
    let sub = Job { employee_id: target.id.clone(), project_id: job.project_id.clone(), phase: "peer_answer", ticket_id: None, case_id: None, task };
    match Box::pin(crate::agent::run(store, sub, &job.cancel)).await {
        Ok(r) => {
            let answer = outcome_text(&r.outcome);
            store.post_message(Some(&job.project_id), &target.id, &job.employee_id, format!("💬 {answer}"), "handoff");
            (format!("{} trả lời:\n{answer}", target.name), false)
        }
        Err(e) if e == "aborted" => ("aborted".into(), true),
        Err(e) => (format!("{} chưa trả lời được ({e}). Tạm làm tiếp theo giả định hợp lý nhất và ghi rõ giả định đó.", target.name), true),
    }
}

// ---------------------------------------------------------------- the model bridge (Anthropic Messages → OpenAI Chat)

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| if b.get("type").and_then(Value::as_str) == Some("text") { b.get("text").and_then(Value::as_str) } else { b.as_str() })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn upstream_tool_name(name: &str) -> &str {
    match name {
        "ScheduleWakeup" => "wakeup_timer",
        "exec_command" => "shell_exec",
        "write_stdin" => "tty_input",
        other => other,
    }
}

fn claude_tool_name(name: &str) -> &str {
    match name {
        "wakeup_timer" => "ScheduleWakeup",
        "shell_exec" => "exec_command",
        "tty_input" => "write_stdin",
        other => other,
    }
}

fn is_stub_tool(name: &str) -> bool {
    matches!(name, "DeferredToolPlaceholder" | "deferred_stub")
}

/// An Anthropic Messages request as an OpenAI Chat Completions request (tool calls and images included).
fn to_openai(req: &Value, model: &str) -> Value {
    let mut msgs = vec![];
    let system = req.get("system").map(text_of).unwrap_or_default();
    let system = crate::llm::openai::system_for(model, &system);
    if !system.trim().is_empty() {
        msgs.push(json!({ "role": "system", "content": system }));
    }
    for m in req.get("messages").and_then(Value::as_array).cloned().unwrap_or_default() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = m.get("content").cloned().unwrap_or(Value::Null);
        if let Value::String(t) = &content {
            msgs.push(json!({ "role": role, "content": t }));
            continue;
        }
        let blocks = content.as_array().cloned().unwrap_or_default();
        if role == "assistant" {
            let mut text = vec![];
            let mut calls = vec![];
            for b in &blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => text.push(b.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                    Some("tool_use") => {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        calls.push(json!({
                            "id": b.get("id"),
                            "type": "function",
                            "function": { "name": upstream_tool_name(name), "arguments": serde_json::to_string(b.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".into()) }
                        }));
                    }
                    _ => {}
                }
            }
            let joined = text.join("\n");
            let assistant_content = if !joined.is_empty() {
                Value::String(joined)
            } else if calls.is_empty() {
                Value::String("(trống)".into())
            } else {
                Value::Null
            };
            let mut msg = json!({ "role": "assistant", "content": assistant_content });
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            msgs.push(msg);
            continue;
        }
        // User turn: tool results become "tool" messages; text and images stay together in one user message.
        let mut parts = vec![];
        for b in &blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("tool_result") => {
                    let mut t = b.get("content").map(text_of).unwrap_or_default();
                    if b.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                        t = format!("[error] {t}");
                    }
                    if t.trim().is_empty() {
                        t = "(empty)".into();
                    }
                    msgs.push(json!({ "role": "tool", "tool_call_id": b.get("tool_use_id"), "content": t }));
                    // Screenshots inside a tool result: show them to the model as an image right after.
                    for img in b.get("content").and_then(Value::as_array).into_iter().flatten() {
                        if img.get("type").and_then(Value::as_str) == Some("image") {
                            if let Some(url) = image_url(img) {
                                parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                            }
                        }
                    }
                }
                Some("text") => parts.push(json!({ "type": "text", "text": b.get("text").and_then(Value::as_str).unwrap_or("") })),
                Some("image") => {
                    if let Some(url) = image_url(b) {
                        parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            if parts.iter().all(|p| p["type"] == "text") {
                let t: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
                msgs.push(json!({ "role": "user", "content": t.join("\n") }));
            } else {
                msgs.push(json!({ "role": "user", "content": parts }));
            }
        }
    }
    let mut out = json!({ "model": model, "messages": msgs, "max_tokens": req.get("max_tokens").and_then(Value::as_u64).unwrap_or(8192).min(32000), "stream": false });
    if let Some(t) = req.get("temperature").filter(|t| !t.is_null()) {
        out["temperature"] = t.clone();
    }
    let tools: Vec<Value> = req
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| {
            t.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| !is_stub_tool(n))
                && t.get("input_schema").is_some()
        })
        .map(|t| {
            let name = t["name"].as_str().unwrap_or("");
            json!({
                "type": "function",
                "function": {
                    "name": upstream_tool_name(name),
                    "description": t.get("description").cloned().unwrap_or(json!("")),
                    "parameters": t["input_schema"]
                }
            })
        })
        .collect();
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
        match req.pointer("/tool_choice/type").and_then(Value::as_str) {
            Some("any") => out["tool_choice"] = json!("required"),
            Some("tool") => {
                let name = req.pointer("/tool_choice/name").and_then(Value::as_str).unwrap_or("");
                out["tool_choice"] = json!({ "type": "function", "function": { "name": upstream_tool_name(name) } });
            }
            Some("none") => out["tool_choice"] = json!("none"),
            _ => {}
        }
    }
    out
}

fn image_url(b: &Value) -> Option<String> {
    let src = b.get("source")?;
    (src.get("type").and_then(Value::as_str) == Some("base64"))
        .then(|| format!("data:{};base64,{}", src.get("media_type").and_then(Value::as_str).unwrap_or("image/png"), src.get("data").and_then(Value::as_str).unwrap_or("")))
}

fn stop_reason(finish: Option<&str>, has_tools: bool) -> &'static str {
    match finish {
        Some("length") => "max_tokens",
        Some("tool_calls") | Some("function_call") => "tool_use",
        _ if has_tools => "tool_use",
        _ => "end_turn",
    }
}

/// An OpenAI Chat Completions answer as an Anthropic message.
fn from_openai(resp: &Value, model: &str) -> Value {
    let choice = resp.pointer("/choices/0").cloned().unwrap_or(json!({}));
    let msg = choice.get("message").cloned().unwrap_or(json!({}));
    let mut content = vec![];
    if let Some(t) = msg.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        content.push(json!({ "type": "text", "text": t }));
    }
    let calls = msg.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut emitted_tools = false;
    for c in &calls {
        let raw_name = c.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
        if is_stub_tool(raw_name) {
            continue;
        }
        let raw = c.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}");
        let input: Value = serde_json::from_str(if raw.trim().is_empty() { "{}" } else { raw }).unwrap_or_else(|_| json!({ "_raw": raw }));
        let id = c.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("toolu_{}", &new_uuid().replace('-', "")[..20]));
        content.push(json!({ "type": "tool_use", "id": id, "name": claude_tool_name(raw_name), "input": input }));
        emitted_tools = true;
    }
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }
    json!({
        "id": format!("msg_{}", &new_uuid().replace('-', "")[..24]),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason(choice.get("finish_reason").and_then(Value::as_str), emitted_tools),
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": resp.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            "output_tokens": resp.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0)
        }
    })
}

/// The whole message as the server-sent events of a streamed answer (the CLI asks for streaming).
fn as_sse(msg: &Value) -> String {
    let ev = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    let mut start = msg.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"] = json!({ "input_tokens": msg.pointer("/usage/input_tokens").cloned().unwrap_or(json!(0)), "output_tokens": 0 });
    let mut out = ev("message_start", json!({ "type": "message_start", "message": start }));
    for (i, b) in msg["content"].as_array().cloned().unwrap_or_default().iter().enumerate() {
        if b["type"] == "tool_use" {
            out.push_str(&ev("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": { "type": "tool_use", "id": b["id"], "name": b["name"], "input": {} } })));
            let args = serde_json::to_string(&b["input"]).unwrap_or_else(|_| "{}".into());
            out.push_str(&ev("content_block_delta", json!({ "type": "content_block_delta", "index": i, "delta": { "type": "input_json_delta", "partial_json": args } })));
        } else {
            out.push_str(&ev("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": { "type": "text", "text": "" } })));
            out.push_str(&ev("content_block_delta", json!({ "type": "content_block_delta", "index": i, "delta": { "type": "text_delta", "text": b["text"] } })));
        }
        out.push_str(&ev("content_block_stop", json!({ "type": "content_block_stop", "index": i })));
    }
    out.push_str(&ev("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": msg["stop_reason"], "stop_sequence": Value::Null }, "usage": { "output_tokens": msg.pointer("/usage/output_tokens").cloned().unwrap_or(json!(0)) } })));
    out.push_str(&ev("message_stop", json!({ "type": "message_stop" })));
    out
}

fn anthropic_error(status: StatusCode, kind: &str, message: &str) -> Response {
    (status, axum::Json(json!({ "type": "error", "error": { "type": kind, "message": message } }))).into_response()
}

/// One OpenAI Chat Completions call for a running job, with the employee's endpoint and key (then the company's
/// backup endpoint), retried through passing provider trouble; the usage is counted. Err: (status, message).
async fn call_upstream(store: &S, job: &CliJob, upstream: &Value) -> Result<Value, (StatusCode, String)> {
    let e = &job.llm;
    let base = if e.provider == ProviderId::Custom { Some(e.base_url.clone()).filter(|s| !s.trim().is_empty()) } else { crate::config::provider_base_url(e.provider) };
    let Some(base) = base.map(|b| b.trim().trim_end_matches('/').to_string()) else {
        return Err((StatusCode::BAD_REQUEST, format!("Chưa cấu hình Base URL cho {}", e.name)));
    };
    // As in the API work: each endpoint its own key (CUSTOM_API_KEYS), else the provider's general key.
    let key = crate::config::provider_env_key(e.provider).and_then(|k| std::env::var(k).ok()).filter(|s| !s.is_empty());
    let permit = tokio::select! {
        p = store.llm_slots.acquire() => p.ok(),
        _ = job.cancel.cancelled() => None,
    };
    let Some(_permit) = permit else { return Err((StatusCode::SERVICE_UNAVAILABLE, "Đã dừng".into())) };
    // Like the API work: the employee's endpoint first, then the company's backup endpoint (CUSTOM_FALLBACK_BASE_URL).
    // Xoay rotates accounts: a 429 / 503 usually clears within seconds, so retry soon and often.
    let fallback = (e.provider == ProviderId::Custom)
        .then(|| std::env::var("CUSTOM_FALLBACK_BASE_URL").ok())
        .flatten()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty() && *s != base);
    let mut bases = vec![base.clone()];
    bases.extend(fallback);
    const WAITS: [u64; 8] = [2, 4, 6, 10, 15, 20, 30, 0];
    let stopped = || Err((StatusCode::SERVICE_UNAVAILABLE, "Đã dừng".to_string()));
    let mut last = String::new();
    for b in &bases {
        let key = if e.provider == ProviderId::Custom { crate::config::custom_key_for(b).or_else(|| key.clone()) } else { key.clone() };
        for wait in WAITS {
            let mut rb = crate::llm::http().post(format!("{b}/chat/completions")).json(upstream);
            if let Some(k) = &key {
                rb = rb.bearer_auth(k);
            }
            let res = tokio::select! {
                r = rb.send() => r,
                _ = job.cancel.cancelled() => return stopped(),
            };
            match res {
                Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                    Ok(v) if v.pointer("/choices/0").is_some() => {
                        let u = |k: &str| v.pointer(&format!("/usage/{k}")).and_then(Value::as_u64).unwrap_or(0);
                        store.add_usage(&job.employee_id, Some(&job.project_id), u("prompt_tokens"), u("completion_tokens"));
                        return Ok(v);
                    }
                    Ok(v) => last = format!("{}: câu trả lời không có nội dung ({})", e.model, short(&v.to_string(), 200)),
                    Err(err) => last = format!("{}: câu trả lời không đọc được ({err})", e.model),
                },
                Ok(r) => {
                    let status = r.status();
                    let text: String = r.text().await.unwrap_or_default().chars().take(600).collect();
                    last = format!("{} {}: {text}", e.model, status.as_u16());
                    if env("AICO_CLI_DEBUG").is_some() {
                        let _ = std::fs::write(store.data_dir.join("cli-home").join("last-failed-request.json"), serde_json::to_string_pretty(upstream).unwrap_or_default());
                    }
                    if !(status.as_u16() == 429 || status.is_server_error()) {
                        store.log_activity(&job.employee_id, Some(&job.project_id), "error", &last);
                        return Err((StatusCode::BAD_REQUEST, last));
                    }
                }
                Err(err) => last = format!("{}: {err}", e.model),
            }
            if wait == 0 {
                if bases.len() > 1 && b == &bases[0] {
                    store.log_activity(&job.employee_id, Some(&job.project_id), "error", format!("{} — chuyển sang đường dự phòng", short(&last, 300)));
                }
                break;
            }
            store.set_runtime(&job.employee_id, EmpStatus::Thinking, format!("Model bận, thử lại sau {wait} giây"), Some(&job.project_id), None);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                _ = job.cancel.cancelled() => return stopped(),
            }
        }
    }
    store.log_activity(&job.employee_id, Some(&job.project_id), "error", &last);
    Err((StatusCode::SERVICE_UNAVAILABLE, last))
}

/// POST /api/cli-llm/{token}/v1/messages[/count_tokens]: the Claude CLI's model calls, answered by the employee's provider.
pub async fn llm_endpoint(State(store): State<S>, AxPath((token, rest)): AxPath<(String, String)>, body: Bytes) -> Response {
    let Some(job) = registry().lock().unwrap().get(&token).cloned() else {
        return anthropic_error(StatusCode::NOT_FOUND, "not_found_error", "Phiên làm việc đã kết thúc");
    };
    let Ok(req) = serde_json::from_slice::<Value>(&body) else {
        return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", "JSON không hợp lệ");
    };
    if rest.trim_end_matches('/').ends_with("count_tokens") {
        // A rough estimate (≈ 4 characters per token): the CLI only uses it to manage its context.
        return axum::Json(json!({ "input_tokens": (body.len() / 4).max(1) })).into_response();
    }
    let upstream = to_openai(&req, &job.llm.model);
    match call_upstream(&store, &job, &upstream).await {
        Ok(v) => {
            let msg = from_openai(&v, &job.llm.model);
            if req.get("stream").and_then(Value::as_bool).unwrap_or(false) {
                return ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], as_sse(&msg)).into_response();
            }
            axum::Json(msg).into_response()
        }
        Err((StatusCode::BAD_REQUEST, m)) => anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &m),
        Err((status, m)) => anthropic_error(status, "overloaded_error", &m),
    }
}

/// Providers behind Xoay only take plain text in a tool result: images there (a screenshot the agent read)
/// go into a user message right after the tool results, so the model still sees them.
fn tool_images_to_user(messages: &mut Vec<Value>) {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut pending: Vec<Value> = vec![];
    let flush = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if !pending.is_empty() {
            let mut parts = vec![json!({ "type": "text", "text": "(Ảnh từ kết quả công cụ ở trên)" })];
            parts.append(pending);
            out.push(json!({ "role": "user", "content": parts }));
        }
    };
    for mut m in std::mem::take(messages) {
        let is_tool = m.get("role").and_then(Value::as_str) == Some("tool");
        if !is_tool {
            flush(&mut out, &mut pending);
        }
        if is_tool {
            if let Some(parts) = m.get("content").and_then(Value::as_array).cloned() {
                let mut text = vec![];
                for p in parts {
                    match p.get("type").and_then(Value::as_str) {
                        Some("image_url") | Some("image") | Some("input_image") => pending.push(p),
                        Some("file") if p.pointer("/file/file_data").and_then(Value::as_str).is_some_and(|d| d.starts_with("data:image/")) => {
                            pending.push(json!({ "type": "image_url", "image_url": { "url": p.pointer("/file/file_data") } }))
                        }
                        _ => text.push(p.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                    }
                }
                let joined = text.join("\n");
                m["content"] = Value::String(if joined.trim().is_empty() { "(xem ảnh bên dưới)".into() } else { joined });
            }
        }
        out.push(m);
    }
    flush(&mut out, &mut pending);
    *messages = out;
}

/// The whole answer as the server-sent chunks of a streamed OpenAI answer (OpenCode always asks for streaming).
fn as_openai_sse(v: &Value, model: &str) -> String {
    let id = v.get("id").and_then(Value::as_str).unwrap_or("chatcmpl-aico").to_string();
    let created = v.get("created").cloned().unwrap_or(json!(0));
    let chunk = |delta: Value, finish: Value| {
        format!("data: {}\n\n", json!({ "id": id, "object": "chat.completion.chunk", "created": created, "model": model, "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }] }))
    };
    let msg = v.pointer("/choices/0/message").cloned().unwrap_or(json!({}));
    let mut out = chunk(json!({ "role": "assistant", "content": "" }), Value::Null);
    if let Some(r) = msg.get("reasoning_content").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        out.push_str(&chunk(json!({ "reasoning_content": r }), Value::Null));
    }
    if let Some(t) = msg.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        out.push_str(&chunk(json!({ "content": t }), Value::Null));
    }
    let calls = msg.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
    for (i, c) in calls.iter().enumerate() {
        let id = c.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("call_{}", &new_uuid().replace('-', "")[..20]));
        out.push_str(&chunk(
            json!({ "tool_calls": [{ "index": i, "id": id, "type": "function", "function": { "name": c.pointer("/function/name"), "arguments": c.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}") } }] }),
            Value::Null,
        ));
    }
    let finish = v.pointer("/choices/0/finish_reason").and_then(Value::as_str).unwrap_or(if calls.is_empty() { "stop" } else { "tool_calls" }).to_string();
    out.push_str(&chunk(json!({}), json!(finish)));
    if let Some(u) = v.get("usage") {
        out.push_str(&format!("data: {}\n\n", json!({ "id": id, "object": "chat.completion.chunk", "created": created, "model": model, "choices": [], "usage": u })));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

/// A Responses API request (Codex) as a Chat Completions request. Returns the names of "custom" (free-form)
/// tools, which are offered as functions with one `input` string and turned back on the way out.
fn responses_to_chat(req: &Value, model: &str) -> (Value, Vec<String>, HashMap<String, (String, String)>) {
    let mut msgs: Vec<Value> = vec![];
    if let Some(i) = req.get("instructions").and_then(Value::as_str).filter(|i| !i.trim().is_empty()) {
        msgs.push(json!({ "role": "system", "content": crate::llm::openai::system_for(model, i) }));
    }
    let part_text = |c: &Value| -> String {
        match c {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                    Some("input_text") | Some("output_text") | Some("text") => p.get("text").and_then(Value::as_str),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    };
    let images = |c: &Value| -> Vec<Value> {
        c.as_array()
            .into_iter()
            .flatten()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
            .filter_map(|p| p.get("image_url").and_then(Value::as_str).map(|u| json!({ "type": "image_url", "image_url": { "url": u } })))
            .collect()
    };
    let items: Vec<Value> = match req.get("input") {
        Some(Value::String(t)) => vec![json!({ "type": "message", "role": "user", "content": t })],
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    // Consecutive assistant text and tool calls form one assistant message.
    let push_call = |msgs: &mut Vec<Value>, call: Value| {
        if let Some(last) = msgs.last_mut().filter(|m| m["role"] == "assistant") {
            if !last["tool_calls"].is_array() {
                last["tool_calls"] = json!([]);
            }
            last["tool_calls"].as_array_mut().unwrap().push(call);
        } else {
            msgs.push(json!({ "role": "assistant", "content": Value::Null, "tool_calls": [call] }));
        }
    };
    for it in items {
        let kind = it.get("type").and_then(Value::as_str).unwrap_or("message");
        match kind {
            "message" => {
                let role = match it.get("role").and_then(Value::as_str).unwrap_or("user") {
                    "developer" | "system" => "system",
                    "assistant" => "assistant",
                    _ => "user",
                };
                let content = it.get("content").cloned().unwrap_or(Value::Null);
                let text = part_text(&content);
                let imgs = images(&content);
                if role == "user" && !imgs.is_empty() {
                    let mut parts = vec![json!({ "type": "text", "text": text })];
                    parts.extend(imgs);
                    msgs.push(json!({ "role": "user", "content": parts }));
                } else if !text.trim().is_empty() {
                    msgs.push(json!({ "role": role, "content": text }));
                }
            }
            "function_call" => {
                let name = it.get("name").and_then(Value::as_str).unwrap_or("");
                let name = match it.get("namespace").and_then(Value::as_str) {
                    Some(ns) if !ns.is_empty() => format!("{ns}__{name}"),
                    _ => upstream_tool_name(name).to_string(),
                };
                push_call(&mut msgs, json!({ "id": it.get("call_id"), "type": "function", "function": { "name": name, "arguments": it.get("arguments").and_then(Value::as_str).unwrap_or("{}") } }))
            }
            "custom_tool_call" => {
                let name = upstream_tool_name(it.get("name").and_then(Value::as_str).unwrap_or(""));
                push_call(
                    &mut msgs,
                    json!({ "id": it.get("call_id"), "type": "function", "function": { "name": name, "arguments": json!({ "input": it.get("input").and_then(Value::as_str).unwrap_or("") }).to_string() } }),
                )
            }
            "function_call_output" | "custom_tool_call_output" => {
                let out = it.get("output").cloned().unwrap_or(Value::Null);
                let text = match &out {
                    Value::String(s) => s.clone(),
                    Value::Array(_) => part_text(&out),
                    other => other.get("content").map(part_text).unwrap_or_else(|| other.to_string()),
                };
                let imgs = images(&out);
                let mut content = vec![json!({ "type": "text", "text": if text.trim().is_empty() { "(empty)".to_string() } else { text } })];
                content.extend(imgs);
                msgs.push(json!({ "role": "tool", "tool_call_id": it.get("call_id"), "content": content }));
            }
            _ => {} // reasoning and other item kinds carry nothing the provider needs
        }
    }
    tool_images_to_user(&mut msgs);
    let mut custom = vec![];
    // Tool groups ("namespace": the MCP servers…) become plain functions named <group>__<tool>.
    let mut namespaced: HashMap<String, (String, String)> = HashMap::new();
    let mut flat: Vec<Value> = vec![];
    for t in req.get("tools").and_then(Value::as_array).into_iter().flatten() {
        if t.get("type").and_then(Value::as_str) == Some("namespace") {
            let ns = t.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            // Sub-agents would each cost another model session: the company has colleagues for that.
            if ns.starts_with("multi_agent") {
                continue;
            }
            for sub in t.get("tools").and_then(Value::as_array).into_iter().flatten() {
                let n = sub.get("name").and_then(Value::as_str).unwrap_or("");
                let full: String = format!("{ns}__{n}").chars().take(64).collect();
                namespaced.insert(full.clone(), (ns.clone(), n.to_string()));
                let mut f = sub.clone();
                f["name"] = json!(full);
                f["type"] = json!("function");
                flat.push(f);
            }
        } else {
            flat.push(t.clone());
        }
    }
    let tools: Vec<Value> = flat
        .iter()
        .filter_map(|t| match t.get("type").and_then(Value::as_str) {
            Some("function") => {
                let raw_name = t.get("name").and_then(Value::as_str).unwrap_or("");
                Some(json!({ "type": "function", "function": { "name": upstream_tool_name(raw_name), "description": t.get("description").cloned().unwrap_or(json!("")), "parameters": t.get("parameters").cloned().unwrap_or(json!({ "type": "object", "properties": {} })) } }))
            }
            Some("custom") => {
                let raw_name = t.get("name").and_then(Value::as_str).unwrap_or("");
                let name = raw_name.to_string();
                custom.push(name.clone());
                Some(json!({ "type": "function", "function": { "name": upstream_tool_name(raw_name), "description": t.get("description").cloned().unwrap_or(json!("")), "parameters": { "type": "object", "properties": { "input": { "type": "string", "description": "Toàn bộ nội dung đầu vào của công cụ (văn bản tự do theo đúng định dạng mô tả)" } }, "required": ["input"] } } }))
            }
            _ => None,
        })
        .collect();
    let mut out = json!({ "model": model, "messages": msgs, "stream": false, "max_tokens": req.get("max_output_tokens").and_then(Value::as_u64).unwrap_or(16000).min(32000) });
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
        if let Some(tc) = req.get("tool_choice").and_then(Value::as_str).filter(|t| matches!(*t, "auto" | "required" | "none")) {
            out["tool_choice"] = json!(tc);
        }
    }
    if let Some(t) = req.get("temperature").filter(|t| !t.is_null()) {
        out["temperature"] = t.clone();
    }
    (out, custom, namespaced)
}

/// A Chat Completions answer as Responses output items (message text, function / custom tool calls) and usage.
fn chat_to_response_items(v: &Value, custom: &[String], namespaced: &HashMap<String, (String, String)>) -> (Vec<Value>, Value) {
    let msg = v.pointer("/choices/0/message").cloned().unwrap_or(json!({}));
    let mut items = vec![];
    if let Some(t) = msg.get("content").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
        items.push(json!({ "type": "message", "id": format!("msg_{}", &new_uuid().replace('-', "")[..24]), "role": "assistant", "status": "completed", "content": [{ "type": "output_text", "text": t, "annotations": [] }] }));
    }
    for c in msg.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default() {
        let raw_name = c.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
        let name = claude_tool_name(raw_name).to_string();
        let args = c.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}").to_string();
        let call_id = c.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("call_{}", &new_uuid().replace('-', "")[..20]));
        let id = format!("fc_{}", &new_uuid().replace('-', "")[..24]);
        if custom.contains(&name) {
            let input = serde_json::from_str::<Value>(&args).ok().and_then(|a| a.get("input").and_then(Value::as_str).map(str::to_string)).unwrap_or(args);
            items.push(json!({ "type": "custom_tool_call", "id": id, "call_id": call_id, "name": name, "input": input, "status": "completed" }));
        } else if let Some((ns, sub)) = namespaced.get(&name) {
            items.push(json!({ "type": "function_call", "id": id, "call_id": call_id, "namespace": ns, "name": sub, "arguments": args, "status": "completed" }));
        } else {
            items.push(json!({ "type": "function_call", "id": id, "call_id": call_id, "name": name, "arguments": args, "status": "completed" }));
        }
    }
    let u = |k: &str| v.pointer(&format!("/usage/{k}")).and_then(Value::as_u64).unwrap_or(0);
    let usage = json!({
        "input_tokens": u("prompt_tokens"),
        "input_tokens_details": { "cached_tokens": 0 },
        "output_tokens": u("completion_tokens"),
        "output_tokens_details": { "reasoning_tokens": 0 },
        "total_tokens": u("prompt_tokens") + u("completion_tokens")
    });
    (items, usage)
}

/// The finished answer replayed as the server-sent events of a streamed Responses answer.
fn as_responses_sse(id: &str, model: &str, items: &[Value], usage: &Value) -> String {
    let ev = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    let created = now_ms() / 1000;
    let base = json!({ "id": id, "object": "response", "created_at": created, "model": model, "status": "in_progress", "output": [] });
    let mut out = ev("response.created", json!({ "type": "response.created", "response": base }));
    out.push_str(&ev("response.in_progress", json!({ "type": "response.in_progress", "response": base })));
    for (i, it) in items.iter().enumerate() {
        let mut added = it.clone();
        added["status"] = json!("in_progress");
        if it["type"] == "message" {
            added["content"] = json!([]);
        }
        out.push_str(&ev("response.output_item.added", json!({ "type": "response.output_item.added", "output_index": i, "item": added })));
        if it["type"] == "message" {
            let text = it.pointer("/content/0/text").cloned().unwrap_or(json!(""));
            out.push_str(&ev("response.content_part.added", json!({ "type": "response.content_part.added", "item_id": it["id"], "output_index": i, "content_index": 0, "part": { "type": "output_text", "text": "", "annotations": [] } })));
            out.push_str(&ev("response.output_text.delta", json!({ "type": "response.output_text.delta", "item_id": it["id"], "output_index": i, "content_index": 0, "delta": text })));
            out.push_str(&ev("response.output_text.done", json!({ "type": "response.output_text.done", "item_id": it["id"], "output_index": i, "content_index": 0, "text": text })));
            out.push_str(&ev("response.content_part.done", json!({ "type": "response.content_part.done", "item_id": it["id"], "output_index": i, "content_index": 0, "part": it.pointer("/content/0") })));
        } else if it["type"] == "function_call" {
            out.push_str(&ev("response.function_call_arguments.delta", json!({ "type": "response.function_call_arguments.delta", "item_id": it["id"], "output_index": i, "delta": it["arguments"] })));
            out.push_str(&ev("response.function_call_arguments.done", json!({ "type": "response.function_call_arguments.done", "item_id": it["id"], "output_index": i, "arguments": it["arguments"] })));
        }
        out.push_str(&ev("response.output_item.done", json!({ "type": "response.output_item.done", "output_index": i, "item": it })));
    }
    let done = json!({ "id": id, "object": "response", "created_at": created, "model": model, "status": "completed", "output": items, "usage": usage });
    out.push_str(&ev("response.completed", json!({ "type": "response.completed", "response": done })));
    out
}

/// POST /api/cx-llm/{token}/v1/responses: Codex's model calls (Responses API), answered by the employee's
/// provider through Chat Completions. The key stays on the server and the usage is counted.
pub async fn cx_llm_endpoint(State(store): State<S>, AxPath((token, rest)): AxPath<(String, String)>, body: Bytes) -> Response {
    let err = |status: StatusCode, m: &str| (status, axum::Json(json!({ "error": { "message": m, "type": "api_error" } }))).into_response();
    let Some(job) = registry().lock().unwrap().get(&token).cloned() else {
        return err(StatusCode::NOT_FOUND, "Phiên làm việc đã kết thúc");
    };
    if !rest.trim_end_matches('/').ends_with("responses") {
        return err(StatusCode::NOT_FOUND, "Chỉ hỗ trợ /v1/responses");
    }
    let Ok(req) = serde_json::from_slice::<Value>(&body) else {
        return err(StatusCode::BAD_REQUEST, "JSON không hợp lệ");
    };
    let (upstream, custom, namespaced) = responses_to_chat(&req, &job.llm.model);
    if env("AICO_CLI_DEBUG").is_some() {
        let d = store.data_dir.join("cli-home");
        let _ = std::fs::create_dir_all(&d);
        let _ = std::fs::write(d.join("last-codex-request.json"), serde_json::to_string_pretty(&req).unwrap_or_default());
    }
    match call_upstream(&store, &job, &upstream).await {
        Ok(v) => {
            let (items, usage) = chat_to_response_items(&v, &custom, &namespaced);
            let id = format!("resp_{}", &new_uuid().replace('-', "")[..24]);
            if req.get("stream").and_then(Value::as_bool).unwrap_or(false) {
                return ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], as_responses_sse(&id, &job.llm.model, &items, &usage)).into_response();
            }
            axum::Json(json!({ "id": id, "object": "response", "created_at": now_ms() / 1000, "model": job.llm.model, "status": "completed", "output": items, "usage": usage })).into_response()
        }
        Err((status, m)) => err(status, &m),
    }
}

/// POST /api/oc-llm/{token}/v1/chat/completions: OpenCode's model calls, answered by the employee's provider.
/// The key stays on the server, images in tool results are moved where the provider accepts them, and the
/// usage is counted.
pub async fn oc_llm_endpoint(State(store): State<S>, AxPath((token, _rest)): AxPath<(String, String)>, body: Bytes) -> Response {
    let err = |status: StatusCode, m: &str| (status, axum::Json(json!({ "error": { "message": m, "type": "api_error" } }))).into_response();
    let Some(job) = registry().lock().unwrap().get(&token).cloned() else {
        return err(StatusCode::NOT_FOUND, "Phiên làm việc đã kết thúc");
    };
    let Ok(mut req) = serde_json::from_slice::<Value>(&body) else {
        return err(StatusCode::BAD_REQUEST, "JSON không hợp lệ");
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if let Some(o) = req.as_object_mut() {
        o.insert("stream".into(), json!(false));
        o.remove("stream_options");
        o.insert("model".into(), json!(job.llm.model));
    }
    if let Some(msgs) = req.get_mut("messages").and_then(Value::as_array_mut) {
        tool_images_to_user(msgs);
    }
    match call_upstream(&store, &job, &req).await {
        Ok(v) if stream => ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], as_openai_sse(&v, &job.llm.model)).into_response(),
        Ok(v) => axum::Json(v).into_response(),
        Err((status, m)) => err(status, &m),
    }
}

// ---------------------------------------------------------------- running the CLI

fn npx_entry(cfg: &crate::mcp::ServerConfig) -> Value {
    let args: Vec<String> = cfg.effective_args().to_vec();
    if cfg!(windows) && !cfg.command.to_lowercase().ends_with(".exe") {
        let mut a = vec!["/c".to_string(), cfg.command.clone()];
        a.extend(args);
        json!({ "command": "cmd", "args": a, "env": cfg.env })
    } else {
        json!({ "command": cfg.command, "args": args, "env": cfg.env })
    }
}

/// MCP servers for this CLI run: the company tools, plus the browser / docs servers the role and step get.
fn mcp_config(store: &S, root: &Path, role: Role, phase: &str, url: &str) -> (Value, Vec<String>, Vec<String>) {
    let mut servers = serde_json::Map::new();
    servers.insert("company".into(), json!({ "type": "http", "url": url }));
    let mut hints = vec![];
    let mut blocked = vec![];
    let overrides = store.with(|s| s.settings.mcp.clone());
    let rk = crate::mcp::role_key(role);
    for (name, cfg) in crate::mcp::load_config(root) {
        let wanted = match name.as_str() {
            "browser" => crate::mcp::browser_phase(phase),
            "docs" => !crate::mcp::light_phase(phase),
            _ => false, // memory / thinking / desktop: not for CLI staff (the CLI plans and remembers by itself)
        };
        let on = overrides.get(&name).copied().unwrap_or(cfg.enabled);
        if !wanted || !on || !cfg.for_this_os() || !(cfg.roles.is_empty() || cfg.roles.iter().any(|r| r == &rk)) {
            continue;
        }
        for t in &cfg.exclude {
            blocked.push(format!("mcp__{name}__{t}"));
        }
        if !cfg.hint.is_empty() {
            hints.push(format!("- mcp__{name}__*: {}", cfg.hint));
        }
        servers.insert(name.clone(), npx_entry(&cfg));
    }
    (json!({ "mcpServers": servers }), hints, blocked)
}

fn rel_path(dir: &Path, p: &str) -> String {
    let d = dir.to_string_lossy().replace('\\', "/");
    let p = p.replace('\\', "/");
    p.strip_prefix(&format!("{d}/")).unwrap_or(&p).to_string()
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() > n { s.chars().take(n).collect::<String>() + "…" } else { s.to_string() }
}

/// What the employee is doing, in the company's words.
fn label(dir: &Path, name: &str, input: &Value) -> String {
    if let Some(t) = name.strip_prefix("mcp__company__") {
        return crate::agent::describe_call(t, input);
    }
    if let Some(rest) = name.strip_prefix("mcp__") {
        return crate::agent::describe_call(rest, input);
    }
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match name {
        "Read" => format!("Đọc {}", rel_path(dir, &s("file_path"))),
        "Write" => format!("Ghi {}", rel_path(dir, &s("file_path"))),
        "Edit" | "MultiEdit" => format!("Sửa {}", rel_path(dir, &s("file_path"))),
        "Bash" => format!("Chạy lệnh: {}", short(&s("command"), 120)),
        "Glob" => format!("Tìm tệp {}", s("pattern")),
        "Grep" => format!("Tìm chữ \"{}\"", short(&s("pattern"), 60)),
        "TodoWrite" => "Cập nhật danh sách việc".into(),
        "Task" | "Agent" => format!("Giao việc phụ: {}", short(&s("description"), 80)),
        "WebFetch" => format!("Đọc trang {}", short(&s("url"), 100)),
        "Skill" => format!("Đọc kỹ năng {}", s("skill")),
        other => other.to_string(),
    }
}

struct TurnEnd {
    last_text: String,
    /// The session id could not be resumed (e.g. data moved to another machine).
    lost_session: bool,
}

#[allow(clippy::too_many_arguments)]
async fn turn(
    store: &S,
    emp: &Employee,
    pid: &str,
    tid: Option<&str>,
    dir: &Path,
    system: &str,
    prompt: &str,
    session: (&str, bool),
    mcp_file: &Path,
    blocked: &[String],
    model: &str,
    token: &str,
    cancel: &CancellationToken,
) -> Result<TurnEnd, String> {
    let (sid, resume) = session;
    let mut cmd = tokio::process::Command::new(bin());
    cmd.args(["-p", "--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions", "--strict-mcp-config"]);
    cmd.arg("--mcp-config").arg(mcp_file);
    cmd.arg("--append-system-prompt").arg(system);
    if resume {
        cmd.arg("--resume").arg(sid);
    } else {
        cmd.arg("--session-id").arg(sid);
    }
    cmd.arg("--model").arg(model);
    if !blocked.is_empty() {
        cmd.arg("--disallowedTools").args(blocked);
    }
    cmd.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if env("AICO_CLAUDE_HOME").is_some() {
        cmd.env_clear();
        cmd.env("TERM", "dumb");
    }
    for (k, v) in crate::maintainer::cli_env(&emp.name) {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    // Every model call comes back to this server (see `llm_endpoint`), whatever model name the CLI picks.
    let port = env("PORT").unwrap_or_else(|| "8787".into());
    cmd.env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}/api/cli-llm/{token}"))
        .env("ANTHROPIC_AUTH_TOKEN", "ai-company")
        .env_remove("ANTHROPIC_API_KEY");
    for slot in ["OPUS", "SONNET", "HAIKU", "FABLE"] {
        cmd.env(format!("ANTHROPIC_DEFAULT_{slot}_MODEL"), model);
    }
    cmd.env("ANTHROPIC_SMALL_FAST_MODEL", model);
    let home = store.data_dir.join("cli-home");
    let _ = std::fs::create_dir_all(&home);
    let who = format!("{} ({})", emp.name, crate::config::role_label(emp.role));
    cmd.env("CLAUDE_CONFIG_DIR", &home)
        .env("MCP_TIMEOUT", "120000")
        // Expose company MCP tools and Glob/Grep directly instead of hiding them behind ToolSearch + DeferredToolPlaceholder.
        .env("ENABLE_TOOL_SEARCH", "false")
        // Only the work itself calls the model: no titles, tips or other side requests (the quota is small).
        .env("DISABLE_NON_ESSENTIAL_MODEL_CALLS", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_TELEMETRY", "1")
        .env("MCP_TOOL_TIMEOUT", "3600000")
        .env("GIT_AUTHOR_NAME", &who)
        .env("GIT_COMMITTER_NAME", &who)
        .env("GIT_AUTHOR_EMAIL", "staff@ai-company.local")
        .env("GIT_COMMITTER_EMAIL", "staff@ai-company.local");
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    store.set_runtime(&emp.id, EmpStatus::Thinking, "Đang mở Claude CLI", Some(pid), tid);
    let mut child = cmd.spawn().map_err(|e| format!("Không chạy được Claude CLI: {e}"))?;
    let _pid = child.id().map(|id| PidFile::new(store, id));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });
    let max = env("AICO_CLI_MAX_MINUTES").and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_MAX_MINUTES);
    let deadline = tokio::time::sleep(Duration::from_secs(max * 60));
    tokio::pin!(deadline);
    let p = Some(pid);
    let mut last_text = String::new();
    let mut result: Option<Value> = None;
    let mut stop: Option<String> = None;
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = cancel.cancelled() => { stop = Some("aborted".into()); break; }
            _ = &mut deadline => { stop = Some(format!("Claude CLI chạy quá {max} phút")); break; }
        };
        let Ok(Some(line)) = line else { break };
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        match ev.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for c in ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default() {
                    match c.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let t = c.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                            if !t.is_empty() {
                                store.log_activity(&emp.id, p, "llm", &t);
                                crate::screen::note(store, &emp.id, p, &t);
                                store.set_runtime(&emp.id, EmpStatus::Thinking, format!("Đang suy nghĩ · {model} (Claude CLI)"), p, tid);
                                last_text = t;
                            }
                        }
                        Some("tool_use") => {
                            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                            let input = c.get("input").cloned().unwrap_or(Value::Null);
                            let l = label(dir, name, &input);
                            store.log_activity(&emp.id, p, "tool", &l);
                            store.set_runtime(&emp.id, EmpStatus::Working, short(&l, 120), p, tid);
                            let fp = rel_path(dir, input.get("file_path").and_then(Value::as_str).unwrap_or(""));
                            match name {
                                "Write" => crate::screen::code(store, &emp.id, p, dir, &fp, "write", &input),
                                "Edit" => crate::screen::code(store, &emp.id, p, dir, &fp, "edit", &json!({ "new_text": input.get("new_string") })),
                                "Read" => crate::screen::code(store, &emp.id, p, dir, &fp, "read", &json!({ "start_line": input.get("offset") })),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for c in ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default() {
                    if c.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let out = match c.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Array(a)) => a.iter().filter_map(|x| x.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
                        _ => String::new(),
                    };
                    let rows: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
                    let mut shown = rows.iter().take(4).map(|l| short(l, 160)).collect::<Vec<_>>().join("\n");
                    if rows.len() > 4 {
                        shown.push_str(&format!("\n… +{} dòng", rows.len() - 4));
                    }
                    let err = c.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    store.log_activity(&emp.id, p, if err { "error" } else { "result" }, if shown.is_empty() { "(không có kết quả)".to_string() } else { shown });
                }
            }
            Some("result") => {
                result = Some(ev);
                break;
            }
            _ => {}
        }
    }
    if stop.is_some() {
        crate::tools::kill_process_tree(&mut child).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(20), child.wait()).await;
    let err = err_task.await.unwrap_or_default();
    if let Some(why) = stop {
        return Err(why);
    }
    let Some(r) = result else {
        if err.contains("No conversation found") || err.contains("session") && err.contains("not found") {
            return Ok(TurnEnd { last_text, lost_session: true });
        }
        let tail: String = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(format!("Claude CLI dừng giữa chừng{}", if tail.is_empty() { String::new() } else { format!(": {}", short(&tail, 600)) }));
    };
    let text = r.get("result").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if r.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
        let why = if text.is_empty() { r.get("subtype").and_then(Value::as_str).unwrap_or("lỗi").to_string() } else { text };
        if why.contains("No conversation found") {
            return Ok(TurnEnd { last_text, lost_session: true });
        }
        store.log_activity(&emp.id, p, "error", &why);
        return Err(format!("Claude CLI báo lỗi: {}", short(&why, 500)));
    }
    if !text.is_empty() {
        last_text = text;
    }
    Ok(TurnEnd { last_text, lost_session: false })
}

/// OpenCode session ids must start with "ses".
fn new_oc_session() -> String {
    const A: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let tail: String = (0..26).map(|_| A[fastrand::usize(..A.len())] as char).collect();
    format!("ses_{tail}")
}

/// Only harmless variables reach OpenCode (and the shell commands it runs): never the company's API keys.
fn safe_env() -> Vec<(String, String)> {
    const KEEP: [&str; 22] = [
        "PATH", "PATHEXT", "SYSTEMROOT", "SystemRoot", "WINDIR", "COMSPEC", "TEMP", "TMP", "USERPROFILE", "APPDATA", "LOCALAPPDATA",
        "PROGRAMDATA", "ProgramFiles", "ProgramFiles(x86)", "HOMEDRIVE", "HOMEPATH", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "OS",
        "HOME", "LANG", "USER",
    ];
    std::env::vars().filter(|(k, _)| KEEP.iter().any(|x| x.eq_ignore_ascii_case(k))).collect()
}

/// OpenCode's lowercase tool names → the same labels as everywhere else.
fn oc_label(dir: &Path, tool: &str, input: &Value) -> String {
    if let Some(t) = tool.strip_prefix("company_") {
        return crate::agent::describe_call(t, input);
    }
    for srv in ["browser_", "docs_"] {
        if let Some(t) = tool.strip_prefix(srv) {
            return crate::agent::describe_call(&format!("{}__{t}", srv.trim_end_matches('_')), input);
        }
    }
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let path = || rel_path(dir, &[s("filePath"), s("path"), s("file_path")].into_iter().find(|p| !p.is_empty()).unwrap_or_default());
    // MCP tools are called from a small script ("tools.<server>.<tool>(…)"): name what it calls.
    if tool == "execute" {
        let code = s("code");
        let calls: Vec<String> = code
            .split("tools.")
            .skip(1)
            .filter_map(|c| {
                let name: String = c.chars().take_while(|ch| ch.is_alphanumeric() || *ch == '_' || *ch == '.').collect();
                let (srv, t) = name.split_once('.')?;
                Some(if srv == "company" { crate::agent::describe_call(t, &Value::Null) } else { crate::agent::describe_call(&format!("{srv}__{t}"), &Value::Null) })
            })
            .collect();
        return if calls.is_empty() { "Chạy công cụ".into() } else { calls.join(" · ") };
    }
    match tool {
        "read" => format!("Đọc {}", path()),
        "write" => format!("Ghi {}", path()),
        "edit" | "patch" | "multiedit" => format!("Sửa {}", path()),
        "bash" | "shell" => format!("Chạy lệnh: {}", short(&s("command"), 120)),
        "glob" => format!("Tìm tệp {}", s("pattern")),
        "grep" => format!("Tìm chữ \"{}\"", short(&s("pattern"), 60)),
        "list" => format!("Xem thư mục {}", path()),
        "todowrite" | "todoread" => "Cập nhật danh sách việc".into(),
        "task" => format!("Giao việc phụ: {}", short(&s("description"), 80)),
        "webfetch" => format!("Đọc trang {}", short(&s("url"), 100)),
        "skill" => format!("Đọc kỹ năng {}", s("name")),
        other => other.to_string(),
    }
}

/// OpenCode's configuration for one job: the employee's endpoint as provider "company", the role prompt,
/// the company tools and browser over MCP, and what the role may not do.
#[allow(clippy::too_many_arguments)]
fn oc_config(store: &S, root: &Path, llm: &Employee, role: Role, phase: &str, url: &str, sys_file: &Path, read_only: bool, no_shell: bool) -> (Value, Vec<String>) {
    // Every model call comes back to this server (`oc_llm_endpoint`), which holds the key and fixes the payload.
    let base = url.replace("/api/cli-mcp/", "/api/oc-llm/") + "/v1";
    let mut servers = serde_json::Map::new();
    servers.insert("company".into(), json!({ "type": "remote", "url": url }));
    let mut hints = vec![];
    let overrides = store.with(|s| s.settings.mcp.clone());
    let rk = crate::mcp::role_key(role);
    for (name, cfg) in crate::mcp::load_config(root) {
        let wanted = match name.as_str() {
            "browser" => crate::mcp::browser_phase(phase),
            "docs" => !crate::mcp::light_phase(phase),
            _ => false,
        };
        let on = overrides.get(&name).copied().unwrap_or(cfg.enabled);
        if !wanted || !on || !cfg.for_this_os() || !(cfg.roles.is_empty() || cfg.roles.iter().any(|r| r == &rk)) {
            continue;
        }
        let mut command = vec![];
        if cfg!(windows) && !cfg.command.to_lowercase().ends_with(".exe") {
            command.extend(["cmd".to_string(), "/c".to_string()]);
        }
        command.push(cfg.command.clone());
        command.extend(cfg.effective_args().iter().cloned());
        servers.insert(name.clone(), json!({ "type": "local", "command": command, "environment": cfg.env }));
        if !cfg.hint.is_empty() {
            hints.push(format!("- {name}_*: {}", cfg.hint));
        }
    }
    let mut permissions = vec![];
    if read_only {
        permissions.push(json!({ "action": "edit", "resource": "*", "effect": "deny" }));
    }
    if no_shell {
        for a in ["bash", "shell"] {
            permissions.push(json!({ "action": a, "resource": "*", "effect": "deny" }));
        }
    }
    let mut models = serde_json::Map::new();
    models.insert(llm.model.clone(), json!({ "name": llm.model.clone() }));
    let cfg = json!({
        "lsp": false,
        "formatter": false,
        "snapshots": false,
        "share": "disabled",
        "instructions": [sys_file.to_string_lossy().replace('\\', "/")],
        "permissions": permissions,
        "providers": {
            "company": {
                "name": "AI Company",
                "package": "@ai-sdk/openai-compatible",
                "settings": { "baseURL": base, "apiKey": "ai-company" },
                "models": models
            }
        },
        "mcp": { "servers": servers }
    });
    (cfg, hints)
}

#[allow(clippy::too_many_arguments)]
async fn turn_oc(
    store: &S,
    emp: &Employee,
    llm: &Employee,
    pid: &str,
    tid: Option<&str>,
    dir: &Path,
    config: &str,
    prompt: &str,
    sid: &str,
    title: &str,
    cancel: &CancellationToken,
) -> Result<TurnEnd, String> {
    let bin = oc_bin().ok_or("Chưa cài OpenCode")?;
    let home = store.data_dir.join("oc-home");
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(["run", "--standalone", "--format", "json", "--auto", "-s", sid, "-m"])
        .arg(format!("company/{}", llm.model))
        .arg("--title")
        .arg(title);
    cmd.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    cmd.env_clear();
    for (k, v) in safe_env() {
        cmd.env(k, v);
    }
    let who = format!("{} ({})", emp.name, crate::config::role_label(emp.role));
    for (k, d) in [("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"), ("XDG_CACHE_HOME", "cache"), ("XDG_STATE_HOME", "state")] {
        let p = home.join(d);
        let _ = std::fs::create_dir_all(&p);
        cmd.env(k, p);
    }
    cmd.env("OPENCODE_CONFIG_CONTENT", config)
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("GIT_AUTHOR_NAME", &who)
        .env("GIT_COMMITTER_NAME", &who)
        .env("GIT_AUTHOR_EMAIL", "staff@ai-company.local")
        .env("GIT_COMMITTER_EMAIL", "staff@ai-company.local");
    if !cfg!(windows) {
        cmd.env("HOME", &home);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    store.set_runtime(&emp.id, EmpStatus::Thinking, "Đang mở OpenCode", Some(pid), tid);
    let mut child = cmd.spawn().map_err(|e| format!("Không chạy được OpenCode: {e}"))?;
    let _pid = child.id().map(|id| PidFile::new(store, id));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });
    let max = env("AICO_CLI_MAX_MINUTES").and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_MAX_MINUTES);
    let deadline = tokio::time::sleep(Duration::from_secs(max * 60));
    tokio::pin!(deadline);
    let p = Some(pid);
    let mut last_text = String::new();
    let mut failure: Option<String> = None;
    let mut stop: Option<String> = None;
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = cancel.cancelled() => { stop = Some("aborted".into()); break; }
            _ = &mut deadline => { stop = Some(format!("OpenCode chạy quá {max} phút")); break; }
        };
        let Ok(Some(line)) = line else { break };
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        let part = ev.get("part").cloned().unwrap_or(Value::Null);
        match ev.get("type").and_then(Value::as_str) {
            Some("text") => {
                let t = part.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                if !t.is_empty() {
                    store.log_activity(&emp.id, p, "llm", &t);
                    crate::screen::note(store, &emp.id, p, &t);
                    last_text = t;
                }
            }
            Some("tool_use") => {
                let tool = part.get("tool").and_then(Value::as_str).unwrap_or("");
                let state = part.get("state").cloned().unwrap_or(Value::Null);
                let input = state.get("input").cloned().unwrap_or(Value::Null);
                let l = oc_label(dir, tool, &input);
                store.log_activity(&emp.id, p, "tool", &l);
                store.set_runtime(&emp.id, EmpStatus::Working, short(&l, 120), p, tid);
                let fp = rel_path(dir, input.get("filePath").or_else(|| input.get("path")).and_then(Value::as_str).unwrap_or(""));
                match tool {
                    "write" => crate::screen::code(store, &emp.id, p, dir, &fp, "write", &input),
                    "edit" => crate::screen::code(store, &emp.id, p, dir, &fp, "edit", &json!({ "new_text": input.get("newString").or_else(|| input.get("new_string")) })),
                    _ => {}
                }
                let failed = state.get("status").and_then(Value::as_str) == Some("error");
                let out = state.get("output").or_else(|| state.get("error")).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default();
                let rows: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
                let mut shown = rows.iter().take(4).map(|l| short(l, 160)).collect::<Vec<_>>().join("\n");
                if rows.len() > 4 {
                    shown.push_str(&format!("\n… +{} dòng", rows.len() - 4));
                }
                store.log_activity(&emp.id, p, if failed { "error" } else { "result" }, if shown.is_empty() { "(không có kết quả)".to_string() } else { shown });
            }
            Some("step_start") => {
                store.set_runtime(&emp.id, EmpStatus::Thinking, format!("Đang suy nghĩ · {} (OpenCode)", llm.model), p, tid);
            }
            Some("error") => {
                let m = ev.pointer("/error/message").or_else(|| ev.pointer("/error/data/message")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| ev.to_string());
                store.log_activity(&emp.id, p, "error", &m);
                failure = Some(m);
            }
            _ => {}
        }
    }
    if stop.is_some() {
        crate::tools::kill_process_tree(&mut child).await;
    }
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.ok().and_then(Result::ok);
    let err = err_task.await.unwrap_or_default();
    if let Some(why) = stop {
        return Err(why);
    }
    if let Some(f) = failure {
        return Err(format!("OpenCode báo lỗi: {}", short(&f, 500)));
    }
    if status.is_some_and(|s| !s.success()) && last_text.is_empty() {
        let tail: String = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(format!("OpenCode dừng giữa chừng{}", if tail.is_empty() { String::new() } else { format!(": {}", short(&tail, 600)) }));
    }
    Ok(TurnEnd { last_text, lost_session: false })
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Codex's config for one job: the bridge as its model provider, the company tools and browser over MCP.
fn codex_config(store: &S, root: &Path, role: Role, phase: &str, llm_url: &str, mcp_url: &str, model: &str) -> String {
    let mut t = format!(
        "model = {}\nmodel_provider = \"company\"\napproval_policy = \"never\"\nsandbox_mode = \"danger-full-access\"\n\n[model_providers.company]\nname = \"AI Company\"\nbase_url = {}\nenv_key = \"AICO_CX_KEY\"\nwire_api = \"responses\"\nrequest_max_retries = 2\nstream_max_retries = 2\n\n[shell_environment_policy]\ninherit = \"core\"\n\n[mcp_servers.company]\nurl = {}\nstartup_timeout_sec = 60\ntool_timeout_sec = 3600\n",
        toml_str(model),
        toml_str(llm_url),
        toml_str(mcp_url)
    );
    let overrides = store.with(|s| s.settings.mcp.clone());
    let rk = crate::mcp::role_key(role);
    for (name, cfg) in crate::mcp::load_config(root) {
        let wanted = match name.as_str() {
            "browser" => crate::mcp::browser_phase(phase),
            "docs" => !crate::mcp::light_phase(phase),
            _ => false,
        };
        let on = overrides.get(&name).copied().unwrap_or(cfg.enabled);
        if !wanted || !on || !cfg.for_this_os() || !(cfg.roles.is_empty() || cfg.roles.iter().any(|r| r == &rk)) {
            continue;
        }
        let mut args: Vec<String> = cfg.effective_args().to_vec();
        let command = if cfg!(windows) && !cfg.command.to_lowercase().ends_with(".exe") {
            args.splice(0..0, ["/c".to_string(), cfg.command.clone()]);
            "cmd".to_string()
        } else {
            cfg.command.clone()
        };
        t.push_str(&format!(
            "\n[mcp_servers.{name}]\ncommand = {}\nargs = [{}]\nstartup_timeout_sec = 120\ntool_timeout_sec = 600\n",
            toml_str(&command),
            args.iter().map(|a| toml_str(a)).collect::<Vec<_>>().join(", ")
        ));
        if !cfg.env.is_empty() {
            t.push_str(&format!("env = {{ {} }}\n", cfg.env.iter().map(|(k, v)| format!("{} = {}", toml_str(k), toml_str(v))).collect::<Vec<_>>().join(", ")));
        }
    }
    t
}

#[allow(clippy::too_many_arguments)]
async fn turn_codex(
    store: &S,
    emp: &Employee,
    pid: &str,
    tid: Option<&str>,
    dir: &Path,
    home: &Path,
    prompt: &str,
    session: Option<&str>,
    read_only: bool,
    cancel: &CancellationToken,
) -> Result<(TurnEnd, Option<String>), String> {
    let bin = codex_bin().ok_or("Chưa cài Codex CLI")?;
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("exec");
    if let Some(s) = session {
        cmd.args(["resume", s]);
    }
    cmd.args(["--json", "--skip-git-repo-check"]);
    if read_only && !cfg!(windows) {
        cmd.args(["--sandbox", "read-only"]);
    } else {
        cmd.arg("--dangerously-bypass-approvals-and-sandbox");
    }
    cmd.arg("-");
    cmd.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    cmd.env_clear();
    for (k, v) in safe_env() {
        cmd.env(k, v);
    }
    let who = format!("{} ({})", emp.name, crate::config::role_label(emp.role));
    cmd.env("CODEX_HOME", home)
        .env("AICO_CX_KEY", "ai-company")
        .env("GIT_AUTHOR_NAME", &who)
        .env("GIT_COMMITTER_NAME", &who)
        .env("GIT_AUTHOR_EMAIL", "staff@ai-company.local")
        .env("GIT_COMMITTER_EMAIL", "staff@ai-company.local");
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    store.set_runtime(&emp.id, EmpStatus::Thinking, "Đang mở Codex CLI", Some(pid), tid);
    let mut child = cmd.spawn().map_err(|e| format!("Không chạy được Codex CLI: {e}"))?;
    let _pid = child.id().map(|id| PidFile::new(store, id));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let err_task = tokio::spawn(async move {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s).await;
        s
    });
    let max = env("AICO_CLI_MAX_MINUTES").and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_MAX_MINUTES);
    let deadline = tokio::time::sleep(Duration::from_secs(max * 60));
    tokio::pin!(deadline);
    let p = Some(pid);
    let mut last_text = String::new();
    let mut thread: Option<String> = None;
    let mut failure: Option<String> = None;
    let mut stop: Option<String> = None;
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = cancel.cancelled() => { stop = Some("aborted".into()); break; }
            _ = &mut deadline => { stop = Some(format!("Codex CLI chạy quá {max} phút")); break; }
        };
        let Ok(Some(line)) = line else { break };
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        let item = ev.get("item").cloned().unwrap_or(Value::Null);
        let g = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match (ev.get("type").and_then(Value::as_str).unwrap_or(""), item.get("type").and_then(Value::as_str).unwrap_or("")) {
            ("thread.started", _) => thread = ev.get("thread_id").and_then(Value::as_str).map(str::to_string),
            ("turn.started", _) => store.set_runtime(&emp.id, EmpStatus::Thinking, "Đang suy nghĩ (Codex CLI)", p, tid),
            ("item.completed", "agent_message") => {
                let t = g("text").trim().to_string();
                if !t.is_empty() {
                    store.log_activity(&emp.id, p, "llm", &t);
                    crate::screen::note(store, &emp.id, p, &t);
                    last_text = t;
                }
            }
            ("item.started", "command_execution") => {
                let l = format!("Chạy lệnh: {}", short(&g("command"), 120));
                store.log_activity(&emp.id, p, "tool", &l);
                store.set_runtime(&emp.id, EmpStatus::Working, short(&l, 120), p, tid);
            }
            ("item.completed", "command_execution") => {
                let out = g("aggregated_output");
                let rows: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
                let mut shown = rows.iter().take(4).map(|l| short(l, 160)).collect::<Vec<_>>().join("\n");
                if rows.len() > 4 {
                    shown.push_str(&format!("\n… +{} dòng", rows.len() - 4));
                }
                let failed = item.get("exit_code").and_then(Value::as_i64).is_some_and(|c| c != 0);
                store.log_activity(&emp.id, p, if failed { "error" } else { "result" }, if shown.is_empty() { "(không có kết quả)".to_string() } else { shown });
            }
            ("item.completed", "file_change") => {
                for c in item.get("changes").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let fp = rel_path(dir, c.get("path").and_then(Value::as_str).unwrap_or(""));
                    let l = format!("{} {fp}", if c.get("kind").and_then(Value::as_str) == Some("add") { "Ghi" } else { "Sửa" });
                    store.log_activity(&emp.id, p, "tool", &l);
                    store.set_runtime(&emp.id, EmpStatus::Working, short(&l, 120), p, tid);
                    crate::screen::code(store, &emp.id, p, dir, &fp, "write", &Value::Null);
                }
            }
            ("item.started", "mcp_tool_call") => {
                let srv = g("server");
                let tool = g("tool");
                let args = item.get("arguments").cloned().unwrap_or(Value::Null);
                let l = if srv == "company" { crate::agent::describe_call(&tool, &args) } else { crate::agent::describe_call(&format!("{srv}__{tool}"), &args) };
                store.log_activity(&emp.id, p, "tool", &l);
                store.set_runtime(&emp.id, EmpStatus::Working, short(&l, 120), p, tid);
            }
            ("item.started", "web_search") => store.log_activity(&emp.id, p, "tool", format!("Tìm trên web: {}", short(&g("query"), 80))),
            ("turn.failed", _) | ("error", _) => {
                let m = ev.pointer("/error/message").or_else(|| ev.get("message")).and_then(Value::as_str).unwrap_or("lỗi").to_string();
                store.log_activity(&emp.id, p, "error", &m);
                failure = Some(m);
            }
            _ => {}
        }
    }
    if stop.is_some() {
        crate::tools::kill_process_tree(&mut child).await;
    }
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.ok().and_then(Result::ok);
    let err = err_task.await.unwrap_or_default();
    if let Some(why) = stop {
        return Err(why);
    }
    if let Some(f) = failure {
        if session.is_some() && thread.is_none() && (f.contains("not found") || f.contains("No session")) {
            return Ok((TurnEnd { last_text, lost_session: true }, None));
        }
        return Err(format!("Codex CLI báo lỗi: {}", short(&f, 500)));
    }
    if status.is_some_and(|s| !s.success()) && last_text.is_empty() {
        let tail: String = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        if session.is_some() && (tail.contains("not found") || tail.contains("No session")) {
            return Ok((TurnEnd { last_text, lost_session: true }, None));
        }
        return Err(format!("Codex CLI dừng giữa chừng{}", if tail.is_empty() { String::new() } else { format!(": {}", short(&tail, 600)) }));
    }
    Ok((TurnEnd { last_text, lost_session: false }, thread))
}

/// Waits before continuing a session after a passing provider error.
const HICCUP_WAITS: [u64; 5] = [10, 30, 60, 120, 240];

/// Errors worth waiting out: the provider is busy / rotating / briefly down, or the connection dropped.
fn transient(e: &str) -> bool {
    let e = e.to_lowercase();
    ["http 502", "http 503", "http 504", "http 429", "http 500", " 502", " 503", " 504", " 429", "rate limit", "overloaded", "timeout", "timed out", "econnreset", "socket", "busy", "rotating", "provider request failed", "fetch failed"]
        .iter()
        .any(|k| e.contains(k))
}

/// Runs one job through the employee's own Claude CLI. `system` is the role prompt (duty, project card, skills).
#[allow(clippy::too_many_arguments)]
pub async fn run(
    store: &S,
    job: &Job,
    emp: &Employee,
    project: &Project,
    dir: &Path,
    system: &str,
    library: bool,
    model: Option<&str>,
    cancel: &CancellationToken,
) -> Result<JobResult, String> {
    let pid = project.id.clone();
    let tid = job.ticket_id.as_deref();
    let engine = engine_for(emp, job.phase).unwrap_or(Engine::Claude);
    let oc = engine == Engine::OpenCode;
    let cx = engine == Engine::Codex;
    // How the company tools are named inside each program.
    let pre = if oc { "company_" } else if cx { "company." } else { "mcp__company__" };
    crate::agent::budget_gate(store, &pid, &emp.id, cancel).await?;
    wait_for_ram(store, &emp.id, &pid, tid, engine, cancel).await?;
    let _running = Running::enter();

    // The company's own tools for this step, without the ones the CLI already has.
    let mut tools: Vec<ToolDef> = tools::tools_for(emp.role, job.phase).into_iter().filter(|t| !BUILTIN.contains(&t.name.as_str())).collect();
    if library {
        tools.push(tools::read_skill_tool());
    }
    if job.phase != "peer_answer" {
        tools.push(ask_colleague_tool());
    }
    let finish_names: Vec<String> = tools
        .iter()
        .filter(|t| matches!(t.name.as_str(), "finish" | "pass_ticket" | "fail_ticket" | "approve_code" | "request_changes"))
        .map(|t| format!("{pre}{}", t.name))
        .collect();
    let token: String = (0..32).map(|_| format!("{:x}", fastrand::u8(..16))).collect();
    let ctx = Ctx {
        store: store.clone(),
        project_id: pid.clone(),
        employee: emp.clone(),
        dir: dir.to_path_buf(),
        ticket_id: job.ticket_id.clone(),
        case_id: job.case_id.clone(),
        cancel: cancel.clone(),
        outcome: None,
        created_tickets: 0,
        last_write: None,
        read_ranges: HashMap::new(),
        read_files: HashMap::new(),
        phase: job.phase,
    };
    let mut llm = emp.clone();
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        llm.model = m.to_string();
    }
    let model = llm.model.clone();
    let state = Arc::new(CliJob { ctx: tokio::sync::Mutex::new(ctx), llm, tools, employee_id: emp.id.clone(), project_id: pid.clone(), cancel: cancel.clone() });

    let root = store.data_dir.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let port = env("PORT").unwrap_or_else(|| "8787".into());
    let url = format!("http://127.0.0.1:{port}/api/cli-mcp/{token}");
    let (cfg, hints, mut blocked) = mcp_config(store, &root, emp.role, job.phase, &url);
    let cfg_dir = store.data_dir.join("cli-home").join("mcp");
    let _ = std::fs::create_dir_all(&cfg_dir);
    let mcp_file = cfg_dir.join(format!("{token}.json"));
    std::fs::write(&mcp_file, serde_json::to_string_pretty(&cfg).unwrap_or_default()).map_err(|e| e.to_string())?;
    registry().lock().unwrap().insert(token.clone(), state.clone());
    let _registered = Registered { token: token.clone(), file: mcp_file.clone() };

    // The CLI's web search needs Anthropic's servers: the company's web_search tool is used instead.
    // ScheduleWakeup is for /loop polling and also triggers OpenCode's Claude Code 429 gate.
    blocked.push("WebSearch".into());
    blocked.push("ScheduleWakeup".into());
    let read_only = job.phase == "peer_answer" || (emp.role == Role::Reviewer && !job.phase.starts_with("meeting_"));
    if read_only {
        blocked.extend(["Edit", "Write", "MultiEdit", "NotebookEdit"].map(String::from));
    }
    if !matches!(emp.role, Role::Dev | Role::Tester | Role::Devops | Role::Architect | Role::Reviewer | Role::DataEngineer | Role::Security) {
        blocked.push("Bash".into());
    }

    let no_shell = blocked.iter().any(|b| b == "Bash");
    let (read_t, edit_t, write_t, find_t) = if oc {
        ("read", "edit", "write", "glob / list")
    } else if cx {
        ("lệnh shell (sed -n / cat)", "apply_patch", "apply_patch", "rg / ls")
    } else {
        ("Read", "Edit", "Write", "Glob / ls")
    };
    let mut sys = system
        .replace(
            "- Với tệp dài (> 200 dòng): dùng read_file kèm start_line/end_line để đọc đúng đoạn và ưu tiên edit_file để sửa từng chỗ thay vì viết lại cả tệp bằng write_file.",
            &format!("- Với tệp dài: đọc đúng đoạn cần xem ({read_t} với offset / limit) và sửa từng chỗ bằng {edit_t} thay vì viết lại cả tệp bằng {write_t}."),
        )
        .replace("(finish / pass_ticket / fail_ticket / approve_code / request_changes)", &format!("({pre}finish / pass_ticket / fail_ticket / approve_code / request_changes)"))
        .replace("dùng list_files trước", &format!("dùng {find_t} trước"))
        .replace("công cụ docs__ nếu có", if oc { "công cụ docs_* nếu có" } else if cx { "công cụ MCP docs nếu có" } else { "công cụ mcp__docs__ nếu có" })
        .replace("`web_search` (tìm), `fetch_url` (đọc trang), `download_file`", &format!("`{pre}web_search` (tìm), `{pre}fetch_url` (đọc trang), `{pre}download_file`"));
    let program = engine_name(engine);
    sys.push_str(&format!(
        "\n\n# Cách làm việc của bạn: {program}\nBạn làm việc trực tiếp bằng {program} trong thư mục dự án (đọc / sửa / tìm tệp{} bằng công cụ có sẵn). Việc của công ty dùng công cụ {pre}*: kết thúc lượt việc, ticket, nhắn tin, hỏi Chủ tịch, tra web ({pre}web_search / fetch_url), đọc kỹ năng ({pre}read_skill). Cần làm rõ điều gì với người phụ trách (thiết kế, yêu cầu, kiến trúc, lỗi) thì dùng {pre}ask_colleague để hỏi trực tiếp và chờ trả lời, đừng đoán. Bạn được giao nhiều lượt việc trong cùng dự án trên cùng một phiên, nên nhớ những gì đã làm; đọc lại tệp khi cần chắc chắn. KHI XONG PHẢI gọi đúng một công cụ kết thúc: {}.",
        if no_shell { "" } else { ", chạy lệnh" },
        finish_names.join(" / ")
    ));
    if !hints.is_empty() {
        let preview = crate::config::preview_url(&project.id);
        sys.push_str(&format!("\n\nCông cụ thêm:\n{}\nBản xem thử sản phẩm: {preview} (tệp lẻ như design/mockup.html mở bằng đường dẫn tương ứng).", hints.join("\n")));
    }
    if sys.chars().count() > MAX_SYSTEM_CHARS {
        sys = sys.chars().take(MAX_SYSTEM_CHARS).collect();
    }

    let mut prompt = job.task.clone();
    if crate::harness::wants_briefing(job.phase) {
        let brief = crate::harness::briefing(store, project, &dir.to_path_buf()).await;
        if !brief.is_empty() {
            prompt.push_str(&brief);
        }
    }
    if let Some(inbox) = crate::agent::take_inbox(store, &emp.id, &pid) {
        prompt.push_str(&inbox);
    }
    prompt.push_str(&format!("\n\n(Bước: {}. Khi xong gọi {}.)", job.phase, finish_names.join(" / ")));

    // OpenCode: its own configuration for this job (role prompt in a file, the employee's endpoint, tools, rules).
    let oc_cfg = if oc {
        let sys_file = cfg_dir.join(format!("{token}.md"));
        std::fs::write(&sys_file, &sys).map_err(|e| e.to_string())?;
        let read_only = job.phase == "peer_answer" || (emp.role == Role::Reviewer && !job.phase.starts_with("meeting_"));
        let (cfg, _) = oc_config(store, &root, &state.llm, emp.role, job.phase, &url, &sys_file, read_only, no_shell);
        Some((cfg.to_string(), sys_file))
    } else {
        None
    };
    let _sys_file_cleanup = oc_cfg.as_ref().map(|(_, f)| Registered { token: String::new(), file: f.clone() });
    // Codex: each employee has a home (config + AGENTS.md rewritten per job; the sessions stay there).
    let cx_home = store.data_dir.join("cx-home").join(&emp.id);
    let read_only_job = job.phase == "peer_answer" || (emp.role == Role::Reviewer && !job.phase.starts_with("meeting_"));
    if cx {
        std::fs::create_dir_all(&cx_home).map_err(|e| e.to_string())?;
        let llm_url = url.replace("/api/cli-mcp/", "/api/cx-llm/") + "/v1";
        std::fs::write(cx_home.join("config.toml"), codex_config(store, &root, emp.role, job.phase, &llm_url, &url, &state.llm.model)).map_err(|e| e.to_string())?;
        std::fs::write(cx_home.join("AGENTS.md"), &sys).map_err(|e| e.to_string())?;
    }
    // Sessions are kept per program: an OpenCode session cannot be resumed by the Claude CLI and the other way round.
    let skey = if oc { format!("oc:{}", emp.id) } else if cx { format!("cx:{}", emp.id) } else { emp.id.clone() };
    let title = format!("{} · {}", emp.name, short(&project.name, 50));
    let mut session = load_session(store, &skey, &pid).map(|s| (s, true));
    let mut last = String::new();
    let mut nudges = 0;
    let mut hiccups = 0usize;
    let started = now_ms();
    loop {
        if cancel.is_cancelled() {
            return Err("aborted".into());
        }
        let (sid, resume) = session.clone().unwrap_or_else(|| (if oc { new_oc_session() } else { new_uuid() }, false));
        if !resume && !cx {
            save_session(store, &skey, &pid, Some(&sid));
        }
        let r = if cx {
            // Codex names its own sessions: remember the thread it reports.
            turn_codex(store, emp, &pid, tid, dir, &cx_home, &prompt, resume.then_some(sid.as_str()), read_only_job, cancel).await.map(|(end, thread)| {
                if let Some(t) = thread {
                    save_session(store, &skey, &pid, Some(&t));
                }
                end
            })
        } else {
            match &oc_cfg {
                Some((cfg, _)) => turn_oc(store, emp, &state.llm, &pid, tid, dir, cfg, &prompt, &sid, &title, cancel).await,
                None => turn(store, emp, &pid, tid, dir, &sys, &prompt, (&sid, resume), &mcp_file, &blocked, &model, &token, cancel).await,
            }
        };
        let end = match r {
            Ok(end) => end,
            // A passing network / provider hiccup (Xoay rotating, 502, 429…): the session is saved, so wait and
            // continue the same session instead of failing the whole job.
            Err(e) if hiccups < HICCUP_WAITS.len() && transient(&e) && !cancel.is_cancelled() => {
                let wait = HICCUP_WAITS[hiccups];
                hiccups += 1;
                store.log_activity(&emp.id, Some(&pid), "error", format!("{} — thử lại sau {wait} giây (lần {hiccups}/{})", short(&e, 200), HICCUP_WAITS.len()));
                store.set_runtime(&emp.id, EmpStatus::Thinking, format!("Model lỗi tạm thời, làm tiếp sau {wait} giây"), Some(&pid), tid);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                    _ = cancel.cancelled() => return Err("aborted".into()),
                }
                session = load_session(store, &skey, &pid).map(|s| (s, true)).or(Some((sid, true)).filter(|_| !cx));
                prompt = format!(
                    "Lượt trước bị ngắt do lỗi kết nối model tạm thời. Tiếp tục ĐÚNG việc đang làm dở (không làm lại phần đã xong; xem lại tệp nếu cần), xong thì gọi {}.",
                    finish_names.join(" / ")
                );
                continue;
            }
            Err(e) => return Err(e),
        };
        if end.lost_session {
            if !resume {
                return Err("Claude CLI không tạo được phiên làm việc".into());
            }
            save_session(store, &skey, &pid, None);
            session = None;
            continue;
        }
        session = if cx { load_session(store, &skey, &pid).map(|s| (s, true)) } else { Some((sid, true)) };
        last = if end.last_text.is_empty() { last } else { end.last_text };
        if let Some(outcome) = state.ctx.lock().await.outcome.take() {
            let created = state.ctx.lock().await.created_tickets;
            store.log_activity(&emp.id, Some(&pid), "result", format!("{program} xong sau {:.1} phút", now_ms().saturating_sub(started) as f64 / 60000.0));
            return Ok(JobResult { outcome, created_tickets: created });
        }
        nudges += 1;
        if nudges > 2 {
            break;
        }
        prompt = format!(
            "Bạn chưa gọi công cụ kết thúc ({}). Nếu đã xong, gọi ngay kèm tóm tắt / bằng chứng. Nếu chưa xong, làm tiếp cho xong rồi gọi.",
            finish_names.join(" / ")
        );
    }
    let created = state.ctx.lock().await.created_tickets;
    match job.phase {
        "implement" | "fast_build" | "review" | "test" => Err(format!("{} không gọi công cụ kết thúc sau nhiều lần nhắc", emp.name)),
        _ if last.trim().is_empty() => Err(format!("{} không trả lời", emp.name)),
        _ => Ok(JobResult { outcome: Outcome::Finish(short(&last, 1500)), created_tickets: created }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_is_v4_shaped() {
        let u = new_uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn labels_cli_tools() {
        let d = Path::new("/w/p");
        assert_eq!(label(d, "Read", &json!({ "file_path": "/w/p/src/a.js" })), "Đọc src/a.js");
        assert_eq!(label(d, "Bash", &json!({ "command": "npm test" })), "Chạy lệnh: npm test");
        assert!(!label(d, "mcp__company__finish", &json!({ "summary": "x" })).is_empty());
    }

    #[test]
    fn translates_tool_turns_both_ways() {
        let req = json!({
            "system": [{ "type": "text", "text": "Bạn là Dev." }],
            "max_tokens": 64000,
            "stream": true,
            "tools": [{ "name": "Read", "description": "đọc", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": "Sửa lỗi" },
                { "role": "assistant", "content": [{ "type": "text", "text": "Đọc đã" }, { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "a.js" } }] },
                { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": [{ "type": "text", "text": "x = 1" }] }] }
            ]
        });
        let o = to_openai(&req, "deepseek-v4.1-flash");
        let m = o["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[2]["tool_calls"][0]["function"]["name"], "Read");
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["content"], "x = 1");
        assert_eq!(o["max_tokens"], 32000);
        assert_eq!(o["stream"], false);
        assert_eq!(o["tools"][0]["function"]["name"], "Read");

        let resp = json!({ "choices": [{ "finish_reason": "tool_calls", "message": { "content": "", "tool_calls": [{ "id": "c1", "function": { "name": "Edit", "arguments": "{\"a\":1}" } }] } }], "usage": { "prompt_tokens": 10, "completion_tokens": 3 } });
        let a = from_openai(&resp, "m");
        assert_eq!(a["stop_reason"], "tool_use");
        assert_eq!(a["content"][0]["input"]["a"], 1);
        let sse = as_sse(&a);
        assert!(sse.starts_with("event: message_start"));
        assert!(sse.contains("input_json_delta"));
        assert!(sse.trim_end().ends_with("{\"type\":\"message_stop\"}"));
    }

    #[test]
    fn sanitizes_claude_gate_tools_and_empty_thinking_turn() {
        let req = json!({
            "system": "Dev",
            "tools": [
                { "name": "Read", "description": "read", "input_schema": { "type": "object" } },
                { "name": "ScheduleWakeup", "description": "loop", "input_schema": { "type": "object" } },
                { "name": "DeferredToolPlaceholder", "description": "stub", "input_schema": { "type": "object" } }
            ],
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": [{ "type": "thinking", "thinking": "..." }] },
                { "role": "assistant", "content": [{ "type": "tool_use", "id": "t2", "name": "ScheduleWakeup", "input": { "delaySeconds": 60 } }] }
            ]
        });
        let o = to_openai(&req, "deepseek-v4.1-flash");
        let tools = o["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t.pointer("/function/name").and_then(Value::as_str)).collect();
        assert_eq!(names, vec!["Read", "wakeup_timer"]);
        let msgs = o["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["content"], "(trống)");
        assert_eq!(msgs[3]["tool_calls"][0]["function"]["name"], "wakeup_timer");

        let resp = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "content": "",
                    "tool_calls": [
                        { "id": "c1", "function": { "name": "deferred_stub", "arguments": "{}" } },
                        { "id": "c2", "function": { "name": "wakeup_timer", "arguments": "{\"delaySeconds\":60}" } }
                    ]
                }
            }]
        });
        let a = from_openai(&resp, "m");
        let content = a["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["name"], "ScheduleWakeup");
    }

    #[test]
    fn tool_images_move_to_a_user_message() {
        let mut m = vec![
            json!({ "role": "assistant", "content": null, "tool_calls": [] }),
            json!({ "role": "tool", "tool_call_id": "a", "content": [{ "type": "text", "text": "ok" }, { "type": "image_url", "image_url": { "url": "data:image/png;base64,AA" } }] }),
            json!({ "role": "tool", "tool_call_id": "b", "content": "x" }),
            json!({ "role": "user", "content": "next" }),
        ];
        tool_images_to_user(&mut m);
        assert_eq!(m[1]["content"], "ok");
        assert_eq!(m[2]["content"], "x");
        assert_eq!(m[3]["role"], "user");
        assert_eq!(m[3]["content"][1]["type"], "image_url");
        assert_eq!(m[4]["content"], "next");
        let sse = as_openai_sse(&json!({ "choices": [{ "finish_reason": "tool_calls", "message": { "content": "", "tool_calls": [{ "id": "c1", "function": { "name": "read", "arguments": "{}" } }] } }], "usage": { "prompt_tokens": 1 } }), "m");
        assert!(sse.contains("\"tool_calls\"") && sse.trim_end().ends_with("data: [DONE]"));
    }

    #[test]
    fn responses_round_trip_through_chat() {
        let req = json!({
            "instructions": "Bạn là Dev.",
            "stream": true,
            "tools": [
                { "type": "function", "name": "shell", "description": "run", "parameters": { "type": "object" } },
                { "type": "custom", "name": "apply_patch", "description": "patch" }
            ],
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Sửa lỗi" }] },
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Xem đã" }] },
                { "type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{\"command\":[\"ls\"]}" },
                { "type": "function_call_output", "call_id": "c1", "output": "a.js" },
                { "type": "custom_tool_call", "call_id": "c2", "name": "apply_patch", "input": "*** Begin Patch" },
                { "type": "custom_tool_call_output", "call_id": "c2", "output": "Done" }
            ]
        });
        let (c, custom, ns) = responses_to_chat(&req, "deepseek-v4.1-flash");
        let m = c["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[2]["role"], "assistant");
        assert_eq!(m[2]["tool_calls"][0]["function"]["name"], "shell");
        assert_eq!(m[3]["content"], "a.js");
        assert_eq!(m[4]["tool_calls"][0]["function"]["arguments"], "{\"input\":\"*** Begin Patch\"}");
        assert_eq!(custom, vec!["apply_patch".to_string()]);
        let resp = json!({ "choices": [{ "message": { "content": "Xong", "tool_calls": [{ "id": "k", "function": { "name": "apply_patch", "arguments": "{\"input\":\"*** Begin Patch\\n\"}" } }] } }], "usage": { "prompt_tokens": 5, "completion_tokens": 2 } });
        let (items, usage) = chat_to_response_items(&resp, &custom, &ns);
        assert_eq!(items[0]["type"], "message");
        assert_eq!(items[1]["type"], "custom_tool_call");
        assert_eq!(items[1]["input"], "*** Begin Patch\n");
        assert_eq!(usage["total_tokens"], 7);
        let sse = as_responses_sse("r1", "m", &items, &usage);
        assert!(sse.starts_with("event: response.created") && sse.contains("response.output_item.done") && sse.contains("event: response.completed"));
        let req2 = json!({ "tools": [
            { "type": "namespace", "name": "mcp__company", "tools": [{ "type": "function", "name": "finish", "parameters": { "type": "object" } }] },
            { "type": "namespace", "name": "multi_agent_v1", "tools": [{ "type": "function", "name": "spawn_agent" }] }
        ], "input": "hi" });
        let (c2, _, ns2) = responses_to_chat(&req2, "m");
        assert_eq!(c2["tools"].as_array().unwrap().len(), 1);
        assert_eq!(c2["tools"][0]["function"]["name"], "mcp__company__finish");
        let r2 = json!({ "choices": [{ "message": { "tool_calls": [{ "id": "z", "function": { "name": "mcp__company__finish", "arguments": "{}" } }] } }] });
        let (it2, _) = chat_to_response_items(&r2, &[], &ns2);
        assert_eq!(it2[0]["namespace"], "mcp__company");
        assert_eq!(it2[0]["name"], "finish");
        let req3 = json!({
            "tools": [
                { "type": "function", "name": "exec_command", "parameters": { "type": "object" } },
                { "type": "function", "name": "write_stdin", "parameters": { "type": "object" } }
            ],
            "input": [
                { "type": "function_call", "call_id": "cx1", "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}" },
                { "type": "function_call_output", "call_id": "cx1", "output": "ok" }
            ]
        });
        let (c3, custom3, ns3) = responses_to_chat(&req3, "deepseek-v4.1-flash");
        assert_eq!(c3["tools"][0]["function"]["name"], "shell_exec");
        assert_eq!(c3["tools"][1]["function"]["name"], "tty_input");
        assert_eq!(c3["messages"][0]["tool_calls"][0]["function"]["name"], "shell_exec");
        let r3 = json!({ "choices": [{ "message": { "tool_calls": [
            { "id": "x1", "function": { "name": "shell_exec", "arguments": "{\"cmd\":\"pwd\"}" } },
            { "id": "x2", "function": { "name": "tty_input", "arguments": "{\"chars\":\"y\\n\"}" } }
        ] } }] });
        let (it3, _) = chat_to_response_items(&r3, &custom3, &ns3);
        assert_eq!(it3[0]["name"], "exec_command");
        assert_eq!(it3[1]["name"], "write_stdin");
        let toml = toml_str("a\"b");
        assert_eq!(toml, "\"a\\\"b\"");
    }

    #[test]
    fn provider_hiccups_are_waited_out() {
        assert!(transient("OpenCode báo lỗi: Provider request failed with HTTP 502"));
        assert!(transient("deepseek 429: FreeUsageLimitError"));
        assert!(!transient("OpenCode báo lỗi: model not found"));
    }

    #[test]
    fn opencode_names_and_sessions() {
        let d = Path::new("/w/p");
        assert_eq!(oc_label(d, "read", &json!({ "filePath": "/w/p/a.css" })), "Đọc a.css");
        assert_eq!(oc_label(d, "shell", &json!({ "command": "ls" })), "Chạy lệnh: ls");
        assert!(!oc_label(d, "company_finish", &json!({ "summary": "x" })).is_empty());
        let s = new_oc_session();
        assert!(s.starts_with("ses_") && s.len() == 30);
        assert!(safe_env().iter().all(|(k, _)| !k.to_uppercase().contains("KEY")));
    }

    #[test]
    fn quick_steps_stay_on_the_api() {
        let mut e = crate::config::default_employees().remove(0);
        e.role = Role::Dev;
        e.engine = "cli".into();
        assert!(!wants_cli(&e, "meeting_vote"));
        e.engine = "api".into();
        assert!(!wants_cli(&e, "implement"));
    }
}
