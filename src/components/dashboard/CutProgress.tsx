import { invoke } from "@tauri-apps/api/core";
import type { FileRowData, RowActions } from "./Dashboard";

export interface CutStatus {
  branch: string;
  assembly: string;
  configuration?: string;
  updated: string;
  cut: number;
  total: number;
  stale: boolean;
  manufactured: { name: string; files: string[]; pieces: number; changed: boolean }[];
}

export const cuttingProgress = (repo: string, branch: string) =>
  invoke<CutStatus[]>("cutting_progress", { repo, branch });
export const cutPilotAvailable = (repo: string, branch: string) =>
  invoke<{recent: string | null} | null>("cutpilot_available", { repo, branch });
export const openCutPilot = (assembly: string, branch: string) =>
  invoke<void>("open_cutpilot", { assembly, branch });

export function affectedCuts(statuses: CutStatus[], paths: Set<string>, branch: string) {
  const selected = new Set([...paths].map((path) => path.toLowerCase()));
  if (!branch) return [];
  return statuses.filter((status) => status.branch === branch).flatMap((status) =>
    status.manufactured.filter((part) =>
      part.files.some((file) => selected.has(file.toLowerCase())),
    ).map((part) => ({ ...part, assembly: status.assembly })),
  );
}

export function CutProgress({ row, actions }: { row: FileRowData; actions: RowActions }) {
  if (row.file.deleted || actions.previewing) return null;
  return row.cuts?.filter((item) => item.branch === actions.currentBranch).map((status) => {
    const changed = status.manufactured.filter((part) => part.changed);
    const complete = status.total > 0 && status.cut === status.total;
    const tone = changed.length ? "risk" : status.stale || !complete ? "partial" : "done";
    const text = status.cut + "/" + status.total + " cut";
    const detail = [
      status.branch,
      status.configuration,
      text + " · Updated " + new Date(status.updated).toLocaleString(),
      ...changed.map((part) => part.name + " · " + part.pieces + " cut before CAD changed"),
      status.stale && "CAD has changed since these counts were shared.",
      actions.cachedCuts && "Offline · showing the last fetched counts.",
      actions.canOpenCutPilot && "Open the shared model in CutPilot",
    ].filter(Boolean).join("\n");
    const content = <>{changed.length ? changed.length + " cut " + (changed.length === 1 ? "part changed" : "parts changed") : text}{status.stale && !changed.length ? " · CAD changed" : ""}{actions.cachedCuts ? " · cached" : ""}</>;
    const props = { className: "badge cutting-badge " + tone, title: detail };
    return actions.canOpenCutPilot
      ? <button key={status.configuration ?? ""} {...props} onClick={() => actions.openCutPilot(row.file.rel_path)}>{content}</button>
      : <span key={status.configuration ?? ""} {...props}>{content}</span>;
  });
}
