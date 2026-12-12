import { useState, useEffect, useCallback, useRef } from "react";
import { api } from "../api/commands";
import type { JobHistoryEntry } from "../api/types";

export function useJobHistory(runnerId: string | undefined) {
  const [history, setHistory] = useState<JobHistoryEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [persistencePending, setPersistencePending] = useState<boolean | null>(null);
  const [error, setError] = useState<string | null>(null);
  const refreshGeneration = useRef(0);
  const activeRequest = useRef<{ id: string; promise: Promise<void>; queued: boolean } | null>(
    null,
  );

  const fetchHistory = useCallback((): Promise<void> => {
    if (!runnerId) return Promise.resolve();
    if (activeRequest.current?.id === runnerId) {
      activeRequest.current.queued = true;
      return activeRequest.current.promise;
    }
    const generation = ++refreshGeneration.current;
    setLoading(true);
    const promise = (async () => {
      do {
        if (activeRequest.current?.id === runnerId) activeRequest.current.queued = false;
        try {
          const snapshot = await api.getHistorySnapshot(runnerId);
          if (generation === refreshGeneration.current) {
            setHistory(snapshot.entries);
            setPersistencePending(snapshot.persistence_pending);
            setError(null);
          }
        } catch (cause) {
          if (generation === refreshGeneration.current) {
            setError(String(cause));
            setPersistencePending(null);
          }
        }
      } while (generation === refreshGeneration.current && activeRequest.current?.queued);
      if (generation === refreshGeneration.current) setLoading(false);
    })();
    activeRequest.current = { id: runnerId, promise, queued: false };
    void promise.finally(() => {
      if (activeRequest.current?.promise === promise) activeRequest.current = null;
    });
    return promise;
  }, [runnerId]);

  useEffect(() => {
    refreshGeneration.current += 1;
    setHistory([]);
    setPersistencePending(null);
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

  return { history, loading, error, persistencePending, refresh: fetchHistory };
}
