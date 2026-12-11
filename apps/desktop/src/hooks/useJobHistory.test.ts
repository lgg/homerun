import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useJobHistory } from "./useJobHistory";

vi.mock("../api/commands", () => ({
  api: { getRunnerHistory: vi.fn() },
}));

import { api } from "../api/commands";

const mockedApi = vi.mocked(api);

describe("useJobHistory", () => {
  it("reports a failed history request and clears the error after recovery", async () => {
    mockedApi.getRunnerHistory.mockRejectedValueOnce(new Error("offline")).mockResolvedValue([]);
    const { result, unmount } = renderHook(() => useJobHistory("runner-1"));
    await act(async () => Promise.resolve());
    expect(result.current.error).toContain("offline");
    await act(async () => result.current.refresh());
    expect(result.current.error).toBeNull();
    unmount();
  });

  beforeEach(() => vi.clearAllMocks());
  afterEach(() => vi.useRealTimers());

  it("coalesces manual refreshes and fetches again after the active request", async () => {
    let finish: ((entries: Awaited<ReturnType<typeof api.getRunnerHistory>>) => void) | undefined;
    mockedApi.getRunnerHistory
      .mockReturnValueOnce(
        new Promise((resolve) => {
          finish = resolve;
        }),
      )
      .mockResolvedValue([]);
    const { result, unmount } = renderHook(() => useJobHistory("runner-1"));
    let refresh: Promise<void> | undefined;
    act(() => {
      refresh = result.current.refresh();
      void result.current.refresh();
    });
    expect(mockedApi.getRunnerHistory).toHaveBeenCalledTimes(1);
    await act(async () => {
      finish?.([]);
      await refresh;
    });
    expect(mockedApi.getRunnerHistory).toHaveBeenCalledTimes(2);
    unmount();
  });

  it("does not overlap a slow history request", async () => {
    vi.useFakeTimers();
    let resolveFirst:
      ((value: Awaited<ReturnType<typeof api.getRunnerHistory>>) => void) | undefined;
    mockedApi.getRunnerHistory
      .mockReturnValueOnce(
        new Promise((resolve) => {
          resolveFirst = resolve;
        }),
      )
      .mockResolvedValue([]);

    const { unmount } = renderHook(() => useJobHistory("runner-1"));
    await act(async () => Promise.resolve());
    expect(mockedApi.getRunnerHistory).toHaveBeenCalledTimes(1);

    act(() => vi.advanceTimersByTime(30_000));
    expect(mockedApi.getRunnerHistory).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveFirst?.([]);
      await Promise.resolve();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(mockedApi.getRunnerHistory).toHaveBeenCalledTimes(2);
    unmount();
  });
});
