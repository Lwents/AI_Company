import { useEffect, useRef, useState } from "react";
import { api } from "@/api/http";
import "@/features/screen/screen.css";
import "@/features/screen/browser.css";
import "./boss.css";

type Page = { image: string; url: string; title: string; did: string[]; closesInSec: number };
type App = "browser" | "music";

const SPECIAL = new Set(["Enter", "Backspace", "Tab", "Escape", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Delete"]);
const HOME = "https://www.bing.com/";

/** What the address bar means: a page address, or words to search for. */
export function toAddress(input: string): string {
  const t = input.trim();
  if (/^https?:\/\//i.test(t)) return t;
  if (/^[^\s]+\.[a-z]{2,}(\/\S*)?$/i.test(t) || /^localhost(:\d+)?(\/\S*)?$/i.test(t)) return `https://${t}`;
  return `https://www.bing.com/search?q=${encodeURIComponent(t)}`;
}

/** A real browser running on the server: the chairman sees screenshots and uses it with clicks, scrolls and keys. */
function ServerBrowser({ active }: { active: boolean }) {
  const [page, setPage] = useState<Page | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [addr, setAddr] = useState<string | null>(null);
  const [typing, setTyping] = useState("");
  const [closed, setClosed] = useState(false);
  const imgRef = useRef<HTMLImageElement>(null);
  const areaRef = useRef<HTMLDivElement>(null);
  /** The size of the page area on this screen: the server lays the page out to fit it exactly. */
  const area = () => {
    const r = areaRef.current?.getBoundingClientRect();
    return r && r.width > 0 && r.height > 0 ? { w: Math.round(r.width), h: Math.round(r.height) } : { w: window.innerWidth, h: Math.round(window.innerHeight * 0.6) };
  };
  const wheel = useRef({ dy: 0, timer: 0 });
  const keys = useRef({ text: "", timer: 0 });
  const drag = useRef<{ x: number; y: number; moved: boolean } | null>(null);
  const [ripple, setRipple] = useState<{ x: number; y: number; k: number } | null>(null);

  type Cmd = Record<string, unknown>;
  const inFlight = useRef(false);
  /** At most one command waits while another runs: repeated clicks don't pile up into a long queue. */
  const next = useRef<Cmd | null>(null);
  const later = useRef(0);
  const run = async (cmd: Cmd) => {
    inFlight.current = true;
    setBusy(true);
    setErr("");
    try {
      // The page is laid out for this screen: phone-sized on a phone.
      const p = await api<Page>("POST", "/api/boss/browser", { ...cmd, screen: area() });
      setPage(p);
      setClosed(false);
    } catch (e) {
      setErr((e as Error).message);
    }
    const n = next.current;
    next.current = null;
    if (n) return run(n);
    inFlight.current = false;
    setBusy(false);
  };
  /** Merges what waits: words typed add up, scrolls add up, otherwise the latest wins. */
  const merge = (a: Cmd | null, b: Cmd): Cmd => {
    if (a?.kind === "type" && b.kind === "type") return { kind: "type", text: `${a.text}${b.text}` };
    if (a?.kind === "scroll" && b.kind === "scroll") return { kind: "scroll", dy: (a.dy as number) + (b.dy as number) };
    if (!b.kind && a) return a;
    return b;
  };
  const send = (cmd: Cmd) => {
    // Pages often keep drawing after they load: look again a bit after a click / new page / Enter.
    clearTimeout(later.current);
    if (cmd.kind === "click" || cmd.kind === "goto" || cmd.kind === "back" || cmd.kind === "key") {
      later.current = window.setTimeout(() => send({}), 1500);
    }
    if (inFlight.current) next.current = merge(next.current, cmd);
    else void run(cmd);
  };
  // Started only when the chairman opens it.
  const started = useRef(false);
  useEffect(() => {
    if (!active || started.current) return;
    started.current = true;
    send({});
  }, [active]);

  useEffect(() => {
    const el = areaRef.current;
    if (!active || !el || typeof ResizeObserver === "undefined") return;
    let t = 0;
    let first = true;
    const ro = new ResizeObserver(() => {
      if (first) return void (first = false);
      clearTimeout(t);
      t = window.setTimeout(() => started.current && send({}), 500);
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      clearTimeout(t);
    };
  }, [active]);

  const toPage = (clientX: number, clientY: number) => {
    const img = imgRef.current!;
    const r = img.getBoundingClientRect();
    return { x: ((clientX - r.left) * img.naturalWidth) / r.width, y: ((clientY - r.top) * img.naturalHeight) / r.height };
  };
  const flushKeys = () => {
    const t = keys.current.text;
    keys.current.text = "";
    if (t) send({ kind: "type", text: t });
  };
  const go = (input: string) => {
    if (input.trim()) send({ kind: "goto", url: toAddress(input) });
  };

  return (
    <div className="chrome boss-browser">
      <div className="chrome-tabs">
        <span className="dots">
          <i /> <i /> <i />
        </span>
        <span className="chrome-tab">{page?.title || "Tab mới"}</span>
        {busy && <span className="boss-spin" aria-label="Đang tải" />}
      </div>
      <div className="chrome-bar">
        <button className="nav-b" title="Quay lại" aria-label="Quay lại" onClick={() => send({ kind: "back" })}>
          ←
        </button>
        <button className="nav-b" title="Tải lại" aria-label="Tải lại" onClick={() => page?.url && send({ kind: "goto", url: page.url })}>
          ⟳
        </button>
        <button className="nav-b" title="Trang chủ" aria-label="Trang chủ" onClick={() => send({ kind: "goto", url: HOME })}>
          ⌂
        </button>
        <form
          className="addr"
          onSubmit={(e) => {
            e.preventDefault();
            const u = addr ?? page?.url ?? "";
            setAddr(null);
            (document.activeElement as HTMLElement | null)?.blur();
            go(u);
          }}
        >
          <span aria-hidden="true">🔒</span>
          <input
            value={addr ?? page?.url ?? ""}
            onChange={(e) => setAddr(e.target.value)}
            onFocus={(e) => e.currentTarget.select()}
            onBlur={() => setAddr(null)}
            placeholder="Gõ địa chỉ hoặc từ khóa tìm kiếm"
            aria-label="Địa chỉ hoặc tìm kiếm"
            spellCheck={false}
          />
        </form>
      </div>
      <div className="chrome-page" ref={areaRef}>
        {page?.image && !closed ? (
          <div
            className="page-live"
            tabIndex={0}
            title="Bấm, cuộn, gõ phím để dùng trang"
            onWheel={(e) => {
              wheel.current.dy += e.deltaY;
              if (wheel.current.timer) return;
              wheel.current.timer = window.setTimeout(() => {
                const dy = Math.round(wheel.current.dy);
                wheel.current = { dy: 0, timer: 0 };
                if (dy) send({ kind: "scroll", dy });
              }, 300);
            }}
            onPointerDown={(e) => {
              drag.current = { x: e.clientX, y: e.clientY, moved: false };
            }}
            onPointerMove={(e) => {
              const d = drag.current;
              if (d && Math.hypot(e.clientX - d.x, e.clientY - d.y) > 10) d.moved = true;
            }}
            onPointerUp={(e) => {
              const d = drag.current;
              drag.current = null;
              if (!d || !imgRef.current) return;
              if (d.moved) {
                const k = imgRef.current.naturalHeight / imgRef.current.getBoundingClientRect().height;
                send({ kind: "scroll", dy: Math.round((d.y - e.clientY) * k) });
              } else {
                const p = toPage(e.clientX, e.clientY);
                const r = imgRef.current.getBoundingClientRect();
                setRipple({ x: e.clientX - r.left, y: e.clientY - r.top, k: Date.now() });
                send({ kind: "click", x: p.x, y: p.y, full: false });
              }
            }}
            onPointerCancel={() => (drag.current = null)}
            onKeyDown={(e) => {
              if (e.ctrlKey || e.metaKey || e.altKey) return;
              if (SPECIAL.has(e.key)) {
                e.preventDefault();
                flushKeys();
                send({ kind: "key", key: e.key });
              } else if (e.key.length === 1) {
                e.preventDefault();
                keys.current.text += e.key;
                clearTimeout(keys.current.timer);
                keys.current.timer = window.setTimeout(flushKeys, 400);
              }
            }}
          >
            <img ref={imgRef} src={page.image} alt={`Trang ${page.title}`} draggable={false} />
            {ripple && <span key={ripple.k} className="ripple" style={{ left: ripple.x, top: ripple.y }} />}
            {busy && <span className="boss-loading" aria-hidden />}
          </div>
        ) : (
          <div className="desk-idle">
            {closed ? (
              <>
                Trình duyệt đã tắt.{" "}
                <button className="link-b" onClick={() => send({})}>
                  Mở lại
                </button>
              </>
            ) : busy ? (
              "Đang khởi động trình duyệt trên máy chủ (lần đầu mất khoảng 10 giây)…"
            ) : (
              err || "…"
            )}
          </div>
        )}
      </div>
      <div className="chrome-ctl">
        <form
          className="chrome-type"
          onSubmit={(e) => {
            e.preventDefault();
            if (!typing.trim()) return;
            send({ kind: "type", text: typing });
            setTyping("");
          }}
        >
          <input value={typing} onChange={(e) => setTyping(e.target.value)} placeholder="⌨ Gõ chữ vào ô đang chọn trên trang…" aria-label="Gõ chữ vào trang" />
          <button type="submit">Gõ</button>
          <button type="button" onClick={() => send({ kind: "key", key: "Enter" })}>
            ↵ Enter
          </button>
        </form>
        <div className="chrome-hint">
          {err ? (
            <span className="err">⚠ {err}</span>
          ) : (
            <span>
              Chạy trên máy chủ · tự tắt sau 15 phút không dùng ·{" "}
              <button
                className="link-b"
                onClick={async () => {
                  await api("DELETE", "/api/boss/browser").catch(() => {});
                  setClosed(true);
                }}
              >
                ⏻ Tắt ngay
              </button>
            </span>
          )}
        </div>
      </div>
    </div>
  );
}

type Track = { id: string; kind: "video" | "list"; title: string };

/** A YouTube link → what to play (a video or a playlist). */
export function parseYoutube(input: string): Track | null {
  const t = input.trim();
  if (/^[\w-]{11}$/.test(t)) return { id: t, kind: "video", title: t };
  let u: URL;
  try {
    u = new URL(/^https?:\/\//.test(t) ? t : `https://${t}`);
  } catch {
    return null;
  }
  if (!/(^|\.)(youtube\.com|youtu\.be|youtube-nocookie\.com)$/.test(u.hostname)) return null;
  const list = u.searchParams.get("list");
  const v = u.hostname.endsWith("youtu.be") ? u.pathname.slice(1, 12) : (u.searchParams.get("v") ?? u.pathname.match(/\/(?:shorts|embed|live)\/([\w-]{11})/)?.[1] ?? null);
  if (v && /^[\w-]{11}$/.test(v)) return { id: v, kind: "video", title: v };
  if (list && /^[\w-]+$/.test(list)) return { id: list, kind: "list", title: `Playlist ${list.slice(0, 10)}…` };
  return null;
}

const SAVED = "boss-music";
const loadSaved = (): Track[] => {
  try {
    return JSON.parse(localStorage.getItem(SAVED) ?? "[]");
  } catch {
    return [];
  }
};

/** Music from YouTube through its official embedded player (plays on this device, keeps playing in the background). */
function Music({ onPlaying }: { onPlaying: (t: Track | null) => void }) {
  const [link, setLink] = useState("");
  const [err, setErr] = useState("");
  const [now, setNow] = useState<Track | null>(null);
  const [saved, setSaved] = useState<Track[]>(loadSaved);
  const play = (t: Track) => {
    setNow(t);
    onPlaying(t);
    const next = [t, ...saved.filter((s) => s.id !== t.id)].slice(0, 12);
    setSaved(next);
    try {
      localStorage.setItem(SAVED, JSON.stringify(next));
    } catch {
      /* private mode */
    }
  };
  const src = now
    ? now.kind === "video"
      ? `https://www.youtube-nocookie.com/embed/${now.id}?autoplay=1&rel=0&playsinline=1`
      : `https://www.youtube-nocookie.com/embed/videoseries?list=${now.id}&autoplay=1&rel=0&playsinline=1`
    : null;

  return (
    <div className="boss-music">
      <form
        className="boss-music-bar"
        onSubmit={(e) => {
          e.preventDefault();
          const t = parseYoutube(link);
          if (!t) return setErr("Dán link YouTube (bài hát, video hoặc playlist).");
          setErr("");
          setLink("");
          play(t);
        }}
      >
        <input value={link} onChange={(e) => setLink(e.target.value)} placeholder="🎵 Dán link YouTube: bài hát, video hoặc playlist…" aria-label="Link YouTube" />
        <button type="submit">▶ Phát</button>
        {now && (
          <button
            type="button"
            onClick={() => {
              setNow(null);
              onPlaying(null);
            }}
          >
            ■ Dừng
          </button>
        )}
      </form>
      {err && <div className="err small">⚠ {err}</div>}
      <div className="boss-player">
        {src ? (
          <iframe key={src} src={src} title="Trình phát YouTube" allow="autoplay; encrypted-media; picture-in-picture; fullscreen" allowFullScreen />
        ) : (
          <div className="desk-idle">Dán một link YouTube để nghe nhạc. Nhạc vẫn phát khi bạn đóng máy tính.</div>
        )}
      </div>
      {saved.length > 0 && (
        <div className="boss-saved">
          <span className="small muted">Đã nghe:</span>
          {saved.map((t) => (
            <button key={t.id} className={now?.id === t.id ? "on" : ""} onClick={() => play(t)} title={t.kind === "list" ? "Playlist" : "Video"}>
              {t.kind === "list" ? "📃" : "🎵"} {t.title}
            </button>
          ))}
        </div>
      )}
      <div className="small muted">Phát bằng trình phát nhúng chính thức của YouTube (chế độ ít theo dõi).</div>
    </div>
  );
}

/** The chairman's own computer: a browser on the server and a music player. Stays mounted while hidden so music keeps playing. */
export function BossPc({ open, onOpen, onClose, onShutdown }: { open: boolean; onOpen: () => void; onClose: () => void; onShutdown: () => void }) {
  const [stopping, setStopping] = useState(false);
  /** Turns the computer off: the server's browser stops now (no waiting 15 minutes) and the music ends. */
  const shutdown = async () => {
    setStopping(true);
    await api("DELETE", "/api/boss/browser").catch(() => {});
    onShutdown();
  };
  const [app, setApp] = useState<App>("browser");
  const [playing, setPlaying] = useState<Track | null>(null);
  const [time, setTime] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setTime(new Date()), 15_000);
    return () => clearInterval(t);
  }, []);
  useEffect(() => {
    if (!open) return;
    const onKey = (ev: KeyboardEvent) => {
      const t = ev.target as HTMLElement | null;
      if (ev.key === "Escape" && !(t && ["INPUT", "TEXTAREA"].includes(t.tagName)) && !t?.classList.contains("page-live")) onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  return (
    <>
      <div className="screen-overlay boss-pc" hidden={!open} role="dialog" aria-label="Máy tính của Chủ tịch" onClick={(ev) => ev.target === ev.currentTarget && onClose()}>
        <div className="screen-shell">
          <div className="screen-top">
            <b className="boss-title">🖥 Máy tính của Chủ tịch</b>
            <button className="ghost" onClick={onClose} aria-label="Đóng">
              ✖
            </button>
          </div>
          <div className="screen-body">
            <div className="monitor">
              <div className="desktop">
                <div className="desk-area">
                  <div className="boss-app" hidden={app !== "browser"}>
                    <ServerBrowser active={open && app === "browser"} />
                  </div>
                  <div className="boss-app" hidden={app !== "music"}>
                    <Music onPlaying={setPlaying} />
                  </div>
                </div>
                <div className="taskbar">
                  <span className="tb-start">AI</span>
                  <button className={app === "browser" ? "on" : ""} onClick={() => setApp("browser")}>
                    🌐 Trình duyệt
                  </button>
                  <button className={app === "music" ? "on" : ""} onClick={() => setApp("music")}>
                    🎵 Nhạc{playing ? " ♪" : ""}
                  </button>
                  <span className="tb-clock">{time.toLocaleTimeString("vi-VN", { hour: "2-digit", minute: "2-digit" })}</span>
                  <button className="boss-power" onClick={shutdown} disabled={stopping} title="Tắt trình duyệt trên máy chủ ngay và dừng nhạc">
                    {stopping ? "Đang tắt…" : "⏻ Tắt máy"}
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
      {!open && playing && (
        <button className="boss-mini" onClick={onOpen}>
          🎵 Đang phát nhạc · mở máy tính
        </button>
      )}
    </>
  );
}
