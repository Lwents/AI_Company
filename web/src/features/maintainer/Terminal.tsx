import { useEffect, useRef, useState } from "react";
import { Terminal as XTerm } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { uploadChatFiles } from "@/api/http";
import { useStore } from "@/store";
import "./terminal.css";

/** Keys a phone keyboard lacks, sent as the terminal escape sequences the CLI expects. */
const KEYS: Array<[string, string]> = [
  ["Esc", "\x1b"],
  ["Tab", "\t"],
  ["⇧Tab", "\x1b[Z"],
  ["↑", "\x1b[A"],
  ["↓", "\x1b[B"],
  ["←", "\x1b[D"],
  ["→", "\x1b[C"],
  ["Ctrl+C", "\x03"],
  ["⏎", "\r"],
];

/**
 * The system maintainer = a real Claude CLI running on the server, shown in a terminal (xterm.js).
 * The session lives on the server: closing this window or the phone does not stop it.
 */
export function Terminal({
  empId,
  onClose,
  embedded,
}: {
  empId: string;
  onClose: () => void;
  embedded?: boolean;
}) {
  const { state } = useStore();
  const e = state?.employees.find((x) => x.id === empId);
  const dialogRef = useRef<HTMLDivElement>(null);
  const hostRef = useRef<HTMLDivElement>(null);
  const fileRef = useRef<HTMLInputElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const sendRef = useRef<(data: string) => void>(() => {});
  const fitSyncRef = useRef<() => void>(() => {});
  const termRef = useRef<XTerm | null>(null);
  const [status, setStatus] = useState<"connecting" | "on" | "off">(
    "connecting",
  );
  const [line, setLine] = useState("");
  /** Which CLI the maintainer drives (from the server: "Claude CLI"). */
  const [cliName, setCliName] = useState("Claude CLI");
  const [uploading, setUploading] = useState(false);
  const [uploadErr, setUploadErr] = useState("");
  const [typing, setTyping] = useState(false);
  const [scrolledUp, setScrolledUp] = useState(false);
  const typingRef = useRef(false);
  const stickRef = useRef(true);
  const touch =
    typeof matchMedia === "function" &&
    (matchMedia("(hover: none) and (pointer: coarse)").matches ||
      (matchMedia("(pointer: coarse)").matches && window.innerWidth <= 900));

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const phone = Math.min(host.clientWidth || window.innerWidth, window.innerWidth) < 600;
    const term = new XTerm({
      cursorBlink: true,
      fontFamily:
        '"Cascadia Mono", "Cascadia Code", Consolas, "SF Mono", Menlo, ui-monospace, monospace',
      fontSize: phone ? 12 : 14,
      lineHeight: 1.15,
      scrollback: 5000,
      smoothScrollDuration: touch ? 0 : 120,
      scrollOnUserInput: false,
      allowProposedApi: true,
      theme: {
        background: "#0c0c0c",
        foreground: "#e6e6e6",
        cursor: "#e6e6e6",
        selectionBackground: "#3a3d41",
      },
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(host);
    termRef.current = term;
    // Prevent xterm's hidden textarea from stealing focus on mobile touch and jumping the scroll position.
    if (touch && term.textarea) {
      term.textarea.setAttribute("readonly", "readonly");
      term.textarea.setAttribute("inputmode", "none");
      term.textarea.tabIndex = -1;
    }
    // Let the native browser compositor handle inertial touch scrolling on .xterm-viewport
    // instead of xterm's preventDefault() manual scrollTop stepping.
    const vpEl = host.querySelector<HTMLElement>(".xterm-viewport");
    const stopTouch = (ev: TouchEvent) => ev.stopPropagation();
    if (touch && vpEl) {
      vpEl.addEventListener("touchstart", stopTouch, { passive: true });
      vpEl.addEventListener("touchmove", stopTouch, { passive: true });
    }
    // Track whether the user wants to follow the latest output so streaming / redraws never drift or snap back.
    stickRef.current = true;
    const isAtBottom = () => {
      if (term.buffer.active.baseY === 0) return true;
      return term.buffer.active.viewportY >= term.buffer.active.baseY;
    };
    const syncScrollFlag = () => {
      const atB = isAtBottom();
      stickRef.current = atB;
      setScrolledUp(!atB && term.buffer.active.baseY > 0);
    };
    const onScroll = term.onScroll(syncScrollFlag);
    const onVpScroll = () => syncScrollFlag();
    vpEl?.addEventListener("scroll", onVpScroll, { passive: true });
    const onWheel = (ev: WheelEvent) => {
      if (ev.deltaY < 0 && term.buffer.active.baseY > 0) {
        stickRef.current = false;
        setScrolledUp(true);
      }
    };
    host.addEventListener("wheel", onWheel, { passive: true });
    const doFit = () => {
      try {
        fit.fit();
        if (stickRef.current) {
          term.scrollToBottom();
          requestAnimationFrame(() => {
            if (stickRef.current) term.scrollToBottom();
          });
        }
      } catch {
        /* not laid out yet */
      }
    };
    doFit();

    let ws: WebSocket | null = null;
    let closed = false;
    // Where the CLI session lives: the rescue service on the server (it survives deploys), else this app.
    let ptyPath = "/api/maintainer/pty";
    let retry: number | undefined;
    let fitTimer: number | undefined;
    const send = (data: string) => {
      // Ignore terminal protocol auto-responses (DSR, DA, focus reports) so clicking/focusing doesn't snap scrollback.
      const userInput = !/^\x1b(\[[0-9;?]*[ROcIny]|\])/.test(data);
      if (userInput) {
        stickRef.current = true;
        setScrolledUp(false);
        term.scrollToBottom();
      }
      if (ws?.readyState === WebSocket.OPEN)
        ws.send(JSON.stringify({ type: "input", data }));
    };
    sendRef.current = send;
    // Only real size changes reach the CLI (each one makes it redraw everything).
    // Skip PTY resize while the mobile keyboard is temporarily open so the CLI doesn't wipe & redraw.
    let sent = "";
    const sendSize = () => {
      if (touch && typingRef.current) return;
      const size = `${term.cols}x${term.rows}`;
      if (size === sent || ws?.readyState !== WebSocket.OPEN) return;
      sent = size;
      ws.send(JSON.stringify({ type: "resize", cols: term.cols, rows: term.rows }));
    };
    fitSyncRef.current = () => {
      doFit();
      sendSize();
    };
    const connect = () => {
      setStatus("connecting");
      const proto = location.protocol === "https:" ? "wss" : "ws";
      ws = new WebSocket(
        `${proto}://${location.host}${ptyPath}?cols=${term.cols}&rows=${term.rows}`,
      );
      ws.binaryType = "arraybuffer";
      ws.onopen = () => {
        setStatus("on");
        stickRef.current = true;
        setScrolledUp(false);
        term.reset();
        sent = "";
        sendSize();
      };
      ws.onmessage = (m) => {
        const afterWrite = () => {
          if (stickRef.current) term.scrollToBottom();
          else syncScrollFlag();
        };
        if (typeof m.data === "string") term.write(m.data, afterWrite);
        else term.write(new Uint8Array(m.data as ArrayBuffer), afterWrite);
      };
      ws.onclose = () => {
        setStatus("off");
        if (!closed) retry = window.setTimeout(connect, 2000);
      };
    };
    void fetch("/api/maintainer")
      .then((r) => (r.ok ? r.json() : null))
      .then((i: { ptyPath?: string; cli?: string } | null) => {
        if (i?.ptyPath?.startsWith("/")) ptyPath = i.ptyPath;
        if (i?.cli) setCliName(i.cli);
      })
      .catch(() => {})
      .finally(() => {
        if (!closed) connect();
      });
    const onData = term.onData(send);
    const ro = new ResizeObserver(() => {
      window.clearTimeout(fitTimer);
      fitTimer = window.setTimeout(() => {
        doFit();
        sendSize();
      }, 120);
    });
    ro.observe(host);
    // Lock the underlying page and pin the fullscreen mobile overlay to visualViewport via transform
    // so opening the virtual keyboard never pushes the chat off-screen.
    const lockPage = !embedded && touch;
    if (lockPage) document.documentElement.classList.add("term-lock");
    const vv = lockPage ? window.visualViewport : null;
    const syncViewport = () => {
      const box = dialogRef.current;
      if (!vv || !box) return;
      box.style.height = `${Math.round(vv.height)}px`;
      box.style.transform = `translate3d(0, ${Math.round(vv.offsetTop)}px, 0)`;
      requestAnimationFrame(() => {
        doFit();
        if (stickRef.current) term.scrollToBottom();
      });
    };
    if (vv) {
      syncViewport();
      vv.addEventListener("resize", syncViewport);
      vv.addEventListener("scroll", syncViewport);
    }
    if (!touch) term.focus();
    return () => {
      closed = true;
      window.clearTimeout(retry);
      window.clearTimeout(fitTimer);
      if (lockPage) document.documentElement.classList.remove("term-lock");
      if (vv) {
        vv.removeEventListener("resize", syncViewport);
        vv.removeEventListener("scroll", syncViewport);
      }
      if (touch && vpEl) {
        vpEl.removeEventListener("touchstart", stopTouch);
        vpEl.removeEventListener("touchmove", stopTouch);
      }
      vpEl?.removeEventListener("scroll", onVpScroll);
      host.removeEventListener("wheel", onWheel);
      ro.disconnect();
      onScroll.dispose();
      onData.dispose();
      ws?.close();
      term.dispose();
      termRef.current = null;
    };
  }, [touch, embedded]);

  if (!e) return null;
  const uploadFiles = async (files: File[]) => {
    if (!files.length) return;
    setUploadErr("");
    setUploading(true);
    try {
      const paths = await uploadChatFiles(files);
      if (!paths.length) return;
      const joined = paths.join(" ");
      if (touch) {
        setLine((prev) => (prev ? `${prev.trimEnd()} ${joined} ` : `${joined} `));
        inputRef.current?.focus();
      } else {
        sendRef.current(`${joined} `);
        termRef.current?.focus();
      }
    } catch (err) {
      setUploadErr((err as Error).message || "Lỗi mạng khi gửi tệp");
    } finally {
      setUploading(false);
    }
  };
  const sendLine = () => {
    if (!line.trim()) return;
    sendRef.current(line);
    window.setTimeout(() => sendRef.current("\r"), 30);
    setLine("");
  };
  return (
    <div
      ref={dialogRef}
      className={`office-chat term${embedded ? " embedded" : ""}${touch ? " term-touch" : ""}`}
      role="dialog"
      aria-label={`${cliName} của ${e.name}`}
      onPaste={(ev) => {
        const files = Array.from(ev.clipboardData?.files ?? []);
        if (files.length) {
          ev.preventDefault();
          void uploadFiles(files);
        }
      }}
    >
      <input
        ref={fileRef}
        type="file"
        multiple
        hidden
        onChange={(ev) => {
          const files = Array.from(ev.target.files ?? []);
          ev.target.value = "";
          if (files.length) void uploadFiles(files);
        }}
      />
      <div className="term-bar">
        <span className={`term-led ${status}`} />
        <b>{e.name}</b>
        <span className="dim">· Bảo trì hệ thống · {cliName}</span>
        <span className="grow" />
        <span className="dim small">
          {uploadErr
            ? uploadErr
            : uploading
              ? "đang gửi tệp…"
              : status === "on"
                ? "đã kết nối"
                : status === "connecting"
                  ? "đang nối…"
                  : "mất kết nối, đang nối lại…"}
        </span>
        <button
          className="term-close"
          onClick={onClose}
          aria-label="Đóng (phiên CLI vẫn chạy trên máy chủ)"
          title="Đóng — phiên CLI vẫn chạy trên máy chủ"
        >
          ✕
        </button>
      </div>
      <div className="term-stage">
        <div
          className="term-host"
          ref={hostRef}
          onClick={() => {
            if (!touch) termRef.current?.focus();
          }}
        />
        {scrolledUp && (
          <button
            type="button"
            className="term-jump"
            onPointerDown={(ev) => ev.preventDefault()}
            onClick={() => {
              stickRef.current = true;
              setScrolledUp(false);
              termRef.current?.scrollToBottom();
            }}
          >
            ↓ Xuống cuối
          </button>
        )}
      </div>
      {!(touch && typing) && (
        <div className="term-keys">
          {!touch && (
            <button
              type="button"
              disabled={uploading}
              onPointerDown={(ev) => ev.preventDefault()}
              onClick={() => fileRef.current?.click()}
              title="Chọn một hoặc nhiều tệp/ảnh gửi vào đoạn chat (hoặc Ctrl+V để dán)"
            >
              {uploading ? "Đang tải…" : "Tệp"}
            </button>
          )}
          <button
            type="button"
            onPointerDown={(ev) => ev.preventDefault()}
            onClick={() => {
              stickRef.current = true;
              setScrolledUp(false);
              termRef.current?.scrollToBottom();
            }}
            title="Cuộn xuống cuối đoạn chat"
          >
            ↓ Cuối
          </button>
          {KEYS.map(([label, seq]) => (
            <button
              key={label}
              onPointerDown={(ev) => ev.preventDefault()}
              onClick={() => {
                sendRef.current(seq);
                if (!touch) termRef.current?.focus();
              }}
            >
              {label}
            </button>
          ))}
        </div>
      )}
      {touch && (
        <div className="term-line">
          <div className="term-input-box">
            <button
              type="button"
              className="t-img"
              disabled={uploading}
              onPointerDown={(ev) => ev.preventDefault()}
              onClick={() => fileRef.current?.click()}
              aria-label="Chọn tệp hoặc ảnh"
              title="Chọn một hoặc nhiều tệp/ảnh gửi vào đoạn chat"
            >
              {uploading ? (
                "…"
              ) : (
                <svg width="18" height="18" viewBox="0 0 18 18" aria-hidden="true">
                  <path d="M9 3.5v11M3.5 9h11" stroke="currentColor" strokeWidth="2.4" strokeLinecap="square" />
                </svg>
              )}
            </button>
            <input
              ref={inputRef}
              value={line}
              placeholder="Gõ tin nhắn (có dấu) rồi Gửi"
              onFocus={() => {
                typingRef.current = true;
                setTyping(true);
                stickRef.current = true;
                setScrolledUp(false);
                window.setTimeout(() => termRef.current?.scrollToBottom(), 180);
              }}
              onBlur={() => {
                typingRef.current = false;
                setTyping(false);
                window.setTimeout(() => fitSyncRef.current(), 180);
              }}
              onChange={(ev) => setLine(ev.target.value)}
              onKeyDown={(ev) => {
                if (ev.key === "Enter" && !ev.nativeEvent.isComposing) {
                  ev.preventDefault();
                  sendLine();
                }
              }}
            />
          </div>
          <button onPointerDown={(ev) => ev.preventDefault()} onClick={sendLine}>
            Gửi
          </button>
        </div>
      )}
    </div>
  );
}
