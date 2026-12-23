import { useState } from "react";
import { Menu, MenuItem } from "./ui";

/** The row of menus under the window's title: Tasks, File, Downloads, … */
export function MenuBar({ menus }: { menus: { label: string; items: () => MenuItem[] }[] }) {
  const [open, setOpen] = useState<{ i: number; x: number; y: number } | null>(null);
  const show = (el: HTMLElement, i: number) => {
    const r = el.getBoundingClientRect();
    setOpen({ i, x: r.left, y: r.bottom });
  };
  return (
    <div role="menubar" className="flex items-center h-7 px-1 bg-surface shrink-0">
      {menus.map((m, i) => (
        <button
          key={m.label}
          role="menuitem"
          aria-haspopup="menu"
          aria-expanded={open?.i === i}
          onMouseDown={(e) => (open?.i === i ? setOpen(null) : show(e.currentTarget, i))}
          onMouseEnter={(e) => open && open.i !== i && show(e.currentTarget, i)}
          onKeyDown={(e) => {
            if (["Enter", " ", "ArrowDown"].includes(e.key)) {
              e.preventDefault();
              show(e.currentTarget, i);
            } else if (e.key === "ArrowRight") (e.currentTarget.nextElementSibling as HTMLElement | null)?.focus();
            else if (e.key === "ArrowLeft") (e.currentTarget.previousElementSibling as HTMLElement | null)?.focus();
          }}
          className={`h-6 px-2.5 rounded-lg ${open?.i === i ? "bg-selected" : "hover:bg-hover"}`}
        >
          {m.label}
        </button>
      ))}
      {open && <Menu key={open.i} anchor={open} items={menus[open.i]!.items()} onClose={() => setOpen(null)} />}
    </div>
  );
}
