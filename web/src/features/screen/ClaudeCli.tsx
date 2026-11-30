import { useEffect, useRef, useState } from "react";
import type { ScreenEvent } from "@/api/types";

type Cli = Extract<ScreenEvent, { app: "cli" }>;
type Tool = Extract<Cli, { kind: "tool" }>;

const SPIN = ["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
const PROMPT_LINES = 6;

/** A tool call's result arrives later: the dot is grey while it runs, then green or red. */
function pairResults(lines: Cli[]) {
  const state = new Map<number, "run" | "ok" | "err">();
  const open = new Map<string, number>();
  lines.forEach((l, i) => {
    if (l.kind === "tool") {
      // The to-do list has no output of its own.
      state.set(i, l.todos ? "ok" : "run");
      if (l.id && !l.todos) open.set(l.id, i);
    } else if (l.kind === "out") {
      const t = l.id ? open.get(l.id) : undefined;
      if (t !== undefined) {
        state.set(t, l.ok ? "ok" : "err");
        open.delete(l.id!);
      }
    } else if (l.kind === "start" || l.kind === "done") {
      // A run that ended (or was cut off) leaves no call running.
      for (const t of open.values()) state.set(t, l.kind === "done" && l.ok ? "ok" : "err");
      open.clear();
    }
  });
  return state;
}

function Prompt({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  const rows = text.split("\n");
  const shown = open ? rows : rows.slice(0, PROMPT_LINES);
  return (
    <div className="cli-prompt">
      <span className="cli-caret">&gt;</span>
      <div>
        {shown.join("\n")}
        {rows.length > PROMPT_LINES && (
          <button className="cli-more" onClick={() => setOpen((v) => !v)}>
            {open ? "thu gọn" : `… +${rows.length - PROMPT_LINES} dòng`}
          </button>
        )}
      </div>
    </div>
  );
}

function ToolLine({ l, st }: { l: Tool; st: "run" | "ok" | "err" }) {
  return (
    <div className="cli-row">
      <span className={`cli-dot ${st}`}>●</span>
      <div>
        <b>{l.title}</b>
        {l.arg && <span className="cli-arg">({l.arg})</span>}
        {l.diff && (
          <div className="cli-diff">
            {l.diff.del[0].map((d, i) => (
              <div key={"d" + i} className="del">
                - {d}
              </div>
            ))}
            {l.diff.del[1] > 0 && <div className="cli-dim">  … +{l.diff.del[1]} dòng</div>}
            {l.diff.add[0].map((d, i) => (
              <div key={"a" + i} className="add">
                + {d}
              </div>
            ))}
            {l.diff.add[1] > 0 && <div className="cli-dim">  … +{l.diff.add[1]} dòng</div>}
          </div>
        )}
        {l.todos && l.todos.length > 0 && (
          <div className="cli-out">
            <span className="cli-hook">⎿</span>
            <div>
              {l.todos.map((t, i) => (
                <div key={i} className={`cli-todo ${t.status}`}>
                  {t.status === "completed" ? "☒" : "☐"} {t.text}
                </div>
              ))}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

/** The employee's Claude CLI, as it looks in their terminal. */
export function ClaudeCli({ lines, busy, projectName }: { lines: Cli[]; busy: string | null; projectName: string }) {
  const box = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const [tick, setTick] = useState(0);
  const st = pairResults(lines);
  const start = [...lines].reverse().find((l): l is Extract<Cli, { kind: "start" }> => l.kind === "start");
  const last = lines[lines.length - 1];
  const running = !!busy && !!last && last.kind !== "done";

  useEffect(() => {
    if (!running) return;
    const t = setInterval(() => setTick((n) => n + 1), 120);
    return () => clearInterval(t);
  }, [running]);
  useEffect(() => {
    if (stick.current && box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [lines.length]);

  return (
    <div className="cli-win">
      <div className="cli-title">
        <span className="cli-lights">
          <i />
          <i />
          <i />
        </span>
        <span>claude — {projectName}</span>
      </div>
      <div
        className="cli-body"
        ref={box}
        onScroll={(e) => {
          const el = e.currentTarget;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
        }}
      >
        {lines.map((l, i) => {
          switch (l.kind) {
            case "start":
              return (
                <div key={i} className="cli-start">
                  <div className="cli-banner">
                    <div>
                      <span className="cli-star">✻</span> Claude Code {l.resume ? <span className="cli-dim">· tiếp tục phiên cũ</span> : null}
                    </div>
                    <div className="cli-dim">  model: {l.model}</div>
                    <div className="cli-dim">  cwd: {l.cwd}</div>
                  </div>
                  <Prompt text={l.text} />
                </div>
              );
            case "text":
              return (
                <div key={i} className="cli-row">
                  <span className="cli-dot say">●</span>
                  <div className="cli-text">{l.text}</div>
                </div>
              );
            case "tool":
              return <ToolLine key={i} l={l} st={st.get(i) ?? "run"} />;
            case "out":
              return (
                <div key={i} className={`cli-out ${l.ok ? "" : "err"}`}>
                  <span className="cli-hook">⎿</span>
                  <div>
                    {l.lines.join("\n")}
                    {l.more > 0 && <div className="cli-dim">… +{l.more} dòng</div>}
                  </div>
                </div>
              );
            case "done":
              return (
                <div key={i} className={`cli-done ${l.ok ? "" : "err"}`}>
                  {l.ok ? "✻ Xong" : "✗ Dừng lỗi"} · {l.text}
                </div>
              );
          }
        })}
        {running && (
          <div className="cli-spin">
            <span className="cli-star">{SPIN[tick % SPIN.length]}</span> {busy}… <span className="cli-dim">(esc để ngắt)</span>
          </div>
        )}
      </div>
      <div className="cli-input">
        <span className="cli-caret">&gt;</span>
        <span className="cli-dim">{running ? "" : "Chờ việc mới từ công ty…"}</span>
      </div>
      <div className="cli-status cli-dim">
        <span>⏵⏵ bypass permissions on</span>
        <span>{start?.model ?? ""}</span>
      </div>
    </div>
  );
}
