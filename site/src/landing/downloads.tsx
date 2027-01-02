import { useState, type MouseEvent } from "react";

import { Icon } from "../icon";
import {
  architectureOf,
  downloadFor,
  latest,
  platformOf,
  type Architecture,
  type Platform,
} from "../platform";

// Each icon has its own move while the pointer is on its button.
const platforms = [
  {
    os: "macos",
    name: "macOS",
    icon: "apple",
    hover: "group-hover/download:motion-safe:animate-wiggle",
    arch: { arm64: "Apple Silicon", x64: "Intel" },
  },
  {
    os: "linux",
    name: "Linux",
    icon: "linux",
    hover: "group-hover/download:motion-safe:animate-hop",
    arch: { arm64: "ARM64", x64: "x64" },
  },
  {
    os: "windows",
    name: "Windows",
    icon: "windows",
    hover: "group-hover/download:motion-safe:animate-pop",
    arch: { arm64: "ARM64", x64: "x64" },
  },
] as const;

export function Downloads() {
  const [choice, setChoice] = useState<Platform>();
  const [busy, setBusy] = useState(false);
  const chosen = platforms.find(({ os }) => os === choice);

  async function download(event: MouseEvent<HTMLAnchorElement>, os: Platform, arch?: Architecture) {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    if (busy) return;
    setBusy(true);
    try {
      if (!arch && os === platformOf(navigator.userAgent, navigator.maxTouchPoints)) {
        arch = await architectureOf(navigator);
      }
      if (!arch) {
        setChoice(os);
        return;
      }
      window.location.assign(await downloadFor(os, arch));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div>
      <p className="flex flex-wrap gap-2.5">
        {platforms.map(({ os, name, icon, hover }) => (
          <a
            key={os}
            href={latest}
            onClick={(event) => download(event, os)}
            data-os={os}
            aria-label={`Download for ${name}`}
            className="group/download flex h-11 items-center gap-2 rounded-full bg-white/8 px-[18px] text-[15px] font-medium whitespace-nowrap transition-[background-color,scale] duration-150 ease-out hover:bg-white/14 active:scale-[0.97] detected:order-first detected:bg-primary detected:px-5 detected:text-on-primary detected:hover:bg-white"
          >
            <Icon
              name={icon}
              className={`size-4 transition-transform duration-150 group-active/download:scale-85 in-detected:hidden ${hover}`}
            />
            <Icon
              name="download"
              className="hidden size-4 transition-transform duration-150 group-active/download:scale-85 in-detected:inline-block"
            />
            <span>
              <span className="hidden in-detected:inline">Download for </span>
              {name}
            </span>
          </a>
        ))}
      </p>
      <div aria-live="polite" className="text-sm text-muted">
        {busy && <p className="mt-4">Checking GitHub for the latest release…</p>}
        {!busy && chosen && (
          <p className="mt-4 flex flex-wrap items-center gap-4">
            {chosen.name}
            {(["arm64", "x64"] as const).map((arch) => (
              <a
                key={arch}
                href={latest}
                className="text-fg underline underline-offset-4"
                onClick={(event) => download(event, chosen.os, arch)}
              >
                {chosen.arch[arch]}
              </a>
            ))}
          </p>
        )}
      </div>
    </div>
  );
}
