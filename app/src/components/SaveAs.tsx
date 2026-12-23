import { useLayoutEffect, useRef } from "react";
import { save } from "@tauri-apps/plugin-dialog";
import { FolderOpen } from "lucide-react";

/** The folder and the name of a whole path. */
export function splitPath(path: string): [string, string] {
  const at = Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/"));
  // "C:\file.zip" is in "C:\", not in "C:".
  return [path.slice(0, at === 2 ? 3 : Math.max(at, 0)), path.slice(at + 1).trim()];
}

/** For a field with a path in it: when it's too long, the end shows, which is the file's name. */
export function useEndShown(path: string) {
  const box = useRef<HTMLInputElement>(null);
  useLayoutEffect(() => {
    const toEnd = () => {
      if (box.current && box.current !== document.activeElement) box.current.scrollLeft = box.current.scrollWidth;
    };
    toEnd();
    addEventListener("resize", toEnd);
    return () => removeEventListener("resize", toEnd);
  }, [path]);
  return box;
}

/** Where a file goes: folder and name in one, as in a "Save as" window. */
export function SaveAs({ value, onChange, disabled }: { value: string; onChange: (path: string) => void; disabled?: boolean }) {
  const box = useEndShown(value);
  const browse = async () => {
    const to = await save({ defaultPath: value || undefined, title: "Save as" });
    if (to) onChange(to);
    box.current?.focus();
  };
  return (
    <div className="flex gap-1.5">
      <input
        ref={box}
        value={value}
        disabled={disabled}
        aria-label="Save as"
        title={value}
        spellCheck={false}
        onChange={(e) => onChange(e.target.value)}
        onFocus={(e) => {
          // Usually it's the name that gets changed.
          const [, name] = splitPath(value);
          const dot = name.lastIndexOf(".");
          e.target.setSelectionRange(value.length - name.length, value.length - (dot > 0 ? name.length - dot : 0));
        }}
        className="flex-1 min-w-0 h-8 px-2.5 rounded-lg border border-line-strong bg-surface outline-none focus:border-accent focus:ring-2 focus:ring-accent/20"
      />
      <button type="button" onClick={browse} disabled={disabled} aria-label="Choose a folder" title="Choose a folder" className="size-8 shrink-0 grid place-items-center rounded-lg border border-line-strong bg-surface text-muted hover:bg-hover hover:text-fg">
        <FolderOpen size={16} />
      </button>
    </div>
  );
}
