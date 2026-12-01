import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { RunnerTable } from "./RunnerTable";
import { makeRunner } from "../test/factories";

const noop = () => {};

function renderTable(props: Partial<Parameters<typeof RunnerTable>[0]> = {}) {
  const defaultProps = {
    runners: [],
    onStart: noop,
    onStop: noop,
    onRestart: noop,
    onDelete: noop,
    onStartGroup: noop,
    onStopGroup: noop,
    onRestartGroup: noop,
    onDeleteGroup: noop,
    onScaleGroup: vi.fn(),
    ...props,
  };
  return render(
    <MemoryRouter>
      <RunnerTable {...defaultProps} />
    </MemoryRouter>,
  );
}

describe("RunnerTable", () => {
  it("shows empty state when no runners", () => {
    renderTable({ runners: [] });
    expect(screen.getByText("No runners yet.")).toBeInTheDocument();
  });

  it("renders a solo runner row with name and status", () => {
    renderTable({
      runners: [makeRunner({ name: "my-runner", state: "online" })],
    });
    expect(screen.getByText("my-runner")).toBeInTheDocument();
    expect(screen.getByText("Online")).toBeInTheDocument();
  });

  it("renders multiple solo runners sorted by name", () => {
    renderTable({
      runners: [makeRunner({ name: "z-runner" }), makeRunner({ name: "a-runner" })],
    });
    const names = screen.getAllByText(/runner/).map((el) => el.textContent);
    expect(names.indexOf("a-runner")).toBeLessThan(names.indexOf("z-runner"));
  });

  it("groups runners with the same group_id", () => {
    const runners = [
      makeRunner({
        name: "batch-1",
        config: {
          id: "b1",
          name: "batch-1",
          repo_owner: "org",
          repo_name: "repo",
          labels: [],
          mode: "app",
          work_dir: "/tmp",
          group_id: "g1",
        },
      }),
      makeRunner({
        name: "batch-2",
        config: {
          id: "b2",
          name: "batch-2",
          repo_owner: "org",
          repo_name: "repo",
          labels: [],
          mode: "app",
          work_dir: "/tmp",
          group_id: "g1",
        },
      }),
    ];
    renderTable({ runners });
    // Group header shows prefix and count
    expect(screen.getByText("batch")).toBeInTheDocument();
    expect(screen.getByText("(2)")).toBeInTheDocument();
    // Individual runners hidden by default (group collapsed)
    expect(screen.queryByText("batch-1")).not.toBeInTheDocument();
  });

  it("expands group on click to show individual runners", () => {
    const runners = [
      makeRunner({
        name: "batch-1",
        config: {
          id: "b1",
          name: "batch-1",
          repo_owner: "org",
          repo_name: "repo",
          labels: [],
          mode: "app",
          work_dir: "/tmp",
          group_id: "g1",
        },
      }),
      makeRunner({
        name: "batch-2",
        config: {
          id: "b2",
          name: "batch-2",
          repo_owner: "org",
          repo_name: "repo",
          labels: [],
          mode: "app",
          work_dir: "/tmp",
          group_id: "g1",
        },
      }),
    ];
    renderTable({ runners });
    // Click the group row to expand
    fireEvent.click(screen.getByText("batch"));
    expect(screen.getByText("batch-1")).toBeInTheDocument();
    expect(screen.getByText("batch-2")).toBeInTheDocument();
  });

  it("hides actions in readOnly mode", () => {
    renderTable({
      runners: [makeRunner({ name: "r1", state: "offline" })],
      readOnly: true,
    });
    // RunnerActions returns null when readOnly, so no action buttons
    expect(screen.queryByTitle("Start")).not.toBeInTheDocument();
    expect(screen.queryByTitle("Delete")).not.toBeInTheDocument();
  });

  it("shows service badge for service mode runners", () => {
    renderTable({
      runners: [
        makeRunner({
          name: "svc-runner",
          config: {
            id: "svc1",
            name: "svc-runner",
            repo_owner: "org",
            repo_name: "repo",
            labels: [],
            mode: "service",
            work_dir: "/tmp",
          },
        }),
      ],
    });
    expect(screen.getByTitle("Service runner")).toBeInTheDocument();
  });

  it.each(["app", "service", "container"])(
    "resizes a %s group to an exact total",
    async (mode) => {
      const runners = Array.from({ length: 5 }, (_, i) => {
        const runner = makeRunner({ name: `custom-${i + 1}` });
        return { ...runner, config: { ...runner.config, mode, group_id: "resize-group" } };
      });
      const onScaleGroup = vi.fn().mockResolvedValue({
        group_id: "resize-group",
        previous_count: 5,
        target_count: 10,
        actual_count: 10,
        added: [],
        removed: [],
        skipped_busy: [],
      });
      renderTable({ runners, onScaleGroup });
      fireEvent.click(screen.getByRole("button", { name: "Resize" }));
      const input = screen.getByRole("spinbutton");
      expect(input).toHaveValue(5);
      fireEvent.change(input, { target: { value: "10" } });
      fireEvent.click(screen.getByRole("button", { name: "Apply" }));
      expect(onScaleGroup).toHaveBeenCalledWith("resize-group", 10);
      await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
    },
  );

  it("keeps distinct groups separate and reports incomplete reductions", async () => {
    const runners = ["same-1", "same-2", "same-3"].map((name, i) => {
      const runner = makeRunner({ name });
      return {
        ...runner,
        config: { ...runner.config, group_id: i === 2 ? "other" : "selected" },
      };
    });
    const onScaleGroup = vi.fn().mockResolvedValue({
      group_id: "selected",
      previous_count: 2,
      target_count: 1,
      actual_count: 2,
      added: [],
      removed: [],
      skipped_busy: ["same-2"],
    });
    renderTable({ runners, onScaleGroup });
    const resizeButtons = screen.getAllByRole("button", { name: "Resize" });
    expect(resizeButtons).toHaveLength(2);
    fireEvent.click(resizeButtons[0]);
    expect(screen.getByRole("spinbutton")).toHaveValue(2);
    fireEvent.click(screen.getByRole("button", { name: "Decrease target count" }));
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect(onScaleGroup).toHaveBeenCalledWith("selected", 1);
    expect(await screen.findByRole("alert")).toHaveTextContent("Reached 2 of 1 runners");
  });

  it("validates the requested count and leaves errors visible", async () => {
    const runner = makeRunner({ name: "custom-1" });
    const onScaleGroup = vi.fn().mockRejectedValue(new Error("Registration failed"));
    renderTable({
      runners: [{ ...runner, config: { ...runner.config, group_id: "validation-group" } }],
      onScaleGroup,
    });
    fireEvent.click(screen.getByRole("button", { name: "Resize" }));
    const input = screen.getByRole("spinbutton");
    const apply = screen.getByRole("button", { name: "Apply" });
    expect(apply).toBeDisabled();
    fireEvent.change(input, { target: { value: "11" } });
    expect(apply).toBeDisabled();
    fireEvent.change(input, { target: { value: "0" } });
    expect(apply).toBeDisabled();
    fireEvent.change(input, { target: { value: "2" } });
    fireEvent.click(apply);
    expect(await screen.findByRole("alert")).toHaveTextContent("Registration failed");
    expect(apply).toBeEnabled();
  });

  it("applies loading state for pending actions", () => {
    const { container } = renderTable({
      runners: [makeRunner({ name: "r1" })],
      pendingActions: new Set(["r1"]),
    });
    const row = container.querySelector(".runner-row");
    expect(row).toHaveStyle({ opacity: "0.6" });
  });
});
