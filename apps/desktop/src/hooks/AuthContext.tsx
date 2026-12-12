import {
  createContext,
  useContext,
  useState,
  useEffect,
  useCallback,
  useRef,
  type ReactNode,
} from "react";
import type { AuthStatus } from "../api/types";
import { api } from "../api/commands";

interface AuthContextValue {
  auth: AuthStatus;
  loading: boolean;
  error: string | null;
  loginWithToken: (token: string) => Promise<AuthStatus>;
  logout: () => Promise<void>;
  refresh: () => Promise<void>;
  /** Call when an API returns 401 to re-sync auth state from the daemon. */
  handleUnauthorized: () => void;
}

const AuthContext = createContext<AuthContextValue | null>(null);

export function AuthProvider({ children }: { children: ReactNode }) {
  const [auth, setAuth] = useState<AuthStatus>({
    authenticated: false,
    user: null,
  });
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const operationGeneration = useRef(0);
  const mutationInFlight = useRef(false);

  const refresh = useCallback(async () => {
    if (mutationInFlight.current) return;
    const generation = ++operationGeneration.current;
    try {
      const status = await api.getAuthStatus();
      if (generation !== operationGeneration.current) return;
      setError(null);
      setAuth(status);
    } catch (e) {
      if (generation === operationGeneration.current) setError(String(e));
    } finally {
      if (generation === operationGeneration.current) setLoading(false);
    }
  }, []);

  const handleUnauthorized = useCallback(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    let cancelled = false;
    let timer: number | undefined;

    const poll = async () => {
      await refresh();
      if (!cancelled) {
        timer = window.setTimeout(() => void poll(), 5000);
      }
    };

    void poll();
    return () => {
      cancelled = true;
      operationGeneration.current += 1;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [refresh]);

  const loginWithToken = useCallback(async (token: string) => {
    if (mutationInFlight.current) throw new Error("Authentication operation already in progress");
    mutationInFlight.current = true;
    const generation = ++operationGeneration.current;
    try {
      setError(null);
      const status = await api.loginWithToken(token);
      if (generation === operationGeneration.current) setAuth(status);
      return status;
    } catch (e) {
      const msg = String(e);
      if (generation === operationGeneration.current) setError(msg);
      throw new Error(msg);
    } finally {
      mutationInFlight.current = false;
      if (generation === operationGeneration.current) setLoading(false);
    }
  }, []);

  const logout = useCallback(async () => {
    if (mutationInFlight.current) throw new Error("Authentication operation already in progress");
    mutationInFlight.current = true;
    const generation = ++operationGeneration.current;
    try {
      setError(null);
      await api.logout();
      if (generation === operationGeneration.current) {
        setAuth({ authenticated: false, user: null });
      }
    } catch (e) {
      const message = String(e);
      // A failed request does not prove that the daemon removed its credentials.
      try {
        const status = await api.getAuthStatus();
        if (generation === operationGeneration.current) setAuth(status);
      } catch {
        // Keep the last confirmed state and surface the uncertainty.
      }
      if (generation === operationGeneration.current) {
        setError(message + "; logout not confirmed");
      }
      throw new Error(message);
    } finally {
      mutationInFlight.current = false;
      if (generation === operationGeneration.current) setLoading(false);
    }
  }, []);

  return (
    <AuthContext.Provider
      value={{ auth, loading, error, loginWithToken, logout, refresh, handleUnauthorized }}
    >
      {children}
    </AuthContext.Provider>
  );
}

export function useAuth() {
  const ctx = useContext(AuthContext);
  if (!ctx) throw new Error("useAuth must be used within AuthProvider");
  return ctx;
}
