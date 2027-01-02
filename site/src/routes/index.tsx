import { createFileRoute } from "@tanstack/react-router";
import { useCallback, useEffect, useMemo, useState } from "react";

import { Footer } from "../footer";
import { Closing } from "../landing/closing";
import { Coverage, CoverageScene } from "../landing/coverage";
import { Extensions, HostScene } from "../landing/extensions";
import { Frame } from "../landing/frame";
import { EditorScene, Hero } from "../landing/hero";
import { IconScene, Install } from "../landing/install";
import { Memory, MemoryScene } from "../landing/memory";
import { RaceScene, Speed } from "../landing/speed";
import { Stage } from "../landing/stage";
import { pageHead } from "../seo";

import "../landing/landing.css";

export const Route = createFileRoute("/")({
  head: () =>
    pageHead(
      "/",
      "RSCode: Visual Studio Code, Rebuilt in Rust",
      "Download RSCode, a native Rust and GPUI code editor for macOS, Linux and Windows. Keep your VS Code settings, keyboard shortcuts and extensions.",
    ),
  component: Page,
});

function Page() {
  const [stop, setStop] = useState(0);
  const [run, setRun] = useState(0);
  const [area, setArea] = useState("Extension API");
  const [resting, setResting] = useState(false);
  const arrive = useCallback((next: number, rests: boolean) => {
    setStop(next);
    setResting(rests);
  }, []);

  // The race starts on the first real visit, not when a tab's scroll flies past it.
  useEffect(() => {
    if (stop !== 1 || !resting || run) return;
    const timer = setTimeout(() => setRun(1), 300);
    return () => clearTimeout(timer);
  }, [stop, resting, run]);

  // A new stop changes no scene, so React skips them while the camera flies.
  const scenes = useMemo(
    () => [
      <EditorScene key="editor" />,
      <RaceScene key="race" run={run} />,
      <MemoryScene key="memory" />,
      <HostScene key="host" />,
      <CoverageScene key="coverage" area={area} onPick={setArea} />,
      <IconScene key="icon" />,
    ],
    [run, area],
  );

  return (
    <>
      <Frame stop={stop} />
      <main>
        <div className="journey pt-12 lg:pt-0">
          <Stage onStop={arrive} scenes={scenes} />
          <div>
            <Hero />
            <Speed onReplay={() => setRun(run + 1)} />
            <Memory />
            <Extensions />
            <Coverage area={area} onPick={setArea} />
            <Install />
          </div>
        </div>
        <Closing />
      </main>
      <div className="mx-auto max-w-[1760px] px-6 pb-16 [--indent:0px] sm:px-12 lg:px-20 lg:pb-20">
        <Footer />
      </div>
    </>
  );
}
