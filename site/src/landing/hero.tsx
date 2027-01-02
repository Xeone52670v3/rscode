import { RustMark } from "../icon";
import editor from "../images/editor.webp";
import icon from "../images/icon.webp";
import { latest, repo } from "../platform";
import { Card, Line, Pill } from "./card";
import { Downloads } from "./downloads";
import { HostCard } from "./extensions";
import { textLink } from "./section";
import { at } from "./stage";

export function Hero() {
  return (
    <section id="top" data-stop className="stop pointer-events-none">
      <div className="hold mx-auto flex max-w-[1760px] flex-col px-6 pt-4 pb-10 sm:px-12 lg:min-h-svh lg:justify-center lg:px-20 lg:pt-20 lg:pb-12">
        <div className="pointer-events-auto lg:w-[37%]">
          <h1 className="max-w-[9em] text-[42px]/[1.02] font-medium tracking-[-0.04em] sm:text-[56px]/[1] lg:text-[clamp(42px,4.1vw,74px)]/[1]">
            Visual Studio Code, rebuilt in{" "}
            <span className="group/rust inline-flex items-baseline gap-[0.12em] whitespace-nowrap text-rust">
              <RustMark className="size-[0.8em] self-center transition-transform duration-700 ease-out-expo group-hover/rust:rotate-90 motion-reduce:transition-none" />
              Rust
            </span>
          </h1>
          <p className="mt-6 max-w-[21em] text-lg/[1.5] tracking-[-0.012em] text-pretty text-muted">
            Your VS Code extensions, settings and shortcuts in a native app. It opens in{" "}
            <b className="font-medium text-fg">under a second</b> and uses{" "}
            <b className="font-medium text-fg">a fifth of the peak memory</b>.
          </p>
          <div className="mt-8">
            <Downloads />
          </div>
          <p className="mt-6 max-w-[34em] text-sm text-muted">
            <a href={`${repo}#install-from-the-terminal`} className={textLink}>
              Terminal commands
            </a>
            <span className="px-2">·</span>
            <a href={latest} className={textLink}>
              All downloads
            </a>
            <span className="px-2">·</span>
            Open source, Apache‑2.0
          </p>
        </div>
      </div>
    </section>
  );
}

export function EditorScene() {
  return (
    <>
      <Card
        x={60}
        y={-560}
        z={40}
        width={720}
        icon={<img src={icon} alt="" width="512" height="512" className="size-[54px]" />}
        name="RSCode"
        detail="Rust and GPUI"
        state={
          <>
            Free
            <br />
            Apache-2.0
          </>
        }
      >
        <div className="mt-6">
          <Line lit end="Rust">
            Workbench
          </Line>
        </div>
      </Card>
      <div className="item slab" style={at({ x: 60, y: -20, z: 90 })}>
        <img
          src={editor}
          alt=""
          width="2047"
          height="1169"
          className="block w-[980px] max-w-none rounded-[22px]"
        />
      </div>
      <HostCard x={150} y={570} z={70} />
      <Pill x={-440} y={330} z={20} delay={0.15}>
        <span className="text-subtle">$ </span>rscode .
      </Pill>
    </>
  );
}
