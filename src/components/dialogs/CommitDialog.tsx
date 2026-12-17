import { affectedCuts, type CutStatus } from "../dashboard/CutProgress";
import { useState } from "react";
import { isSwTemp, type LockStatus } from "../../types";
import { copy } from "../../copy";

export function CommitDialog({
  dirtyFiles,
  cutting,
  branch,
  cachedCuts,
  sizeByPath,
  deletedPaths,
  locks,
  onPushWaiting,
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
  locks: Map<string, LockStatus>;
  onPushWaiting?: () => void;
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
  const visible = [...new Set(dirtyFiles.filter((p) => !isSwTemp(p)))];
  const available = visible.filter((p) => locks.get(p.toLowerCase())?.kind !== "theirs");
  const [checked, setChecked] = useState<Set<string>>(
    () => new Set(available),
  );

  // Use the same lock-filtered selection for CutPilot warnings and the commit.
  const selected = available.filter((path) => checked.has(path));
  const affected = affectedCuts(cutting, new Set(selected), branch);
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
    <div className="modal-backdrop" onClick={saving ? undefined : onClose}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <h2>Save &amp; Share</h2>
        <p className="muted">
          These changes will be saved to GitHub so your teammates can see them.
        </p>
        {visible.length > available.length && (
          <p className="warn-inline">
            Files locked by teammates are left out. Your edits stay on this
            computer. Check with the owners before sharing those files.
          </p>
        )}
        <div className="ref-list share-files">
          {visible.map((path) => {
            const status = locks.get(path.toLowerCase());
            const blocked = status?.kind === "theirs";
            const size = sizeByPath.get(path) ?? 0;
            const isBig = bigFileMb > 0 && size > bigFileMb * 1024 * 1024;
            return (
              <label key={path}>
                <input
                  type="checkbox"
                  disabled={blocked || saving}
                  checked={!blocked && checked.has(path)}
                  onChange={() => toggle(path)}
                />
                <span>{path}</span>
                {blocked && (
                  <span className="badge badge-deleted">
                    Locked by {status.lock.owner?.name ?? "another member"}
                  </span>
                )}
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
          const unlockedDeletes = selected.filter(
            (p) => deletedPaths.has(p) && locks.get(p.toLowerCase())?.kind !== "mine",
          );
          return unlockedDeletes.length > 0 ? (
            <p className="warn-inline">
              {copy.deletingUnlocked(unlockedDeletes)}
            </p>
          ) : null;
        })()}
        {bigFileMb > 0 &&
          (() => {
            const bigCount = selected.filter(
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
        {onPushWaiting && (
          <p className="muted small">
            Already saved a commit?{" "}
            <button disabled={saving} onClick={onPushWaiting}>
              Share waiting commits only
            </button>
          </p>
        )}
        <div className="modal-actions">
          <button onClick={onClose} disabled={saving}>
            Cancel
          </button>
          <button
            className="primary"
            disabled={saving || selected.length === 0 || summary.trim() === ""}
            onClick={() => onSave(message, selected)}
          >
            {saving
              ? "Sharing…"
              : selected.length === 0
                ? "Select files to share"
                : summary.trim() === ""
                  ? "Add a summary first"
                  : `Share ${selected.length} file${selected.length === 1 ? "" : "s"}`}
          </button>
        </div>
      </div>
    </div>
  );
}
