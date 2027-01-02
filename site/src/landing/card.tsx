import type { ReactNode } from "react";

import editor from "../images/editor.webp";
import { at } from "./stage";

type Place = { x?: number; y?: number; z?: number; delay?: number };

export function Card({
  width,
  icon,
  name,
  detail,
  state,
  children,
  ...place
}: Place & {
  width: number;
  icon: ReactNode;
  name: string;
  detail: string;
  state: ReactNode;
  children?: ReactNode;
}) {
  return (
    <div className="item slab px-[38px] py-[34px]" style={{ ...at(place), width }}>
      <div className="flex items-center gap-5">
        <span className="grid size-[76px] shrink-0 place-items-center rounded-[20px] bg-white/8 ring-1 ring-white/10 ring-inset">
          {icon}
        </span>
        <div>
          <p className="text-[36px]/[1.1] font-medium tracking-[-0.03em]">{name}</p>
          <p className="text-2xl text-muted">{detail}</p>
        </div>
        <div className="ml-auto text-right text-[23px]/[1.25] text-muted">{state}</div>
      </div>
      {children}
    </div>
  );
}

export function Meter({ label, value, share }: { label: string; value: string; share: number }) {
  return (
    <div>
      <p className="mb-2 flex justify-between text-[21px] text-muted">
        <span>{label}</span>
        <span>{value}</span>
      </p>
      <i className="meter" style={{ "--share": share } as React.CSSProperties} />
    </div>
  );
}

export function Line({
  lit = false,
  children,
  end,
}: {
  lit?: boolean;
  children: ReactNode;
  end: string;
}) {
  return (
    <p className="flex h-[62px] items-center gap-[18px] border-t border-white/10 text-[26px]">
      <Light lit={lit} />
      {children}
      <span className="ml-auto text-[23px] text-muted">{end}</span>
    </p>
  );
}

export function Light({ lit = true }: { lit?: boolean }) {
  return (
    <i
      className={`inline-block size-3.5 shrink-0 rounded-full ${lit ? "bg-spark shadow-[0_0_16px_var(--color-spark)]" : "bg-subtle"}`}
    />
  );
}

export function Pill({ children, ...place }: Place & { children: ReactNode }) {
  return (
    <p
      className="item rounded-full bg-[#1b1714] px-[26px] py-3 font-mono text-[25px] tracking-[-0.03em] whitespace-nowrap ring-[1.5px] ring-white/15 ring-inset"
      style={at(place)}
    >
      {children}
    </p>
  );
}

/** The editor window, standing up from the floor. */
export function Window(place: Place) {
  return (
    <div className="item" style={at(place)}>
      <img
        src={editor}
        alt=""
        width="2047"
        height="1169"
        className="standing w-[760px] max-w-none rounded-[22px]"
      />
    </div>
  );
}
