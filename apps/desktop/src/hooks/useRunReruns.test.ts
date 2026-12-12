import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useRunReruns } from "./useRunReruns";
import type { JobHistoryEntry, RunStatusResponse } from "../api/types";
import { canonicalRunUrl } from "../utils/runIdentity";

vi.mock("../api/commands", () => ({
  api: { getRunStatus: vi.fn(), rerunWorkflow: vi.fn() },
}));

import { api } from "../api/commands";

const mock = vi.mocked(api);
const run = "https://github.com/owner/repo/actions/runs/123";
const job = run + "/job/456";
const rows: JobHistoryEntry[] = [
  {
    job_name: "a",
    started_at: "2026-01-01T00:00:00Z",
    completed_at: "2026-01-01T00:01:00Z",
    succeeded: false,
    steps: [],
    job_number: 1,
    run_url: job,
  },
  {
    job_name: "b",
    started_at: "2026-01-01T00:02:00Z",
    completed_at: "2026-01-01T00:03:00Z",
    succeeded: false,
    steps: [],
    job_number: 2,
    run_url: run + "/job/789",
  },
];
const status = (run_attempt: number, status: string): RunStatusResponse => ({
  run_attempt,
  status,
  conclusion: status === "completed" ? "failure" : null,
});

describe("workflow reruns", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vi.useFakeTimers();
    mock.getRunStatus.mockResolvedValue(status(3, "completed"));
    mock.rerunWorkflow.mockResolvedValue(undefined);
  });
  afterEach(() => vi.useRealTimers());

  it("uses the same run identity for different jobs and rejects foreign URLs", () => {
    expect(canonicalRunUrl(job)).toBe(run);
    expect(canonicalRunUrl(rows[1].run_url)).toBe(run);
    expect(canonicalRunUrl("https://example.com/owner/repo/actions/runs/123")).toBeNull();
  });

  it("coalesces immediate requests and waits for the new attempt to start", async () => {
    const { result, unmount } = renderHook(() => useRunReruns("r1", rows, true));
    await act(async () => {
      await Promise.all([
        result.current.requestRerun(job),
        result.current.requestRerun(rows[1].run_url!),
      ]);
    });
    expect(mock.rerunWorkflow).toHaveBeenCalledTimes(1);
    expect(mock.rerunWorkflow).toHaveBeenCalledWith("r1", run, 3);
    expect(result.current.tracked.get(run)).toEqual({ state: "queued", expectedAttempt: 4 });
    await act(async () => vi.advanceTimersByTimeAsync(10_000));
    expect(result.current.tracked.has(run)).toBe(true);
    for (const phase of ["requested", "pending", "queued", "waiting"]) {
      mock.getRunStatus.mockResolvedValue(status(4, phase));
      await act(async () => vi.advanceTimersByTimeAsync(10_000));
      expect(result.current.tracked.has(run)).toBe(true);
    }
    mock.getRunStatus.mockResolvedValue(status(4, "in_progress"));
    await act(async () => vi.advanceTimersByTimeAsync(10_000));
    expect(result.current.tracked.has(run)).toBe(false);
    unmount();
  });

  it("retains tracking across incomplete history reads and prunes confirmed deleted runs", async () => {
    const { result, rerender, unmount } = renderHook(
      (props: { history: JobHistoryEntry[]; confirmed: boolean }) =>
        useRunReruns("r1", props.history, props.confirmed),
      { initialProps: { history: rows, confirmed: true } },
    );
    await act(async () => result.current.requestRerun(job));
    rerender({ history: [], confirmed: false });
    expect(result.current.tracked.has(run)).toBe(true);
    rerender({ history: [], confirmed: true });
    expect(result.current.tracked.has(run)).toBe(false);
    unmount();
  });

  it("does not submit a delayed request after runner navigation", async () => {
    let finish!: (value: RunStatusResponse) => void;
    mock.getRunStatus.mockReturnValueOnce(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    const { result, rerender, unmount } = renderHook(
      (runnerId: string) => useRunReruns(runnerId, rows, true),
      { initialProps: "r1" },
    );
    let request!: Promise<void>;
    act(() => {
      request = result.current.requestRerun(job);
    });
    rerender("r2");
    await act(async () => {
      finish(status(3, "completed"));
      await request;
    });
    expect(mock.rerunWorkflow).not.toHaveBeenCalled();
    expect(result.current.tracked.size).toBe(0);
    unmount();
  });

  it("does not request another attempt if the upstream run is not completed", async () => {
    mock.getRunStatus.mockResolvedValue(status(4, "pending"));
    const { result, unmount } = renderHook(() => useRunReruns("r1", rows, true));
    await act(async () => result.current.requestRerun(job));
    expect(mock.rerunWorkflow).not.toHaveBeenCalled();
    expect(result.current.error).toContain("confirmed completed");
    expect(result.current.tracked.size).toBe(0);
    unmount();
  });
});
