import { useState, useEffect, useCallback, useRef } from "react";
import { api } from "../api/commands";
import type { JobHistoryEntry } from "../api/types";

export function useJobHistory(runnerId: string | undefined) {
  const [history, setHistory] = useState<JobHistoryEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const refreshGeneration = useRef(0);
  const activeRequest = useRef<{ id: string; promise: Promise<void> } | null>(null);

  const fetchHistory = useCallback((): Promise<void> => {
    if (!runnerId) return Promise.resolve();
    if (activeRequest.current?.id === runnerId) return activeRequest.current.promise;
    const generation = ++refreshGeneration.current;
    setLoading(true);
    const promise = (async () => {
      try {
        const entries = await api.getRunnerHistory(runnerId);
        if (generation === refreshGeneration.current) {
          setHistory(entries);
          setError(null);
        }
      } catch (cause) {
        if (generation === refreshGeneration.current) setError(String(cause));
      } finally {
        if (generation === refreshGeneration.current) setLoading(false);
      }
    })();
    activeRequest.current = { id: runnerId, promise };
    void promise.finally(() => {
      if (activeRequest.current?.promise === promise) activeRequest.current = null;
    });
    return promise;
  }, [runnerId]);

  useEffect(() => {
    refreshGeneration.current += 1;
    setHistory([]);
    setError(null);
    if (!runnerId) {
      setLoading(false);
      return;
    }

    let cancelled = false;
    let timer: number | undefined;
    const poll = async () => {
      await fetchHistory();
      if (!cancelled) {
        timer = window.setTimeout(() => void poll(), 10_000);
      }
    };

    void poll();
    return () => {
      cancelled = true;
      refreshGeneration.current += 1;
      activeRequest.current = null;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [runnerId, fetchHistory]);

  return { history, loading, error, refresh: fetchHistory };
}
