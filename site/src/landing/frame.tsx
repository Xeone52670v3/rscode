import mark from "../../../port/assets/icon.png";
import { GitHubMark, Icon } from "../icon";
import { repo } from "../platform";
import { release } from "./facts";

const tabs = [
  ["speed", "speed.rs"],
  ["memory", "memory.rs"],
  ["extensions", "extensions.rs"],
  ["coverage", "coverage.rs"],
  ["install", "install.rs"],
] as const;

// `stop` counts from the hero, so the first tab is stop 1.
export function Frame({ stop }: { stop: number }) {
  return (
    <>
      <div aria-hidden className="bezel" />
      <header className="fixed inset-x-0 top-0 z-50 flex h-12 items-center gap-2 px-3 text-[15px] lg:px-4">
        <a href="#top" className="mr-3 flex shrink-0 items-center gap-2.5 font-medium">
          <img src={mark} alt="" width="26" height="26" className="size-[26px]" />
          RSCode
        </a>
        <nav
          aria-label="Sections"
          className="tabs hidden h-10 self-end font-mono text-[13px] lg:flex"
        >
          <span aria-hidden className="open-tab" />
          {tabs.map(([id, name], index) => (
            <a
              key={id}
              href={`#${id}`}
              aria-current={stop === index + 1 ? "true" : undefined}
              className="tab text-muted hover:text-fg aria-[current]:text-fg"
            >
              {name}
            </a>
          ))}
        </nav>
        <a
          href={repo}
          className="ml-auto flex h-8 items-center gap-2 rounded-lg px-3 text-sm font-medium text-fg/85 transition-colors duration-150 hover:bg-white/8 hover:text-fg"
        >
          <GitHubMark className="size-4" />
          GitHub
        </a>
        <a
          href="#install"
          className="flex h-8 items-center gap-2 rounded-lg bg-primary px-3 text-sm font-medium text-on-primary transition-colors duration-150 hover:bg-white"
        >
          <Icon name="download" className="size-4" />
          Download
        </a>
      </header>
      <aside
        aria-label="Status bar"
        className="pointer-events-none fixed inset-x-0 bottom-0 z-50 hidden h-7 items-center justify-between px-4 font-mono text-xs text-muted lg:flex"
      >
        <a
          href={`${repo}/releases/tag/v${release}`}
          className="pointer-events-auto transition-colors duration-150 hover:text-fg"
        >
          RSCode {release}
        </a>
        <span aria-hidden className="flex gap-5">
          <span data-line>Ln 1, Col 1</span>
          <span>UTF-8</span>
          <span>Rust</span>
        </span>
      </aside>
    </>
  );
}
