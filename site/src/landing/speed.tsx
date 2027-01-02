import { useEffect, useRef, type CSSProperties } from "react";

import { Icon } from "../icon";
import icon from "../images/icon.webp";
import { repo } from "../platform";
import { Card, Line, Pill, Window } from "./card";
import { benchmark, measured, release } from "./facts";
import { Section, textLink } from "./section";

const { rscode, zed, vscode } = benchmark;
const lanes = [rscode, zed, vscode];
const slowest = vscode.ready;

export function Speed({ onReplay }: { onReplay: () => void }) {
  return (
    <Section
      id="speed"
      title="Ready before VS Code has settled."
      lede={`Open the VS Code source tree and RSCode is ready in ${rscode.ready} seconds, Zed in ${zed.ready} and VS Code in ${vscode.ready}. This race runs in real time.`}
      features={[
        {
          dots: "xxxxxxxxx x.......x xxxxxxxxx x.......x x..o....x x..oo...x x..o....x x.......x xxxxxxxxx",
          title: `First window in ${measured.firstWindow}\u00a0s`,
          text: "The editor is on screen long before the CPU settles.",
        },
        {
          dots: "......... ......... ......... ......... ....o.... xxxxo.xxx ....o.... ......... .........",
          title: `${measured.idle}% of a core at idle`,
          text: "An editor you are not touching hardly uses the CPU.",
        },
      ]}
      note={
        <>
          Time until the CPU settles, median of 6 runs on an Apple M1 Max. Winc was ready sooner,{" "}
          {`in ${measured.wincReady} s`}, and runs no extension host.{" "}
          <a href={`${repo}/releases/tag/v${release}`} className={textLink}>
            All editors and the method
          </a>
        </>
      }
    >
      <button
        type="button"
        onClick={onReplay}
        className="group/replay mt-8 flex h-10 cursor-pointer items-center gap-2 rounded-full bg-white/8 px-4 text-[15px] font-medium transition-[background-color,scale] duration-150 hover:bg-white/14 active:scale-[0.97] motion-reduce:hidden"
      >
        <Icon
          name="refresh"
          className="size-4 transition-transform duration-500 ease-out-expo group-hover/replay:-rotate-180"
        />
        Run It Again
      </button>
    </Section>
  );
}

export function RaceScene({ run }: { run: number }) {
  const board = useRef<HTMLDivElement>(null);

  // Runs in real time: one second on the page is one second of the benchmark.
  useEffect(() => {
    const still = matchMedia("(prefers-reduced-motion: reduce)");
    const rows = [...board.current!.querySelectorAll<HTMLElement>("[data-lane]")];
    const show = (elapsed: number) =>
      lanes.forEach(({ ready }, index) => {
        const time = Math.min(elapsed, ready);
        rows[index].dataset.done = String(elapsed >= ready);
        rows[index].style.setProperty("--share", String(time / slowest));
        rows[index].querySelector("[data-time]")!.textContent = `${time.toFixed(2)} s`;
      });
    let frame = 0;
    const began = performance.now();
    const tick = (now: number) => {
      const elapsed = still.matches ? slowest : Math.max(0, now - began) / 1000;
      show(elapsed);
      if (elapsed < slowest) frame = requestAnimationFrame(tick);
    };
    const finish = () => still.matches && show(slowest);
    show(0);
    finish();
    if (run) frame = requestAnimationFrame(tick);
    still.addEventListener("change", finish);
    return () => {
      cancelAnimationFrame(frame);
      still.removeEventListener("change", finish);
    };
  }, [run]);

  return (
    <>
      <Card
        x={50}
        y={-570}
        z={40}
        width={720}
        icon={<img src={icon} alt="" width="512" height="512" className="size-[54px]" />}
        name="First window"
        detail="RSCode"
        state={`${measured.firstWindow} s`}
      >
        <div className="mt-6">
          <Line lit end={`${measured.idle}% of a core`}>
            CPU at idle
          </Line>
        </div>
      </Card>
      <div ref={board}>
        <Card
          z={90}
          width={820}
          icon={<Icon name="refresh" className="size-10" />}
          name="Open the VS Code source"
          detail="Until the CPU settles"
          state={
            <>
              Apple M1 Max
              <br />
              median of 6
            </>
          }
        >
          <div className="mt-7 space-y-5">
            {lanes.map(({ name, version, ready }, index) => (
              <div
                key={name}
                data-lane
                data-done="true"
                className={`group/lane ${index === 0 ? "[--fill:var(--color-spark)]" : ""}`}
                style={{ "--share": ready / slowest } as CSSProperties}
              >
                <p className="mb-2.5 flex items-baseline gap-3 text-[28px] font-medium tracking-[-0.02em]">
                  {name}
                  <span className="font-mono text-lg font-normal text-muted">{version}</span>
                  <span className="ml-auto text-[21px] font-normal text-muted">
                    <span className="hidden group-data-[done=true]/lane:inline">Ready</span>
                    <span className="group-data-[done=true]/lane:hidden">Opening</span>
                  </span>
                  <span
                    data-time
                    className={`w-[118px] text-right tabular-nums ${index === 0 ? "text-spark" : ""}`}
                  >
                    {ready.toFixed(2)} s
                  </span>
                </p>
                <i className="meter" />
              </div>
            ))}
          </div>
        </Card>
      </div>
      <Window x={20} y={640} z={120} delay={0.1} />
      <Pill x={-440} y={330} z={20} delay={0.15}>
        <span className="text-subtle">$ </span>rscode vscode
      </Pill>
    </>
  );
}
