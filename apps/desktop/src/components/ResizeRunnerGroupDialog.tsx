import { useEffect, useRef, useState, type FormEvent } from "react";
import type { ScaleGroupResponse } from "../api/types";

interface ResizeRunnerGroupDialogProps {
  groupId: string;
  name: string;
  repository: string;
  mode: string;
  currentCount: number;
  onScale: (groupId: string, count: number) => Promise<ScaleGroupResponse>;
  onClose: () => void;
}

export function ResizeRunnerGroupDialog({
  groupId,
  name,
  repository,
  mode,
  currentCount,
  onScale,
  onClose,
}: ResizeRunnerGroupDialogProps) {
  const [value, setValue] = useState(String(currentCount));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const target = Number(value);
  const valid = value.trim() !== "" && Number.isInteger(target) && target >= 1 && target <= 10;
  const delta = target - currentCount;

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  useEffect(() => {
    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape" && !saving) onClose();
    }
    document.addEventListener("keydown", handleKeyDown);
    return () => document.removeEventListener("keydown", handleKeyDown);
  }, [onClose, saving]);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    if (saving || !valid || delta === 0) return;
    setSaving(true);
    setError(null);
    try {
      const result = await onScale(groupId, target);
      if (result.actual_count === target) {
        onClose();
      } else {
        const skipped = result.skipped_busy.length;
        setError(
          `Reached ${result.actual_count} of ${target} runners. ` +
            (skipped ? `${skipped} busy or unavailable runner(s) skipped. ` : "") +
            "Check runner status and retry the remaining change.",
        );
      }
    } catch (cause) {
      setError(String(cause));
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="dialog-overlay" onClick={saving ? undefined : onClose}>
      <form
        className="dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="resize-group-title"
        onClick={(event) => event.stopPropagation()}
        onSubmit={handleSubmit}
      >
        <h3 className="dialog-title" id="resize-group-title">
          Change Runner Count
        </h3>
        <p className="dialog-message">
          <strong>{name}</strong> · {repository} · {mode}
          <br />
          Current count: {currentCount}
        </p>
        <label htmlFor="runner-target-count">Target runner count (1–10)</label>
        <div style={{ display: "flex", gap: 8, margin: "8px 0 12px" }}>
          <button
            type="button"
            className="btn"
            aria-label="Decrease target count"
            disabled={saving || !valid || target <= 1}
            onClick={() => setValue(String(target - 1))}
          >
            −
          </button>
          <input
            id="runner-target-count"
            ref={inputRef}
            className="input"
            type="number"
            min={1}
            max={10}
            step={1}
            required
            disabled={saving}
            value={value}
            onChange={(event) => setValue(event.target.value)}
            style={{ flex: 1, minWidth: 0 }}
          />
          <button
            type="button"
            className="btn"
            aria-label="Increase target count"
            disabled={saving || !valid || target >= 10}
            onClick={() => setValue(String(target + 1))}
          >
            +
          </button>
        </div>
        {valid && delta > 0 && (
          <p className="dialog-message">
            Add {delta} runner(s) using the existing group's configuration. New runners will start
            automatically.
          </p>
        )}
        {valid && delta < 0 && (
          <p className="dialog-message">
            Remove {-delta} runner(s). Busy or unavailable runners will be skipped.
          </p>
        )}
        {error && (
          <div className="error-banner" role="alert">
            {error}
          </div>
        )}
        <div className="dialog-actions">
          <button type="button" className="btn" onClick={onClose} disabled={saving}>
            Cancel
          </button>
          <button
            type="submit"
            className={`btn ${delta < 0 ? "btn-danger" : "btn-primary"}`}
            disabled={saving || !valid || delta === 0}
          >
            {saving ? "Resizing…" : "Apply"}
          </button>
        </div>
      </form>
    </div>
  );
}
