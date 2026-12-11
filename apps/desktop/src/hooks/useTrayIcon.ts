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
  const desired = useRef(computeTrayState(runners, daemonOk));
  const request = useRef<Promise<void> | null>(null);
  const wake = useRef<() => void>(() => {});
  const state = computeTrayState(runners, daemonOk);

  useEffect(() => {
    let disposed = false;
    let timer: number | undefined;
    const reconcile = async () => {
      if (disposed || request.current || lastState.current === desired.current) return;
      const requested = desired.current;
      const promise = (async () => {
        try {
          await api.updateTrayIcon(requested);
          lastState.current = requested;
        } catch (error) {
          console.warn("Tray icon update failed:", error);
        }
      })();
      request.current = promise;
      await promise;
      if (request.current === promise) request.current = null;
      if (disposed) {
        wake.current();
        return;
      }
      if (desired.current !== lastState.current) {
        timer = window.setTimeout(() => void reconcile(), desired.current === requested ? 3000 : 0);
      }
    };
    wake.current = () => {
      if (timer !== undefined) window.clearTimeout(timer);
      void reconcile();
    };
    wake.current();
    return () => {
      disposed = true;
      if (timer !== undefined) window.clearTimeout(timer);
      wake.current = () => {};
    };
  }, []);

  useEffect(() => {
    desired.current = state;
    wake.current();
  }, [state]);
}
