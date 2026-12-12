import { useState, useEffect, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import type { RunnerEvent } from "../api/types";

export function useEvents(onEvent?: (event: RunnerEvent) => void) {
  const [lastEvent, setLastEvent] = useState<RunnerEvent | null>(null);

  const callback = useRef(onEvent);
  useEffect(() => {
    callback.current = onEvent;
  }, [onEvent]);

  useEffect(() => {
    let disposed = false;
    let removeListener: (() => void) | undefined;
    let timer: number | undefined;

    const subscribe = async () => {
      try {
        const unlisten = await listen<RunnerEvent>("runner-event", (event) => {
          if (disposed) return;
          setLastEvent(event.payload);
          callback.current?.(event.payload);
        });
        if (disposed) unlisten();
        else removeListener = unlisten;
      } catch (error) {
        // Browser previews have no native bridge; production failures require recovery.
        if (!disposed && "__TAURI_INTERNALS__" in window) {
          console.warn("Runner event subscription failed:", error);
          timer = window.setTimeout(() => void subscribe(), 5000);
        }
      }
    };

    void subscribe();
    return () => {
      disposed = true;
      if (timer !== undefined) window.clearTimeout(timer);
      removeListener?.();
    };
  }, []);

  return { lastEvent };
}
