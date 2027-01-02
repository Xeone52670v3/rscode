import icon from "../images/icon.webp";
import { Card, Light, Line, Meter, Pill, Window } from "./card";
import { api, areas, benchmark, measured } from "./facts";
import { Section } from "./section";

const calls = [
  ["registerHoverProvider", "Editor"],
  ["createSourceControl", "Source Control"],
  ["startDebugging", "Run and Debug"],
] as const;
const covered = (["Extension API", "Extension host", "Built-in extensions"] as const).map((name) =>
  areas.find(([area]) => area === name)!,
);
const labels = ["API parts", "Host", "Built-ins"];

export function Extensions() {
  return (
    <Section
      id="extensions"
      title="Your extensions run unchanged."
      lede="RSCode runs VS Code's own extension host. An extension calls the API it always called, and a Rust workbench answers."
      features={[
        {
          dots: "xxxx.xxxx x..x.x..x x..x.x..x xxxx.xxxx ......... xxxx.oooo x..x.o..o x..x.o..o xxxx.oooo",
          title: "Any extension store",
          text: "Open VSX by default. Add VS Code galleries, or install Zed themes.",
        },
        {
          dots: "....x.... ....x.... ....x.... ..x.x.x.. ...xxx... ....x.... o.......o o.......o ooooooooo",
          title: "Bring your setup",
          text: "Import settings, shortcuts and extensions from VS Code.",
        },
      ]}
      note={`${api[1]} of the ${api[1] + api[2]} Extension API parts match VS Code 1.151.0. The ledger lists the gaps.`}
    />
  );
}

export function HostScene() {
  return (
    <>
      <Card
        x={40}
        y={-530}
        z={40}
        width={720}
        icon={<img src={icon} alt="" width="512" height="512" className="size-[54px]" />}
        name="Workbench"
        detail="Rust and GPUI"
        state={
          <>
            {benchmark.rscode.peak} MiB
            <br />
            RSCode total peak
          </>
        }
      >
        <div className="mt-6">
          <Line lit end="Rust">
            Editor
          </Line>
        </div>
      </Card>
      <HostCard z={90} />
      <Window x={0} y={520} z={120} delay={0.1} />
      <Pill x={-440} y={210} z={20} delay={0.15}>
        <span className="text-subtle">vscode.</span>languages
      </Pill>
      <Pill x={500} y={250} z={20} delay={0.2}>
        <span className="text-subtle">vscode.</span>debug
      </Pill>
    </>
  );
}

export function HostCard(place: { x?: number; y?: number; z?: number }) {
  return (
    <Card
      {...place}
      width={760}
      icon={
        <svg
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.7"
          strokeLinejoin="round"
          className="size-10"
        >
          <rect x="3.5" y="10.5" width="10" height="10" rx="1.5" />
          <path d="M8.5 10.5v10M3.5 15.5h10" />
          <rect x="14.5" y="3.5" width="6" height="6" rx="1.2" />
        </svg>
      }
      name="Extension Host"
      detail="VS Code's own, on Bun"
      state={
        <>
          <Light /> Running
          <br />
          {measured.host} MiB
        </>
      }
    >
      <div className="mt-7 mb-5 grid grid-cols-3 gap-6">
        {covered.map(([area, done, open], index) => (
          <Meter
            key={area}
            label={labels[index]}
            value={`${done} of ${done + open}`}
            share={done / (done + open)}
          />
        ))}
      </div>
      {calls.map(([call, answer], index) => (
        <Line key={call} lit={index !== 1} end={answer}>
          <span className="font-mono tracking-[-0.03em]">{call}</span>
        </Line>
      ))}
    </Card>
  );
}
