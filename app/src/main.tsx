import React, { useEffect, useState } from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import "./index.css";
import { ToastProvider } from "./components/ui";
import Main from "./views/Main";
import Progress from "./views/Progress";
import Capture from "./views/Capture";
import Video from "./views/Video";
import Grabber from "./views/Grabber";
import Browsers from "./views/Browsers";

// Each Tauri window loads index.html#/<route>/<param>.
function Route() {
  const [hash, setHash] = useState(window.location.hash);
  useEffect(() => {
    const f = () => setHash(window.location.hash);
    window.addEventListener("hashchange", f);
    return () => window.removeEventListener("hashchange", f);
  }, []);
  const [, route, param, more] = hash.split("/");
  switch (route) {
    case "spare":
      return <Spare />;
    case "progress":
      return <Progress id={Number(param)} finished={more === "finished"} />;
    case "capture":
      return <Capture token={param} />;
    case "video":
      return <Video token={param} />;
    case "grabber":
      return <Grabber token={param} />;
    case "browsers":
      return <Browsers selected={(param ?? "").split(",").filter(Boolean)} />;
    default:
      return <Main />;
  }
}

/** A hidden, preloaded window waiting to become the next dialog (see windows.rs). */
function Spare() {
  useEffect(() => {
    const win = getCurrentWebviewWindow();
    const un = win.listen<[string, string]>("spare-open", (e) => {
      const [label, route] = e.payload;
      if (label === win.label) window.location.hash = `#${route}`;
    });
    un.then(() => invoke("spare_ready"));
    return () => void un.then((f) => f());
  }, []);
  return null;
}

// Native-app feel: no browser context menu outside text fields.
window.addEventListener("contextmenu", (e) => {
  const t = e.target as HTMLElement;
  if (!t.closest("input, textarea")) e.preventDefault();
});

async function boot() {
  // Plain-browser preview during development: fake the Rust backend.
  if (import.meta.env.DEV && !("__TAURI_INTERNALS__" in window && (window as any).__TAURI_INTERNALS__?.invoke)) {
    (await import("./dev/mockBackend")).installMockBackend();
  }
  // Reuse the root if hot reload runs this file again during development.
  const w = window as unknown as { __swoopRoot?: ReactDOM.Root };
  w.__swoopRoot ??= ReactDOM.createRoot(document.getElementById("root") as HTMLElement);
  w.__swoopRoot.render(
    <React.StrictMode>
      <ToastProvider>
        <Route />
      </ToastProvider>
    </React.StrictMode>,
  );
}
boot();
