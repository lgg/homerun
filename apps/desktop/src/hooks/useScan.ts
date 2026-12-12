import { useState, useEffect, useCallback, useRef } from "react";
import { listen, type Event } from "@tauri-apps/api/event";
import type { DiscoveredRepo, ScanProgressEvent } from "../api/types";
import { api } from "../api/commands";

interface ScanOptions {
  workspacePath: string | null;
  authenticated: boolean;
}

export function useScan() {
  const [discoveredRepos, setDiscoveredRepos] = useState<DiscoveredRepo[]>([]);
  const [scanning, setScanning] = useState(false);
  const [lastScanAt, setLastScanAt] = useState<string | null>(null);
  const [scanError, setScanError] = useState<string | null>(null);
  const [progressText, setProgressText] = useState<string | null>(null);
  const activeScanIds = useRef(new Set<string>());
  const expectedScanIds = useRef(new Set<string>());
  const terminalScanIds = useRef(new Set<string>());
  const earlyTerminalEvents = useRef(new Map<string, ScanProgressEvent>());
  const launchPending = useRef(false);
  const finishing = useRef(false);
  const resultsGeneration = useRef(0);
  const scanGeneration = useRef(0);
  const scanningRef = useRef(false);
  const cancelRequested = useRef(false);
  const progressUnlisten = useRef<(() => void) | null>(null);
  const mounted = useRef(true);

  const releaseProgressListener = useCallback(() => {
    const unlisten = progressUnlisten.current;
    progressUnlisten.current = null;
    unlisten?.();
  }, []);

  const appendFailure = useCallback((data: ScanProgressEvent) => {
    if (!mounted.current) return;
    const message = data.message ?? "Unknown scan error";
    setScanError((current) =>
      [current, `${data.scan_type} scan failed: ${message}`].filter(Boolean).join("\n"),
    );
  }, []);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      resultsGeneration.current += 1;
      scanGeneration.current += 1;
      launchPending.current = false;
      finishing.current = false;
      scanningRef.current = false;
      earlyTerminalEvents.current.clear();
      releaseProgressListener();
    };
  }, [releaseProgressListener]);

  const refreshResults = useCallback(async () => {
    const generation = ++resultsGeneration.current;
    try {
      const results = await api.getScanResults();
      if (mounted.current && generation === resultsGeneration.current) {
        setDiscoveredRepos(results?.merged_results ?? []);
        setLastScanAt(results?.last_scan_at ?? null);
      }
    } catch (error) {
      if (mounted.current && generation === resultsGeneration.current) {
        setScanError((current) => current ?? String(error));
      }
    }
  }, []);

  const finishIfIdle = useCallback(async () => {
    if (
      !scanningRef.current ||
      launchPending.current ||
      activeScanIds.current.size > 0 ||
      finishing.current
    )
      return;
    const generation = scanGeneration.current;
    finishing.current = true;
    await refreshResults();
    if (!mounted.current || generation !== scanGeneration.current) return;
    finishing.current = false;
    scanningRef.current = false;
    cancelRequested.current = false;
    expectedScanIds.current.clear();
    terminalScanIds.current.clear();
    earlyTerminalEvents.current.clear();
    releaseProgressListener();
    setScanning(false);
    setProgressText(null);
  }, [refreshResults, releaseProgressListener]);

  useEffect(() => {
    void refreshResults();
  }, [refreshResults]);

  const handleProgress = useCallback(
    (event: Event<string>) => {
      try {
        const data: ScanProgressEvent = JSON.parse(event.payload);
        if (!scanningRef.current) return;

        // Events can belong to another window or a previous scan. Before
        // the start command returns, retain terminal results only; never
        // expose progress/errors or cancel IDs not yet proven to be ours.
        if (launchPending.current) {
          if (data.type === "done" || data.type === "cancelled" || data.type === "failed") {
            if (!earlyTerminalEvents.current.has(data.scan_id)) {
              earlyTerminalEvents.current.set(data.scan_id, data);
            }
          }
          return;
        }
        if (!expectedScanIds.current.has(data.scan_id)) return;

        if (data.type === "started") {
          if (terminalScanIds.current.has(data.scan_id)) return;
          activeScanIds.current.add(data.scan_id);
          if (mounted.current) {
            setProgressText(`Starting ${data.scan_type} scan (${data.total} repositories)...`);
          }
          return;
        }

        if (!activeScanIds.current.has(data.scan_id)) return;

        switch (data.type) {
          case "checking":
            if (mounted.current) {
              setProgressText(
                `Scanning ${data.repo} (${data.index}/${data.total}) via ${data.scan_type} discovery...`,
              );
            }
            break;
          case "found":
            if (mounted.current) setProgressText(`Found ${data.full_name}`);
            break;
          case "warning":
            if (mounted.current) {
              setScanError((current) =>
                [current, `${data.repo ?? data.scan_type}: ${data.message}`]
                  .filter(Boolean)
                  .join("\n"),
              );
            }
            break;
          case "done":
          case "cancelled":
            terminalScanIds.current.add(data.scan_id);
            activeScanIds.current.delete(data.scan_id);
            void finishIfIdle();
            break;
          case "failed":
            terminalScanIds.current.add(data.scan_id);
            activeScanIds.current.delete(data.scan_id);
            appendFailure(data);
            void finishIfIdle();
            break;
        }
      } catch (error) {
        if (mounted.current) setScanError(`Invalid scan progress event: ${String(error)}`);
      }
    },
    [appendFailure, finishIfIdle],
  );

  const runScan = useCallback(
    async (options: ScanOptions) => {
      const { workspacePath, authenticated } = options;

      if (scanningRef.current || launchPending.current) return;
      if (!workspacePath && !authenticated) {
        setScanError("Configure a workspace path or sign in to scan.");
        return;
      }

      const generation = ++scanGeneration.current;
      resultsGeneration.current += 1;
      const ownsScan = () => mounted.current && generation === scanGeneration.current;

      activeScanIds.current.clear();
      expectedScanIds.current.clear();
      terminalScanIds.current.clear();
      earlyTerminalEvents.current.clear();
      cancelRequested.current = false;
      launchPending.current = true;
      scanningRef.current = true;
      setScanning(true);
      setScanError(null);
      setProgressText("Starting scan...");

      try {
        // Install the event listener before asking the daemon to start. A very
        // fast scan can otherwise emit its terminal event before the async
        // Tauri subscription is ready, leaving the page stuck in scanning.
        const unlisten = await listen<string>("scan-progress", (event) => {
          if (ownsScan()) handleProgress(event);
        });
        if (!ownsScan()) {
          unlisten();
          return;
        }
        releaseProgressListener();
        progressUnlisten.current = unlisten;

        const scanIds = await api.startScan(workspacePath, authenticated);
        if (!ownsScan()) {
          await Promise.allSettled(scanIds.map((scanId) => api.cancelScan(scanId)));
          return;
        }

        const returnedIds = new Set(scanIds);
        expectedScanIds.current = returnedIds;
        for (const id of returnedIds) {
          if (earlyTerminalEvents.current.has(id)) terminalScanIds.current.add(id);
        }
        activeScanIds.current = new Set(
          scanIds.filter((scanId) => !terminalScanIds.current.has(scanId)),
        );
        launchPending.current = false;

        for (const [scanId, terminalEvent] of earlyTerminalEvents.current) {
          if (returnedIds.has(scanId) && terminalEvent.type === "failed") {
            appendFailure(terminalEvent);
          }
        }
        earlyTerminalEvents.current.clear();

        if (cancelRequested.current) {
          setProgressText("Cancelling scan...");
          const results = await Promise.allSettled(
            [...activeScanIds.current].map((scanId) => api.cancelScan(scanId)),
          );
          const failures = results.filter((result) => result.status === "rejected");
          if (failures.length > 0 && ownsScan()) {
            setScanError((current) =>
              [current, `Failed to cancel ${failures.length} scan operation(s).`]
                .filter(Boolean)
                .join("\n"),
            );
          }
        }
        if (ownsScan()) await finishIfIdle();
      } catch (error) {
        if (!ownsScan()) return;
        launchPending.current = false;
        activeScanIds.current.clear();
        expectedScanIds.current.clear();
        terminalScanIds.current.clear();
        earlyTerminalEvents.current.clear();
        cancelRequested.current = false;
        scanningRef.current = false;
        releaseProgressListener();
        if (mounted.current) {
          setScanError(String(error));
          setScanning(false);
          setProgressText(null);
        }
      }
    },
    [appendFailure, finishIfIdle, handleProgress, releaseProgressListener],
  );

  const cancelScan = useCallback(async () => {
    if (!scanningRef.current) return;
    const generation = scanGeneration.current;
    cancelRequested.current = true;
    const ids = [...activeScanIds.current];
    setProgressText("Cancelling scan...");
    if (ids.length === 0) return;
    const results = await Promise.allSettled(ids.map((id) => api.cancelScan(id)));
    const failures = results.filter((result) => result.status === "rejected");
    if (
      failures.length > 0 &&
      mounted.current &&
      generation === scanGeneration.current &&
      scanningRef.current
    ) {
      setScanError((current) =>
        [current, `Failed to cancel ${failures.length} scan operation(s).`]
          .filter(Boolean)
          .join("\n"),
      );
    }
  }, []);

  const clearResults = useCallback(() => {
    resultsGeneration.current += 1;
    setDiscoveredRepos([]);
    setLastScanAt(null);
    setScanError(null);
    setProgressText(null);
  }, []);

  return {
    discoveredRepos,
    scanning,
    lastScanAt,
    scanError,
    progressText,
    runScan,
    cancelScan,
    clearResults,
  };
}
