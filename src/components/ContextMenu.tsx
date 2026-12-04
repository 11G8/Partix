// Right-click menu. Opens at the mouse position (kept inside the window), closes on a click
// outside, Escape, scroll or resize. Unavailable items stay visible, greyed out, with the reason
// underneath, like the action buttons.

import { useEffect, useLayoutEffect, useRef, useState } from "react";

export interface MenuItem {
  label: string;
  /** Why the item is unavailable, or null when it can be used. */
  blocked: string | null;
  danger?: boolean;
  onClick: () => void;
}

export interface MenuState {
  x: number;
  y: number;
  title: string;
  items: MenuItem[];
}

interface Props {
  menu: MenuState;
  onClose: () => void;
}

export default function ContextMenu({ menu, onClose }: Props) {
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ left: menu.x, top: menu.y });

  // Keep the menu inside the window once its size is known.
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const { width, height } = el.getBoundingClientRect();
    setPos({
      left: Math.max(4, Math.min(menu.x, window.innerWidth - width - 4)),
      top: Math.max(4, Math.min(menu.y, window.innerHeight - height - 4)),
    });
  }, [menu.x, menu.y]);

  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey);
    window.addEventListener("scroll", onClose, true);
    window.addEventListener("resize", onClose);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("scroll", onClose, true);
      window.removeEventListener("resize", onClose);
    };
  }, [onClose]);

  return (
    <div
      ref={ref}
      role="menu"
      className="fixed z-40 min-w-52 max-w-72 rounded-md border border-neutral-700 bg-neutral-900 py-1 text-sm shadow-2xl"
      style={{ left: pos.left, top: pos.top }}
      onContextMenu={(e) => e.preventDefault()}
    >
      <p className="truncate border-b border-neutral-800 px-3 pb-1.5 pt-1 text-xs text-neutral-500">
        {menu.title}
      </p>
      {menu.items.map((item) => (
        <button
          key={item.label}
          type="button"
          role="menuitem"
          disabled={item.blocked !== null}
          onClick={() => {
            onClose();
            item.onClick();
          }}
          className={`block w-full px-3 py-1.5 text-left ${
            item.blocked !== null
              ? "cursor-not-allowed text-neutral-600"
              : item.danger
                ? "text-red-300 hover:bg-red-950/60"
                : "text-neutral-200 hover:bg-neutral-800"
          }`}
        >
          {item.label}
          {item.blocked !== null && (
            <span className="block text-[11px] leading-tight text-neutral-600">{item.blocked}</span>
          )}
        </button>
      ))}
    </div>
  );
}
