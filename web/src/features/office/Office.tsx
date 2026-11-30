import { useEffect, useRef, useState } from "react";
import { useStore } from "@/store";
import { topPerformer } from "@/features/kpi/scoring";
import { buildLayout } from "./layout";
import { createScene, p } from "./engine/scene";
import { applyLiveEvent, tick } from "./engine/simulation";
import { devicePoint, deviceToWorld, dragTo, fitView, hitTest, hitTestBookshelf, resetCamera, startDrag, wheelFactor, zoomBy, zoomStep } from "./engine/camera";
import { drawWorld } from "./render/world";
import { goSit, movePlayer, walkToEmployee, walkToPoint } from "./engine/player";
import { ChatPopup, InteractMenu, MENU, type MenuAction } from "./Interact";
import { compose } from "./render/overlay";
import "./office.css";

/**
 * The animated pixel office. React only mounts the canvas and forwards input;
 * the frame loop runs on its own:  simulation (engine/) → pixel world (render/world)
 * → scaled to screen + crisp text (render/overlay).
 */
export function Office({ onOpenGuide, onOpenPc }: { onOpenGuide?: () => void; onOpenPc?: () => void }) {
  const { state, onLive, selectedEmployee, setSelectedEmployee, selectedProject, watching, setWatching } = useStore();
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const wrapRef = useRef<HTMLDivElement>(null);
  const scene = useRef(createScene()).current;
  const stateRef = useRef(state);
  // Interaction with the employee next to the chairman: a menu, then an in-office chat.
  const [menu, setMenu] = useState<{ emp: string; index: number } | null>(null);
  const [chatWith, setChatWith] = useState<string | null>(null);
  // Rest mode (remembered on this device): the chairman sits at the desk, clicks open interactions directly.
  const [resting, setResting] = useState(() => {
    try {
      return localStorage.getItem("aico.resting") === "1";
    } catch {
      return false;
    }
  });
  const menuRef = useRef(menu);
  menuRef.current = menu;
  scene.frozen = !!menu || !!chatWith || !!watching;

  const pick = (action: MenuAction, emp: string) => {
    setMenu(null);
    if (action === "chat") setChatWith(emp);
    else if (action === "profile") setSelectedEmployee(emp);
    else if (action === "screen") setWatching(emp);
  };
  const navMenu = (dir: "up" | "down") => {
    const m = menuRef.current;
    if (!m) return;
    setMenu({ ...m, index: (m.index + (dir === "down" ? 1 : MENU.length - 1)) % MENU.length });
  };
  const openMenuRef = useRef((id: string) => setMenu({ emp: id, index: 0 }));
  useEffect(() => {
    scene.resting = resting;
    try {
      localStorage.setItem("aico.resting", resting ? "1" : "0");
    } catch {
      /* private mode */
    }
    if (resting && scene.playerLayout) goSit(scene, scene.playerLayout);
  }, [resting, scene]);
  const keysRef = useRef({ navMenu, pick });
  keysRef.current = { navMenu, pick };

  // Keyboard only drives the open menu (↑ ↓ Enter) and Esc; the chairman walks where you click.
  useEffect(() => {
    const typing = (t: EventTarget | null) => {
      const el = t as HTMLElement | null;
      return !!el && (el.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(el.tagName));
    };
    const down = (ev: KeyboardEvent) => {
      if (typing(ev.target) || ev.ctrlKey || ev.metaKey || ev.altKey) return;
      if (ev.code === "Escape") {
        setMenu(null);
        setChatWith(null);
        return;
      }
      const m = menuRef.current;
      if (!m) return;
      if (ev.code === "ArrowUp" || ev.code === "ArrowDown") {
        ev.preventDefault();
        keysRef.current.navMenu(ev.code === "ArrowDown" ? "down" : "up");
      } else if (ev.code === "Enter" || ev.code === "NumpadEnter" || ev.code === "Space") {
        ev.preventDefault();
        keysRef.current.pick(MENU[m.index].id, m.emp);
      }
    };
    window.addEventListener("keydown", down);
    return () => window.removeEventListener("keydown", down);
  }, []);

  stateRef.current = state;
  scene.selectedEmployee = selectedEmployee;
  scene.selectedProject = selectedProject;

  useEffect(() => {
    const off = onLive((e) => applyLiveEvent(scene, e));
    return () => {
      off();
    };
  }, [onLive, scene]);

  useEffect(() => {
    const canvas = canvasRef.current!;
    const ctx = canvas.getContext("2d")!;
    const off = document.createElement("canvas");
    const octx = off.getContext("2d")!;
    let raf = 0;
    let last = performance.now();
    let crownAt = 0;
    let actorsAt = 0;
    void document.fonts?.load(`16px VT323`);

    const frame = (now: number) => {
      const dt = Math.min(0.05, (now - last) / 1000);
      last = now;
      const st = stateRef.current;
      if (st) {
        const layout = buildLayout(st.employees.filter((e) => e.enabled));
        scene.bookshelves = layout.bookshelves;
        if (now - crownAt > 1000) {
          scene.crown = topPerformer(st);
          crownAt = now;
        }
        scene.playerLayout = layout;
        movePlayer(scene, layout, dt, now);
        if (scene.arrived) {
          // Walked over to someone after a click: open the interaction menu.
          const id = scene.arrived;
          scene.arrived = null;
          openMenuRef.current(id);
        }
        if (off.width !== p(layout.W) || off.height !== p(layout.H)) {
          off.width = p(layout.W);
          off.height = p(layout.H);
        }
        fitView(scene, canvas, wrapRef.current!, layout);
        const z = scene.view.k.toFixed(2);
        if (canvas.dataset.zoom !== z) canvas.dataset.zoom = z; // for tests / debugging
        if (now - actorsAt > 1000) {
          // Where each person is on screen (CSS pixels), for tests / debugging.
          actorsAt = now;
          const v = scene.view;
          const dpr = window.devicePixelRatio || 1;
          const pos: Record<string, [number, number]> = {};
          for (const a of scene.actors.values()) pos[a.id] = [Math.round((v.ox + a.x * v.scale) / dpr), Math.round((v.oy + (a.y - 18) * v.scale) / dpr)];
          canvas.dataset.actors = JSON.stringify(pos);
        }
        const pl = scene.player;
        if (pl) {
          const pos = `${Math.round(pl.x)},${Math.round(pl.y)}`;
          if (canvas.dataset.player !== pos) canvas.dataset.player = pos;
          if (canvas.dataset.nearby !== (scene.nearby ?? "")) canvas.dataset.nearby = scene.nearby ?? "";
        }
        tick(scene, st, layout, dt, now);
        drawWorld(octx, scene, st, layout, now);
        compose(ctx, off, scene, st, layout, now);
      }
      raf = requestAnimationFrame(frame);
    };
    raf = requestAnimationFrame(frame);

    // Native, non-passive listener: React's onWheel is passive and can't stop the page
    // from scrolling or the browser from zooming the whole page (touchpad pinch / Ctrl+wheel).
    const onWheel = (ev: WheelEvent) => {
      ev.preventDefault();
      zoomBy(scene, canvas, devicePoint(canvas, ev), wheelFactor(ev));
    };
    canvas.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      cancelAnimationFrame(raf);
      canvas.removeEventListener("wheel", onWheel);
    };
  }, [scene]);

  const canvas = () => canvasRef.current!;
  // Active pointers (fingers) for pinch-zoom; kept across renders without causing any.
  const [touches] = useState(() => new Map<number, { x: number; y: number }>());
  const [pinch] = useState(() => ({ dist: 0 }));

  return (
    <div className="office" ref={wrapRef}>
      <canvas
        ref={canvasRef}
        // Pointer events: mouse, pen and touch alike. One finger drags, two fingers pinch-zoom.
        onPointerDown={(ev) => {
          canvas().setPointerCapture(ev.pointerId);
          touches.set(ev.pointerId, devicePoint(canvas(), ev));
          if (touches.size === 1) {
            startDrag(scene, canvas(), devicePoint(canvas(), ev));
          } else if (touches.size === 2) {
            scene.drag = null; // a pinch is never a click
            pinch.dist = spread(touches);
          }
        }}
        onPointerMove={(ev) => {
          const d = devicePoint(canvas(), ev);
          if (touches.has(ev.pointerId)) touches.set(ev.pointerId, d);
          if (touches.size >= 2) {
            const dist = spread(touches);
            if (pinch.dist > 0 && dist > 0) zoomBy(scene, canvas(), middle(touches), dist / pinch.dist);
            pinch.dist = dist;
            return;
          }
          if (ev.pointerType === "mouse") scene.mouse = deviceToWorld(scene, d);
          if (touches.size === 1) dragTo(scene, d);
          const empHit = scene.mouse ? hitTest(scene, scene.mouse) : null;
          const shelfHit = !empHit && scene.mouse ? hitTestBookshelf(scene, scene.mouse) : null;
          scene.hoveredBookshelf = shelfHit ? shelfHit.id : null;
          canvas().style.cursor = scene.drag?.moved ? "grabbing" : empHit || shelfHit ? "pointer" : "grab";
        }}
        onPointerUp={(ev) => {
          touches.delete(ev.pointerId);
          if (touches.size > 0) return;
          pinch.dist = 0;
          const g = scene.drag;
          scene.drag = null;
          if (!g || g.moved) return;
          const wp = deviceToWorld(scene, devicePoint(canvas(), ev));
          const hit = hitTest(scene, wp);
          const l = scene.playerLayout;
          if (hit && l) {
            if (scene.resting) {
              // Resting: no walking, the interaction menu opens right away.
              openMenuRef.current(hit.id);
              return;
            }
            // The chairman walks over to them, then the interaction menu opens.
            setMenu(null);
            walkToEmployee(scene, l, hit.id);
            return;
          }
          const shelf = hitTestBookshelf(scene, wp);
          if (shelf) {
            if (shelf.kind === "pc") onOpenPc?.();
            else onOpenGuide?.();
            return;
          }
          if (scene.playerLayout && !scene.frozen && !scene.resting) walkToPoint(scene, scene.playerLayout, wp);
          setSelectedEmployee(null);
        }}
        onPointerCancel={(ev) => {
          touches.delete(ev.pointerId);
          pinch.dist = 0;
          scene.drag = null;
        }}
        onDoubleClick={() => resetCamera(scene)}
        onPointerLeave={(ev) => {
          if (ev.pointerType !== "mouse") return;
          scene.mouse = null;
          scene.hoveredBookshelf = null;
          if (!touches.size) scene.drag = null;
        }}
      />
      {menu && <InteractMenu empId={menu.emp} index={menu.index} onPick={(a) => pick(a, menu.emp)} />}
      {chatWith && <ChatPopup empId={chatWith} onClose={() => setChatWith(null)} />}
      <div className="zoom-ctl">
        <button
          className={resting ? "on" : undefined}
          aria-pressed={resting}
          title={resting ? "Đang ngồi nghỉ — bấm để đứng dậy đi lại" : "Ngồi nghỉ: ngồi tại bàn, bấm nhân viên là tương tác ngay"}
          aria-label="Ngồi nghỉ"
          onClick={() => setResting((r) => !r)}
        >
          <svg viewBox="0 0 10 10" aria-hidden="true">
            <path d="M2 0h2v5h4v2H7v3H5V7H3v3H1V5h1zM6 3h3v1H6z" />
          </svg>
        </button>
        <button title="Phóng to" aria-label="Phóng to" onClick={() => zoomStep(scene, canvas(), true)}>
          <svg viewBox="0 0 10 10" aria-hidden="true">
            <path d="M4 1h2v3h3v2H6v3H4V6H1V4h3z" />
          </svg>
        </button>
        <button title="Thu nhỏ" aria-label="Thu nhỏ" onClick={() => zoomStep(scene, canvas(), false)}>
          <svg viewBox="0 0 10 10" aria-hidden="true">
            <path d="M1 4h8v2H1z" />
          </svg>
        </button>
        <button title="Vừa khung" aria-label="Vừa khung" onClick={() => resetCamera(scene)}>
          <svg viewBox="0 0 10 10" aria-hidden="true">
            <path d="M0 0h4v2H2v2H0zM6 0h4v4H8V2H6zM0 6h2v2h2v2H0zM8 6h2v4H6V8h2z" />
          </svg>
        </button>
      </div>
    </div>
  );
}

type Pt = { x: number; y: number };
const pts = (m: Map<number, Pt>) => [...m.values()].slice(0, 2);
/** Distance between the first two fingers. */
function spread(m: Map<number, Pt>): number {
  const [a, b] = pts(m);
  return a && b ? Math.hypot(a.x - b.x, a.y - b.y) : 0;
}
/** Point between the first two fingers: the pinch zooms around it. */
function middle(m: Map<number, Pt>): Pt {
  const [a, b] = pts(m);
  return { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 };
}
