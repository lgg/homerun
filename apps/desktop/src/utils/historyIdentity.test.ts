import { describe, expect, it } from "vitest";
import { historyIdentity } from "./historyIdentity";

describe("historyIdentity", () => {
  it("preserves expansion identity when new entries arrive or existing rows reorder", () => {
    const first = { started_at: "2026-01-01T10:00:00Z", job_number: 1 };
    const next = { started_at: "2026-01-01T11:00:00Z", job_number: 2 };
    const key = historyIdentity("runner", first);
    expect([next, first].map((entry) => historyIdentity("runner", entry))[1]).toBe(key);
    expect(historyIdentity("other-runner", first)).not.toBe(key);
    expect(historyIdentity("runner", { ...first, job_number: 3 })).not.toBe(key);
  });
});
