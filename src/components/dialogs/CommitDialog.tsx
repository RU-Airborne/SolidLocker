import { affectedCuts, type CutStatus } from "../dashboard/CutProgress";
import { useState } from "react";
import { isSwTemp } from "../../types";
import { copy } from "../../copy";

export function CommitDialog({
  dirtyFiles,
  cutting,
  branch,
  cachedCuts,
  sizeByPath,
  deletedPaths,
  lockedByMe,
  bigFileMb,
  onSave,
  onClose,
  saving,
}: {
  dirtyFiles: string[];
  cutting: CutStatus[];
  branch: string;
  cachedCuts: boolean;
  sizeByPath: Map<string, number>;
  /** Files being removed by this share. */
  deletedPaths: Set<string>;
  /** Paths you currently hold, lowercased. */
  lockedByMe: Set<string>;
  bigFileMb: number;
  onSave: (message: string, paths: string[]) => void;
  onClose: () => void;
  saving: boolean;
}) {
  const [summary, setSummary] = useState("");
  const [description, setDescription] = useState("");
  const message = description.trim()
    ? `${summary.trim()}\n\n${description.trim()}`
    : summary.trim();
  const [checked, setChecked] = useState<Set<string>>(
    () => new Set(dirtyFiles.filter((p) => !isSwTemp(p))),
  );

  const affected = affectedCuts(cutting, checked, branch);
  const pieces = affected.reduce((sum, part) => sum + part.pieces, 0);

  function toggle(path: string) {
    setChecked((prev) => {
      const next = new Set(prev);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  }

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <h2>Save &amp; Share</h2>
        <p className="muted">
          These changes will be saved to GitHub so your teammates can see them.
        </p>
        <div className="ref-list">
          {dirtyFiles.filter((p) => !isSwTemp(p)).map((path) => {
            const size = sizeByPath.get(path) ?? 0;
            const isBig = bigFileMb > 0 && size > bigFileMb * 1024 * 1024;
            return (
              <label key={path}>
                <input
                  type="checkbox"
                  checked={checked.has(path)}
                  onChange={() => toggle(path)}
                />
                <span>{path}</span>
                {/* ~$ temp files used to show here with a badge; now they
                    are left out of the list entirely. */}
                {isBig && (
                  <span className="badge badge-edited">
                    {(size / (1024 * 1024)).toFixed(0)} MB
                  </span>
                )}
                {deletedPaths.has(path) && (
                  <span className="badge badge-deleted">Removes this file</span>
                )}
              </label>
            );
          })}
        </div>
        {affected.length > 0 && (
          <details className="warn-inline" role="status">
            <summary>
              {affected.length} previously cut {affected.length === 1 ? "part" : "parts"} affected on <strong>{branch}</strong>.
              {" "}{pieces} {pieces === 1 ? "piece" : "pieces"} may need recutting.
              {cachedCuts && " Based on the last fetched counts."}
            </summary>
            <div className="ref-list">
              {affected.map((part, i) => <div key={i}>{part.assembly} · {part.name} × {part.pieces}</div>)}
            </div>
          </details>
        )}
        {(() => {
          const unlockedDeletes = [...checked].filter(
            (p) => deletedPaths.has(p) && !lockedByMe.has(p.toLowerCase()),
          );
          return unlockedDeletes.length > 0 ? (
            <p className="warn-inline">
              {copy.deletingUnlocked(unlockedDeletes)}
            </p>
          ) : null;
        })()}
        {bigFileMb > 0 &&
          (() => {
            const bigCount = [...checked].filter(
              (p) => (sizeByPath.get(p) ?? 0) > bigFileMb * 1024 * 1024,
            ).length;
            return bigCount > 0 ? (
              <p className="warn-inline">{copy.bigFileNote(bigCount, bigFileMb)}</p>
            ) : null;
          })()}
        <input
          className="commit-message"
          placeholder="Summary, e.g. Moved main spar closer to the leading edge"
          value={summary}
          onChange={(e) => setSummary(e.target.value)}
        />
        <textarea
          className="commit-message commit-description"
          rows={3}
          placeholder="Description (optional). Why you changed it, what teammates should know."
          value={description}
          onChange={(e) => setDescription(e.target.value)}
        />
        <div className="modal-actions">
          <button onClick={onClose} disabled={saving}>
            Cancel
          </button>
          <button
            className="primary"
            disabled={saving || checked.size === 0 || summary.trim() === ""}
            onClick={() => onSave(message, [...checked])}
          >
            {saving
              ? "Sharing…"
              : checked.size === 0
                ? "Select files to share"
                : summary.trim() === ""
                  ? "Add a summary first"
                  : `Share ${checked.size} file${checked.size === 1 ? "" : "s"}`}
          </button>
        </div>
      </div>
    </div>
  );
}
