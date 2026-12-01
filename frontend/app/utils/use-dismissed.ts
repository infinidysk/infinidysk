import { useEffect, useState } from "react";

/** Whether a notice was dismissed, kept in localStorage under `key`. */
export function useDismissed(key: string): [dismissed: boolean, dismiss: () => void] {
  // Hidden until mounted: localStorage is browser-only, and dismissed users must not see a flash.
  const [dismissed, setDismissed] = useState(true);

  useEffect(() => {
    try {
      setDismissed(globalThis.localStorage?.getItem(key) === "true");
    } catch {
      setDismissed(false);
    }
  }, [key]);

  const dismiss = () => {
    setDismissed(true);
    try {
      globalThis.localStorage?.setItem(key, "true");
    } catch {
      /* ignore quota / private mode */
    }
  };

  return [dismissed, dismiss];
}
