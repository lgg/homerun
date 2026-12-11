import { useEffect, useState } from "react";
import { api } from "../api/commands";

export interface RunnerDisplayPreferences {
  hideOfflineRunnersInMiniView: boolean;
  sortRunnersByActivity: boolean;
}

const defaults: RunnerDisplayPreferences = {
  hideOfflineRunnersInMiniView: false,
  sortRunnersByActivity: false,
};

export function useRunnerDisplayPreferences(): RunnerDisplayPreferences {
  const [preferences, setPreferences] = useState(defaults);

  useEffect(() => {
    let cancelled = false;
    let timer: number | undefined;
    let reportedFailure = false;

    async function refresh() {
      try {
        const saved = await api.getPreferences();
        if (cancelled) return;
        setPreferences({
          hideOfflineRunnersInMiniView: saved.hide_offline_runners_in_mini_view ?? false,
          sortRunnersByActivity: saved.sort_runners_by_activity ?? false,
        });
        reportedFailure = false;
      } catch (error) {
        if (!cancelled && !reportedFailure) {
          console.warn("Display preferences unavailable; retaining last known preferences:", error);
          reportedFailure = true;
        }
      } finally {
        if (!cancelled)
          timer = window.setTimeout(() => void refresh(), reportedFailure ? 5000 : 2000);
      }
    }

    void refresh();
    return () => {
      cancelled = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, []);

  return preferences;
}
