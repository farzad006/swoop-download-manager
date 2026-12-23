import { useEffect, useState } from "react";
import { Globe } from "lucide-react";
import { api, Download } from "../api";
import { Button, TextInput } from "./ui";

export const isLink = (s: string) => /^https?:\/\/\S+$/i.test(s);

/** A link that stopped working: how to get a new one, which is filled in as soon as it's on the clipboard. */
export function useNewLink(item: Download): [string, (url: string) => void] {
  const [url, setUrl] = useState("");
  useEffect(() => {
    const look = () => void api.clipboardLink().then((l) => l && l !== item.url && l !== item.pageUrl && setUrl(l)).catch(() => {});
    look();
    window.addEventListener("focus", look);
    return () => window.removeEventListener("focus", look);
  }, [item.url, item.pageUrl]);
  return [url, setUrl];
}

export function FixSteps({ item, url, onUrl, onError }: { item: Download; url: string; onUrl: (url: string) => void; onError: (e: string) => void }) {
  return (
    <>
      <ol className="space-y-1 mb-2.5 list-decimal pl-5">
        <li>
          Open the page you got it from
          {item.pageUrl ? (
            <Button size="sm" icon={Globe} className="ml-2 !h-6" onClick={() => api.openPage(item.id).catch((e) => onError(String(e)))}>Open the page</Button>
          ) : (
            "."
          )}
        </li>
        <li>Copy its download link there (sign in first if the site needs it).</li>
        <li>Come back here: the new address is filled in by itself.</li>
      </ol>
      <TextInput className="w-full" placeholder="https://" aria-label="New address" value={url} onChange={(e) => onUrl(e.target.value)} />
    </>
  );
}
