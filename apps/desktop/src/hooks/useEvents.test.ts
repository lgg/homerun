import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { listen, type Event } from "@tauri-apps/api/event";
import type { RunnerEvent } from "../api/types";
import { useEvents } from "./useEvents";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

const event: Event<RunnerEvent> = {
  event: "runner-event",
  id: 1,
  payload: {
    runner_id: "runner-1",
    event_type: "state_changed",
    data: { state: "online" },
    timestamp: "2026-12-12T00:00:00Z",
  },
};

describe("useEvents", () => {
  beforeEach(() => vi.resetAllMocks());

  it("uses the current callback without resubscribing", async () => {
    let dispatch!: (value: Event<RunnerEvent>) => void;
    const unlisten = vi.fn();
    vi.mocked(listen).mockImplementation(async (_name, handler) => {
      dispatch = handler as typeof dispatch;
      return unlisten;
    });
    const first = vi.fn();
    const second = vi.fn();
    const { result, rerender, unmount } = renderHook(({ callback }) => useEvents(callback), {
      initialProps: { callback: first },
    });
    await act(async () => Promise.resolve());
    act(() => dispatch(event));
    expect(first).toHaveBeenCalledWith(event.payload);
    rerender({ callback: second });
    act(() => dispatch(event));
    expect(second).toHaveBeenCalledWith(event.payload);
    expect(first).toHaveBeenCalledTimes(1);
    expect(listen).toHaveBeenCalledTimes(1);
    expect(result.current.lastEvent).toEqual(event.payload);
    unmount();
    expect(unlisten).toHaveBeenCalledTimes(1);
  });

  it("releases a subscription that resolves after unmount", async () => {
    let finish!: (unlisten: () => void) => void;
    vi.mocked(listen).mockReturnValueOnce(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    const { unmount } = renderHook(() => useEvents());
    unmount();
    const unlisten = vi.fn();
    await act(async () => {
      finish(unlisten);
    });
    expect(unlisten).toHaveBeenCalledTimes(1);
  });
});
