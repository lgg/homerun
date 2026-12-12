export function historyIdentity(
  runnerId: string,
  entry: { started_at: string; job_number?: number | null },
): string {
  return JSON.stringify([runnerId, entry.started_at, entry.job_number ?? null]);
}
