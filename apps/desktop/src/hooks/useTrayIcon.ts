import { useEffect, useRef } from "react";
import type { RunnerInfo, TrayIconState } from "../api/types";
import { api } from "../api/commands";

function computeTrayState(runners: RunnerInfo[], daemonOk: boolean): TrayIconState {
  if (!daemonOk) return "offline";
  if (runners.some((r) => r.state === "error")) return "error";
  if (runners.some((r) => r.state === "busy")) return "active";
  return "idle";
}

export function useTrayIcon(runners: RunnerInfo[], daemonOk: boolean) {
  const lastState = useRef<TrayIconState | null>(null);
  const desired = useRef<TrayIconState | null>(null);
  const state = computeTrayState(runners, daemonOk);
  desired.current = state;

  useEffect(() => {
    let disposed = false;
    let timer: number | undefined;
    const update = async () => {
      if (disposed || lastState.current === desired.current || desired.current === null) return;
      const requested = desired.current;
      try {
        await api.updateTrayIcon(requested);
        if (!disposed) lastState.current = requested;
      } catch (error) {
        console.warn("Tray icon update failed:", error);
      }
      if (!disposed && desired.current !== lastState.current) {
        timer = window.setTimeout(() => void update(), 3000);
      }
    };
    void update();
    return () => {
      disposed = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [state]);
}
