import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { StepsResponse } from "../api/types";
import { useJobSteps } from "./useJobSteps";

vi.mock("../api/commands", () => ({
  api: {
    getRunnerSteps: vi.fn(),
    getStepLogs: vi.fn(),
  },
}));

import { api } from "../api/commands";

const mockedApi = vi.mocked(api);

describe("useJobSteps", () => {
  beforeEach(() => vi.clearAllMocks());
  afterEach(() => vi.useRealTimers());

  it("refetches final logs when a step was expanded before its status was known", async () => {
    let resolveSteps: ((value: Awaited<ReturnType<typeof api.getRunnerSteps>>) => void) | undefined;
    mockedApi.getRunnerSteps.mockReturnValue(
      new Promise((resolve) => {
        resolveSteps = resolve;
      }),
    );
    mockedApi.getStepLogs
      .mockResolvedValueOnce({ step_number: 1, step_name: "Build", lines: ["partial"] })
      .mockResolvedValueOnce({ step_number: 1, step_name: "Build", lines: ["final"] });

    const { result, unmount } = renderHook(() => useJobSteps("runner-1", true));

    act(() => result.current.toggleStep(1));
    await waitFor(() => expect(result.current.stepLogs[1]).toEqual(["partial"]));

    await act(async () => {
      resolveSteps?.({
        job_name: "CI",
        steps_discovered: 1,
        steps: [
          {
            number: 1,
            name: "Build",
            status: "succeeded",
            started_at: "2026-07-31T10:00:00Z",
            completed_at: "2026-07-31T10:00:05Z",
          },
        ],
      });
      await Promise.resolve();
    });

    await waitFor(() => expect(result.current.stepLogs[1]).toEqual(["final"]));
    expect(mockedApi.getStepLogs).toHaveBeenCalledTimes(2);
    unmount();
  });

  it("clears busy runner steps and logs when switching to another busy runner", async () => {
    const first: StepsResponse = {
      job_name: "Old job",
      steps_discovered: 1,
      steps: [
        { number: 1, name: "Old step", status: "running", started_at: null, completed_at: null },
      ],
    };
    let finishNew!: (data: StepsResponse) => void;
    mockedApi.getRunnerSteps.mockResolvedValueOnce(first).mockReturnValueOnce(
      new Promise<StepsResponse>((resolve) => {
        finishNew = resolve;
      }),
    );
    mockedApi.getStepLogs.mockResolvedValue({
      step_number: 1,
      step_name: "Old step",
      lines: ["old"],
    });
    const { result, rerender, unmount } = renderHook(({ id }) => useJobSteps(id, true), {
      initialProps: { id: "runner-1" },
    });
    await waitFor(() => expect(result.current.jobName).toBe("Old job"));
    act(() => result.current.toggleStep(1));
    await waitFor(() => expect(result.current.stepLogs[1]).toEqual(["old"]));
    rerender({ id: "runner-2" });
    expect(result.current.steps).toEqual([]);
    expect(result.current.stepLogs).toEqual({});
    expect(result.current.expandedStep).toBeNull();
    expect(mockedApi.getStepLogs).not.toHaveBeenCalledWith("runner-2", 1);
    await act(async () => finishNew({ job_name: "New job", steps_discovered: 0, steps: [] }));
    expect(result.current.jobName).toBe("New job");
    unmount();
  });

  it("clears cached steps when the same busy runner begins a new execution", async () => {
    const job: StepsResponse = {
      job_name: "Same job",
      steps_discovered: 1,
      steps: [
        { number: 1, name: "Build", status: "succeeded", started_at: null, completed_at: null },
      ],
    };
    mockedApi.getRunnerSteps.mockResolvedValue(job);
    mockedApi.getStepLogs
      .mockResolvedValueOnce({ step_number: 1, step_name: "Build", lines: ["first"] })
      .mockResolvedValueOnce({ step_number: 1, step_name: "Build", lines: ["second"] });
    const { result, rerender, unmount } = renderHook(
      ({ execution }) => useJobSteps("runner-1", true, execution),
      { initialProps: { execution: "execution-1" } },
    );
    await waitFor(() => expect(result.current.steps).toEqual(job.steps));
    act(() => result.current.toggleStep(1));
    await waitFor(() => expect(result.current.stepLogs[1]).toEqual(["first"]));
    rerender({ execution: "execution-2" });
    expect(result.current.expandedStep).toBeNull();
    expect(result.current.stepLogs).toEqual({});
    await waitFor(() => expect(result.current.steps).toEqual(job.steps));
    act(() => result.current.toggleStep(1));
    await waitFor(() => expect(result.current.stepLogs[1]).toEqual(["second"]));
    expect(mockedApi.getStepLogs).toHaveBeenCalledTimes(2);
    unmount();
  });

  it("retries a failed terminal step log request", async () => {
    vi.useFakeTimers();
    mockedApi.getRunnerSteps.mockResolvedValue({
      job_name: "CI",
      steps_discovered: 1,
      steps: [
        {
          number: 1,
          name: "Build",
          status: "succeeded",
          started_at: null,
          completed_at: null,
        },
      ],
    });
    mockedApi.getStepLogs
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue({ step_number: 1, step_name: "Build", lines: ["final"] });
    const { result, unmount } = renderHook(() => useJobSteps("runner-1", true));
    await act(async () => Promise.resolve());
    await act(async () => result.current.toggleStep(1));
    expect(result.current.logError).toContain("offline");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(result.current.stepLogs[1]).toEqual(["final"]);
    expect(result.current.logError).toBeNull();
    unmount();
  });

  it("does not reuse terminal logs for the same step number in a later job", async () => {
    vi.useFakeTimers();
    const firstJob: StepsResponse = {
      job_name: "CI",
      steps_discovered: 1,
      steps: [
        {
          number: 1,
          name: "Build",
          status: "succeeded",
          started_at: "2026-07-31T10:00:00Z",
          completed_at: "2026-07-31T10:00:05Z",
        },
      ],
    };
    const secondJob: StepsResponse = {
      ...firstJob,
      steps: [
        {
          ...firstJob.steps[0],
          started_at: "2026-07-31T11:00:00Z",
          completed_at: "2026-07-31T11:00:05Z",
        },
      ],
    };
    mockedApi.getRunnerSteps.mockResolvedValueOnce(firstJob).mockResolvedValue(secondJob);
    mockedApi.getStepLogs
      .mockResolvedValueOnce({ step_number: 1, step_name: "Build", lines: ["first job"] })
      .mockResolvedValueOnce({ step_number: 1, step_name: "Build", lines: ["second job"] });

    const { result, unmount } = renderHook(() => useJobSteps("runner-1", true));
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    act(() => result.current.toggleStep(1));
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.stepLogs[1]).toEqual(["first job"]);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
      await Promise.resolve();
    });
    expect(result.current.stepLogs[1]).toEqual(["second job"]);
    expect(mockedApi.getStepLogs).toHaveBeenCalledTimes(2);
    unmount();
  });
});
