import { useEffect, useRef, useState } from "react";
import { api } from "../api/commands";
import type { JobHistoryEntry } from "../api/types";
import { canonicalRunUrl } from "../utils/runIdentity";

type Tracked = { state: "loading" } | { state: "queued"; expectedAttempt: number };

export function useRunReruns(
  runnerId: string | undefined,
  history: JobHistoryEntry[],
  historyConfirmed: boolean,
) {
  const active = useRef(new Map<string, Tracked>());
  const generation = useRef(0);
  const [tracked, setTracked] = useState(new Map<string, Tracked>());
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    generation.current += 1;
    active.current = new Map();
    setTracked(new Map());
    setError(null);
    return () => {
      generation.current += 1;
      active.current.clear();
    };
  }, [runnerId]);

  useEffect(() => {
    if (!historyConfirmed) return;
    const present = new Set(history.map((entry) => canonicalRunUrl(entry.run_url)));
    let changed = false;
    for (const key of active.current.keys()) {
      if (!present.has(key)) {
        active.current.delete(key);
        changed = true;
      }
    }
    if (changed) setTracked(new Map(active.current));
  }, [history, historyConfirmed, runnerId]);

  async function requestRerun(value: string) {
    const runUrl = canonicalRunUrl(value);
    if (!runnerId || !runUrl || active.current.has(runUrl)) return;
    const scope = generation.current;
    const reservation: Tracked = { state: "loading" };
    active.current.set(runUrl, reservation);
    setTracked(new Map(active.current));
    setError(null);
    const ownsReservation = () =>
      generation.current === scope && active.current.get(runUrl) === reservation;
    try {
      const baseline = await api.getRunStatus(runnerId, runUrl);
      if (!ownsReservation()) return;
      if (
        baseline.status !== "completed" ||
        !Number.isSafeInteger(baseline.run_attempt) ||
        baseline.run_attempt < 1
      ) {
        throw new Error("Cannot rerun until the current workflow attempt is confirmed completed");
      }
      await api.rerunWorkflow(runnerId, runUrl, baseline.run_attempt);
      if (!ownsReservation()) return;
      active.current.set(runUrl, {
        state: "queued",
        expectedAttempt: baseline.run_attempt + 1,
      });
    } catch (cause) {
      if (!ownsReservation()) return;
      active.current.delete(runUrl);
      setError(String(cause));
    }
    setTracked(new Map(active.current));
  }

  useEffect(() => {
    if (!runnerId) return;
    const queued = [...tracked].filter(
      (entry): entry is [string, Extract<Tracked, { state: "queued" }>] =>
        entry[1].state === "queued",
    );
    if (!queued.length) return;
    let cancelled = false;
    let timer: number | undefined;
    const poll = async () => {
      let changed = false;
      let statusError: string | null = null;
      for (const [runUrl, request] of queued) {
        if (cancelled) return;
        try {
          const status = await api.getRunStatus(runnerId, runUrl);
          if (cancelled) return;
          if (active.current.get(runUrl) !== request) continue;
          if (!Number.isSafeInteger(status.run_attempt) || status.run_attempt < 1) {
            throw new Error("GitHub workflow attempt unavailable");
          }
          if (
            status.run_attempt >= request.expectedAttempt &&
            (status.status === "in_progress" || status.status === "completed")
          ) {
            active.current.delete(runUrl);
            changed = true;
          }
        } catch (cause) {
          if (cancelled) return;
          statusError = String(cause);
        }
      }
      if (cancelled) return;
      setError(statusError);
      if (changed) setTracked(new Map(active.current));
      timer = window.setTimeout(() => void poll(), 10_000);
    };
    timer = window.setTimeout(() => void poll(), 10_000);
    return () => {
      cancelled = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [runnerId, tracked]);

  return { tracked, requestRerun, error };
}
