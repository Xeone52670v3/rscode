import { textLink } from "./section";

const blocks = [
  [
    "Not a fork",
    "The repository holds the port only. The build reads VS Code from a checkout of its release tag and never edits it.",
  ],
  ["Left out on purpose", "AI features, Microsoft services, telemetry, remote and tunnels."],
] as const;

export function Closing() {
  return (
    <div className="relative z-20 mx-auto grid max-w-[1760px] gap-x-12 gap-y-10 px-6 pt-16 text-[17px]/[1.5] sm:px-12 md:grid-cols-3 lg:px-20">
      {blocks.map(([title, text]) => (
        <div key={title} className="max-w-[24rem]">
          <h2 className="text-xl font-medium tracking-[-0.02em]">{title}</h2>
          <p className="mt-2 text-muted">{text}</p>
        </div>
      ))}
      <div id="sponsor" className="max-w-[24rem]">
        <h2 className="text-xl font-medium tracking-[-0.02em]">Sponsor RSCode</h2>
        <p className="mt-2 text-muted">
          Help keep extensions working and releases fast.{" "}
          <a href="https://github.com/sponsors/rokartur" className={textLink}>
            Sponsor on GitHub
          </a>{" "}
          or{" "}
          <a href="/sponsors/" className={textLink}>
            explore company sponsorships
          </a>
          .
        </p>
      </div>
    </div>
  );
}
