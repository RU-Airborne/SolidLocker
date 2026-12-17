// Run with node --test tests/cutpilot.mjs. No desktop process or accounts needed.
import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

const server = await createServer({
  configFile: false,
  cacheDir: "node_modules/.vite-cutpilot-tests",
  optimizeDeps: { noDiscovery: true, include: [] },
  esbuild: { jsx: "automatic" },
  server: { middlewareMode: true, hmr: false, watch: null },
  appType: "custom",
});
after(() => server.close());

const { CutProgress } = await server.ssrLoadModule("/src/components/dashboard/CutProgress.tsx");
const { CommitDialog } = await server.ssrLoadModule("/src/components/dialogs/CommitDialog.tsx");
const status = {
  branch: "Prototype-1",
  assembly: "Wing.SLDASM",
  updated: "2026-12-01T00:00:00Z",
  total: 5,
  cut: 1,
  manufactured: [{ name: "Spar", pieces: 1, files: ["Parts/Spar.SLDPRT"], changed: false }],
};

test("standalone progress needs neither a launcher nor an online session", () => {
  const row = { cuts: [structuredClone(status)], file: { rel_path: status.assembly } };
  const badge = (actions = {}) => renderToStaticMarkup(createElement(CutProgress, { row, actions: { currentBranch: status.branch, ...actions } }));
  assert.equal(badge({ currentBranch: "Prototype-2" }), "");
  assert.match(badge(), /1\/5 cut/);
  assert.doesNotMatch(badge(), /<button/);
  assert.match(badge({ canOpenCutPilot: true }), /<button/);
  assert.match(badge({ cachedCuts: true }), /cached/);
  assert.equal(badge({ previewing: true }), "");
  row.cuts[0].manufactured[0].changed = true;
  assert.match(badge(), /1 cut part changed/);
  row.cuts = undefined;
  assert.equal(badge(), "");
});

test("Save & Share warns only for selected dependencies of manufactured parts", () => {
  const modal = (dirtyFiles, branch = status.branch, locks = new Map()) => renderToStaticMarkup(createElement(CommitDialog, {
    dirtyFiles,
    branch,
    cutting: [status],
    sizeByPath: new Map(),
    deletedPaths: new Set(),
    locks,
    bigFileMb: 0,
  }));
  const locks = new Map([
    ["parts/spar.sldprt", { kind: "theirs", lock: { owner: { name: "alice" } } }],
  ]);
  const filtered = modal(["Parts/Spar.SLDPRT", "Wing.SLDASM"], status.branch, locks);
  assert.match(filtered, /Locked by alice/);
  assert.doesNotMatch(filtered, /may need recutting/);
  assert.match(modal(["parts/spar.sldprt"]), /1 piece may need recutting/);
  assert.doesNotMatch(modal(["parts/spar.sldprt"], "Prototype-2"), /may need recutting/);
  assert.doesNotMatch(modal(["parts/spar.sldprt"], ""), /may need recutting/);
  assert.doesNotMatch(modal(["parts/new.sldprt"]), /may need recutting/);
});
