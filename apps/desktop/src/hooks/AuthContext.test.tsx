import { act, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AuthProvider, useAuth } from "./AuthContext";
import type { AuthStatus } from "../api/types";

vi.mock("../api/commands", () => ({
  api: {
    getAuthStatus: vi.fn(),
    loginWithToken: vi.fn(),
    logout: vi.fn(),
  },
}));

import { api } from "../api/commands";

const mockedApi = vi.mocked(api);

function Probe() {
  const { loading, auth, error, logout } = useAuth();
  return (
    <div>
      <span>{loading ? "loading" : "ready"}</span>
      <span>{auth.authenticated ? "authenticated" : "unauthenticated"}</span>
      <span>{error}</span>
      <button onClick={() => void logout().catch(() => undefined)}>Logout</button>
    </div>
  );
}

describe("AuthProvider", () => {
  beforeEach(() => vi.clearAllMocks());
  afterEach(() => vi.useRealTimers());

  it("retains confirmed authentication if logout and reconciliation fail", async () => {
    mockedApi.getAuthStatus
      .mockResolvedValueOnce({ authenticated: true, user: null })
      .mockRejectedValueOnce(new Error("offline"));
    mockedApi.logout.mockRejectedValueOnce(new Error("secure store failure"));
    const { unmount } = render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );
    await act(async () => Promise.resolve());
    expect(screen.getByText("authenticated")).toBeInTheDocument();
    await act(async () => screen.getByText("Logout").click());
    expect(screen.getByText("authenticated")).toBeInTheDocument();
    expect(screen.getByText(/logout not confirmed/)).toBeInTheDocument();
    unmount();
  });

  it("keeps authenticated state when the daemon confirms a failed logout", async () => {
    mockedApi.getAuthStatus.mockResolvedValue({ authenticated: true, user: null });
    mockedApi.logout.mockRejectedValueOnce(new Error("secure store failure"));
    const { result, unmount } = renderHook(() => useAuth(), { wrapper: AuthProvider });
    await act(async () => Promise.resolve());
    await act(async () => {
      await expect(result.current.logout()).rejects.toThrow("secure store failure");
    });
    expect(result.current.auth.authenticated).toBe(true);
    expect(result.current.error).toContain("logout not confirmed");
    unmount();
  });

  it("blocks overlapping auth mutations and fences a stale refresh", async () => {
    let finishRefresh!: (value: AuthStatus) => void;
    let finishLogin!: (value: AuthStatus) => void;
    mockedApi.getAuthStatus.mockReturnValueOnce(
      new Promise((resolve) => {
        finishRefresh = resolve;
      }),
    );
    mockedApi.loginWithToken.mockReturnValueOnce(
      new Promise((resolve) => {
        finishLogin = resolve;
      }),
    );
    const { result, unmount } = renderHook(() => useAuth(), { wrapper: AuthProvider });
    let pending!: Promise<AuthStatus>;
    act(() => {
      pending = result.current.loginWithToken("synthetic");
    });
    await act(async () => {
      await expect(result.current.logout()).rejects.toThrow("already in progress");
    });
    expect(mockedApi.logout).not.toHaveBeenCalled();
    await act(async () => {
      finishLogin({ authenticated: true, user: null });
      await pending;
    });
    await act(async () => {
      finishRefresh({ authenticated: false, user: null });
    });
    expect(result.current.auth.authenticated).toBe(true);
    unmount();
  });

  it("waits for a slow auth request before scheduling the next poll", async () => {
    vi.useFakeTimers();
    let resolveFirst: ((value: Awaited<ReturnType<typeof api.getAuthStatus>>) => void) | undefined;
    mockedApi.getAuthStatus
      .mockReturnValueOnce(
        new Promise((resolve) => {
          resolveFirst = resolve;
        }),
      )
      .mockResolvedValue({ authenticated: false, user: null });

    const { unmount } = render(
      <AuthProvider>
        <Probe />
      </AuthProvider>,
    );

    await act(async () => Promise.resolve());
    expect(mockedApi.getAuthStatus).toHaveBeenCalledTimes(1);
    expect(screen.getByText("loading")).toBeInTheDocument();

    act(() => vi.advanceTimersByTime(15_000));
    expect(mockedApi.getAuthStatus).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveFirst?.({ authenticated: false, user: null });
      await Promise.resolve();
    });
    expect(screen.getByText("ready")).toBeInTheDocument();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(mockedApi.getAuthStatus).toHaveBeenCalledTimes(2);
    unmount();
  });
});
