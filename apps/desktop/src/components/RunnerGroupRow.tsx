import { useState, useRef, useEffect } from "react";
import type { RunnerInfo, ScaleGroupResponse } from "../api/types";
import { ResizeRunnerGroupDialog } from "./ResizeRunnerGroupDialog";
import { ConfirmDialog } from "./ConfirmDialog";

interface RunnerGroupRowProps {
  groupId: string;
  runners: RunnerInfo[];
  expanded: boolean;
  onToggle: () => void;
  onStartGroup: (groupId: string) => void;
  onStopGroup: (groupId: string) => void;
  onRestartGroup: (groupId: string) => void;
  onDeleteGroup: (groupId: string) => void;
  onScaleGroup: (groupId: string, count: number) => Promise<ScaleGroupResponse>;
  loading?: boolean;
  readOnly?: boolean;
}

export function RunnerGroupRow({
  groupId,
  runners,
  expanded,
  onToggle,
  onStartGroup,
  onStopGroup,
  onRestartGroup,
  onDeleteGroup,
  onScaleGroup,
  loading = false,
  readOnly = false,
}: RunnerGroupRowProps) {
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [showResize, setShowResize] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const menuRef = useRef<HTMLDivElement>(null);

  const template = [...runners].sort((a, b) => a.config.name.localeCompare(b.config.name))[0];
  const namePrefix = template?.config.name.replace(/-\d+$/, "") ?? "group";
  const mode = template?.config.mode ?? "app";
  const modeLabel = mode === "service" ? "Service" : mode === "container" ? "Container" : "App";
  const repo = runners[0] ? `${runners[0].config.repo_owner}/${runners[0].config.repo_name}` : "";

  const activeCount = runners.filter((r) => r.state === "online" || r.state === "busy").length;
  const hasRunning = activeCount > 0;
  const hasStopped = runners.some((r) => r.state === "offline" || r.state === "error");

  useEffect(() => {
    if (!menuOpen) return;
    function handleClick(e: MouseEvent) {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        setMenuOpen(false);
      }
    }
    document.addEventListener("mousedown", handleClick);
    return () => document.removeEventListener("mousedown", handleClick);
  }, [menuOpen]);

  return (
    <>
      <div
        className="runner-row runner-row-group"
        onClick={loading ? undefined : onToggle}
        style={{
          cursor: loading ? "default" : "pointer",
          opacity: loading ? 0.6 : 1,
        }}
      >
        <div className="runner-row-grid">
          <div className="runner-col-name">
            <div style={{ display: "flex", alignItems: "center" }}>
              <span className="runner-expand-icon">{expanded ? "▼" : "▶"}</span>
              <span
                style={{
                  fontWeight: 600,
                  color: "var(--text-primary)",
                  fontSize: 14,
                  overflow: "hidden",
                  textOverflow: "ellipsis",
                  whiteSpace: "nowrap",
                }}
              >
                {namePrefix}
              </span>
              <span className="text-muted">({runners.length})</span>
            </div>
            <div
              style={{
                fontSize: 11,
                color: "var(--text-secondary)",
                marginTop: 2,
                paddingLeft: 14,
              }}
            >
              {repo} · {modeLabel}
            </div>
          </div>
          <div className="runner-col-status">
            <span
              className="status-badge"
              style={{ color: activeCount > 0 ? "var(--accent-green)" : "var(--text-secondary)" }}
            >
              <span
                className="status-dot"
                style={{
                  background: activeCount > 0 ? "var(--accent-green)" : "var(--text-secondary)",
                }}
              />
              <span style={{ overflow: "hidden", textOverflow: "ellipsis" }}>
                {activeCount}/{runners.length} Online
              </span>
            </span>
          </div>
          <div className="runner-col-actions" onClick={(e) => e.stopPropagation()}>
            {!readOnly && (
              <>
                <button
                  className="btn"
                  style={{ flexShrink: 0, padding: "4px 8px", fontSize: 12 }}
                  onClick={() => setShowResize(true)}
                  title="Change runner count"
                  disabled={loading}
                >
                  Resize
                </button>
                {/* Inline buttons — hidden on small screens */}
                <div className="runner-actions-bar actions-inline" style={{ marginLeft: "auto" }}>
                  {loading && <Spinner />}
                  {hasStopped && (
                    <button
                      className="icon-btn"
                      onClick={() => onStartGroup(groupId)}
                      title="Start all"
                      disabled={loading}
                    >
                      ▶
                    </button>
                  )}
                  {hasRunning && (
                    <button
                      className="icon-btn"
                      onClick={() => onStopGroup(groupId)}
                      title="Stop all"
                      disabled={loading}
                    >
                      ■
                    </button>
                  )}
                  <button
                    className="icon-btn"
                    onClick={() => onRestartGroup(groupId)}
                    title="Restart all"
                    disabled={loading}
                  >
                    ↻
                  </button>
                  <button
                    className="icon-btn icon-btn-danger"
                    onClick={() => setConfirmDelete(true)}
                    title="Delete all"
                    disabled={loading}
                  >
                    ✕
                  </button>
                </div>

                {/* Dots menu — shown on small screens */}
                <div className="actions-dots" style={{ marginLeft: "auto" }} ref={menuRef}>
                  <button
                    className="icon-btn"
                    aria-label="Group actions"
                    onClick={() => setMenuOpen((v) => !v)}
                    disabled={loading}
                  >
                    ⋯
                  </button>
                  {menuOpen && (
                    <div className="actions-dropdown">
                      <button
                        className="actions-dropdown-item"
                        onClick={() => {
                          setShowResize(true);
                          setMenuOpen(false);
                        }}
                      >
                        Resize
                      </button>
                      {hasStopped && (
                        <button
                          className="actions-dropdown-item"
                          onClick={() => {
                            onStartGroup(groupId);
                            setMenuOpen(false);
                          }}
                        >
                          ▶ Start All
                        </button>
                      )}
                      {hasRunning && (
                        <button
                          className="actions-dropdown-item"
                          onClick={() => {
                            onStopGroup(groupId);
                            setMenuOpen(false);
                          }}
                        >
                          ■ Stop All
                        </button>
                      )}
                      <button
                        className="actions-dropdown-item"
                        onClick={() => {
                          onRestartGroup(groupId);
                          setMenuOpen(false);
                        }}
                      >
                        ↻ Restart All
                      </button>
                      <button
                        className="actions-dropdown-item actions-dropdown-item-danger"
                        onClick={() => {
                          setConfirmDelete(true);
                          setMenuOpen(false);
                        }}
                      >
                        ✕ Delete All
                      </button>
                    </div>
                  )}
                </div>
              </>
            )}
          </div>
        </div>
      </div>
      {showResize && (
        <ResizeRunnerGroupDialog
          groupId={groupId}
          name={namePrefix}
          repository={repo}
          mode={modeLabel}
          currentCount={runners.length}
          onScale={onScaleGroup}
          onClose={() => setShowResize(false)}
        />
      )}
      {confirmDelete && (
        <ConfirmDialog
          title="Delete Group"
          message={`Delete all ${runners.length} runners in this group? Busy runners will be skipped.`}
          confirmLabel="Delete All"
          danger
          onConfirm={() => {
            onDeleteGroup(groupId);
            setConfirmDelete(false);
          }}
          onCancel={() => setConfirmDelete(false)}
        />
      )}
    </>
  );
}

function Spinner() {
  return (
    <span
      style={{
        display: "inline-block",
        width: 14,
        height: 14,
        border: "2px solid var(--border)",
        borderTopColor: "var(--text-muted)",
        borderRadius: "50%",
        animation: "spin 0.6s linear infinite",
      }}
    />
  );
}
