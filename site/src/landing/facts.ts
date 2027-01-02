// Every number on the landing page. Update them with README.md and the release notes.
export const release = "1.151.0.6";

export const benchmark = {
  rscode: { name: "RSCode", version: release, ready: 2.19, peak: 238 },
  zed: { name: "Zed", version: "1.33.0", ready: 3.78, peak: 188 },
  vscode: { name: "VS Code", version: "1.151.1", ready: 10.11, peak: 1252 },
};

// First window in seconds, idle CPU in % of a core, the extension host in MiB at 90 seconds.
export const measured = { firstWindow: 0.86, idle: 0.2, host: 76, wincReady: 1.08 };

// README.md, Coverage: parts by area, verified and with open gaps.
export const areas = [
  ["Built-in extensions", 89, 1],
  ["Workbench features", 68, 5],
  ["Platform services", 65, 4],
  ["Workbench services", 62, 5],
  ["Extension API", 56, 3],
  ["Editor features", 57, 0],
  ["Window parts", 9, 3],
  ["Extension host", 6, 1],
  ["Whole-app checks", 5, 0],
  ["Text editor core", 1, 1],
  ["Settings import", 1, 0],
] as const;

export const api = areas.find(([area]) => area === "Extension API")!;
export const verified = areas.reduce((sum, [, done]) => sum + done, 0);
export const parts = areas.reduce((sum, [, done, open]) => sum + done + open, 0);
