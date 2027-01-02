import { repo } from "../platform";
import { areas, parts, verified } from "./facts";
import { Section, textLink } from "./section";
import { at } from "./stage";

type Pick = { area: string; onPick: (area: string) => void };

const areaNamed = (name: string) => areas.find(([area]) => area === name)!;
// From the floor up. An area too small for a plate of its own shares the lowest one.
const plates = [
  { name: "Five smaller areas", areas: areas.filter(([, done, open]) => done + open < 15) },
  ...[
    "Platform services",
    "Workbench services",
    "Editor features",
    "Workbench features",
    "Extension API",
    "Built-in extensions",
  ].map((name) => ({ name, areas: [areaNamed(name)] })),
].map((plate) => ({
  ...plate,
  done: plate.areas.reduce((sum, [, done]) => sum + done, 0),
  all: plate.areas.reduce((sum, [, done, open]) => sum + done + open, 0),
  // Made once, so React skips the 442 squares when the area changes.
  squares: plate.areas.map(([area, done, open]) =>
    Array.from({ length: done + open }, (_, index) => (
      <i key={`${area} ${index}`} data-open={index >= done || undefined} />
    )),
  ),
}));

export function Coverage({ area: active, onPick }: Pick) {
  return (
    <Section
      id="coverage"
      title={`${parts} parts of VS Code. ${verified} match 1:1.`}
      lede={
        <>
          Upstream tests or a named check against VS Code 1.151.0 decide each part. An outlined
          square is a gap, and{" "}
          <a href={`${repo}/blob/main/port/ledger.md`} className={textLink}>
            the ledger
          </a>{" "}
          lists it.
        </>
      }
    >
      <ul className="-mx-3 mt-7 max-w-[22rem] text-[15px]">
        {areas.map(([area, done, open]) => (
          <li key={area}>
            <button
              type="button"
              aria-pressed={active === area}
              onPointerEnter={() => onPick(area)}
              onFocus={() => onPick(area)}
              onClick={() => onPick(area)}
              className="flex w-full cursor-pointer justify-between rounded-lg px-3 py-[5px] text-muted transition-colors duration-150 aria-pressed:bg-white/8 aria-pressed:text-fg"
            >
              {area}
              <span className="tabular-nums">
                {done}/{done + open}
              </span>
            </button>
          </li>
        ))}
      </ul>
    </Section>
  );
}

export function CoverageScene({ area: active, onPick }: Pick) {
  return plates.map(({ name, areas: inside, done, all, squares }, level) => (
    <div
      key={name}
      className="item"
      style={at({ z: 40 + level * 104, delay: level * 0.05 })}
      onPointerEnter={() => onPick(inside[0][0])}
    >
      <div className="slab plate" data-out={inside.some(([area]) => area === active)}>
        <div className="parts">
          {inside.map(([area], index) => (
            <span key={area} className="contents" data-on={area === active}>
              {index > 0 && <i className="invisible" />}
              {squares[index]}
            </span>
          ))}
        </div>
        <p className="flex h-12 items-center justify-between text-[23px] font-medium tracking-[-0.02em]">
          {name}
          <span className="font-normal text-muted tabular-nums">
            {done}/{all}
          </span>
        </p>
      </div>
    </div>
  ));
}
