import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { RunnerInfo, Preferences } from "../api/types";

interface TrackedRunner {
  name: string;
  state: string;
  completedJobs: number;
  failedJobs: number;
  totalJobs: number;
}

function formatDuration(secs: number): string {
  if (secs < 60) return `${secs}s`;
  const m = Math.floor(secs / 60);
  const s = secs % 60;
  return s === 0 ? `${m}m` : `${m}m ${s}s`;
}

async function deliverNotification(title: string, body: string, signal: AbortSignal) {
  for (let attempt = 0; attempt < 3 && !signal.aborted; attempt++) {
    try {
      await invoke("send_notification", { title, body });
      return;
    } catch (error) {
      console.warn("Notification delivery failed:", error);
      if (attempt < 2 && !signal.aborted) {
        await new Promise<void>((resolve) => {
          const finish = () => {
            window.clearTimeout(timer);
            signal.removeEventListener("abort", finish);
            resolve();
          };
          const timer = window.setTimeout(finish, 1000 * 2 ** attempt);
          signal.addEventListener("abort", finish, { once: true });
        });
      }
    }
  }
}

export function useNotifications(runners: RunnerInfo[], preferences: Preferences | null) {
  const prevRef = useRef<Map<string, TrackedRunner>>(new Map());
  const initialized = useRef(false);
  const delivery = useRef<AbortController | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    delivery.current = controller;
    return () => controller.abort();
  }, []);

  useEffect(() => {
    const controller = delivery.current;
    if (!controller) return;
    const notify = (title: string, body: string) => {
      void deliverNotification(title, body, controller.signal);
    };
    if (!preferences) return;

    const prev = prevRef.current;

    // On first render, just capture state without sending notifications
    if (!initialized.current) {
      const initial = new Map<string, TrackedRunner>();
      for (const r of runners) {
        initial.set(r.config.id, {
          name: r.config.display_name ?? r.config.name,
          state: r.state,
          completedJobs: r.jobs_completed,
          failedJobs: r.jobs_failed,
          totalJobs: r.jobs_completed + r.jobs_failed,
        });
      }
      prevRef.current = initial;
      initialized.current = true;
      return;
    }

    const next = new Map<string, TrackedRunner>();

    for (const r of runners) {
      const id = r.config.id;
      const name = r.config.display_name ?? r.config.name;
      const old = prev.get(id);

      // Runner status change notifications
      if (preferences.notify_status_changes && old && old.state !== r.state) {
        if (r.state === "online" && old.state !== "busy") {
          notify("Runner Online", `${name} is now online and ready for jobs`);
        } else if (r.state === "offline") {
          notify("Runner Offline", `${name} went offline`);
        } else if (r.state === "error") {
          notify("Runner Error", `${name} encountered an error`);
        }
      }

      const currentTotalJobs = r.jobs_completed + r.jobs_failed;
      if (preferences.notify_job_completions && old && currentTotalJobs > old.totalJobs) {
        const job = r.last_completed_job;
        const completed = Math.max(0, r.jobs_completed - old.completedJobs);
        const failed = Math.max(0, r.jobs_failed - old.failedJobs);
        if (completed + failed === 1 && job) {
          if (job.succeeded) {
            notify(
              "Job Completed",
              `${job.job_name} on ${name} passed in ${formatDuration(job.duration_secs)}`,
            );
          } else {
            notify("Job Failed", `${job.job_name} on ${name} failed`);
          }
        } else {
          // A polling snapshot may cover multiple completions or omit job details.
          notify("Jobs Finished", `${name}: ${completed} passed, ${failed} failed`);
        }
      }

      next.set(id, {
        name,
        state: r.state,
        completedJobs: r.jobs_completed,
        failedJobs: r.jobs_failed,
        totalJobs: currentTotalJobs,
      });
    }

    // Detect deleted runners (were in prev, no longer in current)
    if (preferences.notify_status_changes) {
      for (const [id, old] of prev) {
        if (!next.has(id)) {
          notify("Runner Deleted", `${old.name} was removed`);
        }
      }
    }

    prevRef.current = next;
  }, [runners, preferences]);
}
