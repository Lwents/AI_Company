import { useEffect, useRef, useState } from "react";
import type { ScreenEvent } from "@/api/types";

type Cli = Extract<ScreenEvent, { app: "cli" }>;
type Tool = Extract<Cli, { kind: "tool" }>;
type Line = Cli;

const shortLines = (text: string, n: number): [string[], number] => {
  const rows = text.replace(/\s+$/, "").split("\n");
  return [rows.slice(0, n).map((r) => (r.length > 200 ? r.slice(0, 200) + "…" : r)), Math.max(0, rows.length - n)];
};

/**
 * Employees working through the API have no CLI of their own: their screen events (files read /
 * written, commands, pages, thoughts) are drawn as the same terminal, under an "Agent (API)" banner.
 */
export function asCliLines(events: ScreenEvent[], model: string, cwd: string): Line[] {
  const base = { app: "cli" as const };
  const out: Line[] = [{ ...base, ts: events[0]?.ts ?? 0, kind: "start", model, cwd, resume: false, text: "", agent: "Agent (API)" }];
  events.forEach((e, i) => {
    const id = `s${i}`;
    const ts = e.ts;
    if (e.app === "cli") out.push(e);
    else if (e.app === "note") out.push({ ...base, ts, kind: "text", text: e.text });
    else if (e.app === "code") {
      const title = e.op === "read" ? "Read" : e.op === "edit" ? "Update" : "Write";
      out.push({ ...base, ts, kind: "tool", id, title, arg: e.path });
      const n = e.content.replace(/\n$/, "").split("\n").length;
      const msg = e.op === "read" ? `Read ${e.to && e.from ? e.to - e.from + 1 : n} lines` : e.op === "edit" ? `Updated ${e.path}` : `Wrote ${n} lines to ${e.path}`;
      out.push({ ...base, ts, kind: "out", id, ok: true, lines: [msg], more: 0 });
    } else if (e.app === "terminal") {
      out.push({ ...base, ts, kind: "tool", id, title: "Bash", arg: e.command.replace(/\s+/g, " ").slice(0, 200) });
      const [lines, more] = shortLines(e.output.trim() || "(No content)", 6);
      out.push({ ...base, ts, kind: "out", id, ok: e.ok, lines, more });
    } else if (e.app === "browser") {
      out.push({ ...base, ts, kind: "tool", id, title: `browser - ${e.action}`, arg: e.url ?? "" });
      out.push({ ...base, ts, kind: "out", id, ok: true, lines: [e.title ? `Trang: ${e.title}` : e.image ? "[Ảnh chụp màn hình]" : "Xong"], more: 0 });
    }
  });
  return out;
}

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

/** The little pixel mascot in the welcome box: blinks, and bobs while the CLI works. */
const PET = ["..XXXXXX..", "..XoXXoX..", "XXXXXXXXXX", "..XXXXXX..", "..X.X..X.X"];
function Pet({ working }: { working: boolean }) {
  return (
    <svg className={`cli-pet ${working ? "working" : ""}`} viewBox="0 0 10 5" width="50" height="25" shapeRendering="crispEdges" aria-hidden>
      {PET.flatMap((row, y) =>
        [...row].map((c, x) =>
          c === "X" ? (
            <rect key={`${x}-${y}`} x={x} y={y} width="1" height="1" fill="#d97757" />
          ) : c === "o" ? (
            <rect key={`${x}-${y}`} className="eye" x={x} y={y} width="1" height="1" fill="#1a1a1a" />
          ) : null,
        ),
      )}
    </svg>
  );
}

/** One result, drawn under its call. */
function Out({ l }: { l: Extract<Cli, { kind: "out" }> }) {
  return (
    <div className={`cli-out ${l.ok ? "" : "err"}`}>
      <span className="cli-hook">⎿</span>
      <div>
        {l.lines.join("\n")}
        {l.more > 0 && <div className="cli-dim">… +{l.more} dòng</div>}
      </div>
    </div>
  );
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
export function ClaudeCli({ lines, busy, projectName, idle }: { lines: Cli[]; busy: string | null; projectName: string; idle?: string }) {
  const box = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const [tick, setTick] = useState(0);
  const st = pairResults(lines);
  // Calls made together return together: each result is drawn under its own call.
  const outOf = new Map<string, Extract<Cli, { kind: "out" }>>();
  const called = new Set<string>();
  for (const l of lines) {
    if (l.kind === "tool" && l.id) called.add(l.id);
    if (l.kind === "out" && l.id && called.has(l.id)) outOf.set(l.id, l);
  }
  const start = [...lines].reverse().find((l): l is Extract<Cli, { kind: "start" }> => l.kind === "start");
  const last = lines[lines.length - 1];
  const running = !!busy && !!last && last.kind !== "done";
  const lastStart = start ? lines.lastIndexOf(start) : -1;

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
                    <Pet working={running && i === lastStart} />
                    <div>
                      <div>
                        <span className="cli-star">✻</span> {l.agent ?? "Claude Code"} {l.resume ? <span className="cli-dim">· tiếp tục phiên cũ</span> : null}
                      </div>
                      <div className="cli-dim">model: {l.model}</div>
                      <div className="cli-dim cli-cwd" title={l.cwd}>
                        cwd: <span className="full">{l.cwd}</span>
                        <span className="short">…/{l.cwd.split("/").filter(Boolean).pop()}</span>
                      </div>
                    </div>
                  </div>
                  {l.text && <Prompt text={l.text} />}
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
              return (
                <div key={i}>
                  <ToolLine l={l} st={st.get(i) ?? "run"} />
                  {l.id && outOf.has(l.id) && <Out l={outOf.get(l.id)!} />}
                </div>
              );
            case "out":
              return l.id && outOf.get(l.id) === l ? null : <Out key={i} l={l} />;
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
        <span className="cli-dim">{running ? "" : idle ?? "Chờ việc mới từ công ty…"}</span>
      </div>
      <div className="cli-status cli-dim">
        <span>⏵⏵ bypass permissions on</span>
        <span>{start?.model ?? ""}</span>
      </div>
    </div>
  );
}
