import type { ReactNode } from "react";

export const textLink = "text-fg/85 underline underline-offset-4 hover:text-fg";
export const title =
  "text-[21px]/[1.4] font-medium tracking-[-0.02em] lg:text-[clamp(20px,1.46vw,27px)]/[1.38]";
export const lede =
  "text-[21px]/[1.4] tracking-[-0.02em] text-pretty text-muted lg:text-[clamp(20px,1.46vw,27px)]/[1.38]";

// Nine rows of nine: x is a light dot, o an orange one.
type Feature = { dots: string; title: string; text: string };

export function Section({
  id,
  title: heading,
  lede: text,
  features = [],
  note,
  children,
}: {
  id: string;
  title: string;
  lede: ReactNode;
  features?: Feature[];
  note?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <section id={id} data-stop className="stop pointer-events-none">
      <div className="hold mx-auto flex max-w-[1760px] flex-col px-6 py-10 sm:px-12 lg:min-h-svh lg:px-20 lg:pt-20 lg:pb-14">
        <div className="pointer-events-auto max-w-[30rem] lg:my-auto lg:w-[34%] lg:min-w-[25rem]">
          <h2 className={title}>{heading}</h2>
          <p className={`mt-3 ${lede}`}>{text}</p>
          {features.length > 0 && (
            <div className="mt-11 grid grid-cols-2 gap-x-7">
              {features.map((feature) => (
                <div key={feature.title}>
                  <Dots rows={feature.dots.split(" ")} />
                  <h3 className="mt-5 text-base font-medium tracking-[-0.012em]">
                    {feature.title}
                  </h3>
                  <p className="mt-1 text-[15px]/[1.5] text-pretty text-muted">{feature.text}</p>
                </div>
              ))}
            </div>
          )}
          {children}
        </div>
        {note && (
          <p className="pointer-events-auto mt-9 max-w-[30rem] text-sm/[1.5] text-pretty text-subtle lg:mt-6 lg:w-[34%]">
            {note}
          </p>
        )}
      </div>
    </section>
  );
}

function Dots({ rows }: { rows: string[] }) {
  return (
    <svg aria-hidden width="54" height="54" viewBox="0 0 54 54">
      {rows.flatMap((row, y) =>
        [...row].map(
          (dot, x) =>
            dot !== "." && (
              <rect
                key={`${x},${y}`}
                x={x * 6}
                y={y * 6}
                width="4.4"
                height="4.4"
                rx="1"
                className={dot === "o" ? "fill-spark" : "fill-fg"}
              />
            ),
        ),
      )}
    </svg>
  );
}
