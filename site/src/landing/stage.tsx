import { useEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";

type Camera = { y: number; tilt: number; turn: number; scale: number; shift: number; rise: number };
// `fit` is the size in world pixels the camera keeps in frame, `rise` the height it looks at.
type Stop = { tilt: number; turn: number; fit: [number, number]; rise?: number };

const spacing = 1512;
const line = 14;
// The road repeats after 22 floor dots, 66 squares of a stream.
const tile = 1386;
// Seconds the camera trails the scroll, and its angles trail its place.
const settle = 0.26;
const trail = 0.12;
const stops: Stop[] = [
  { tilt: 44, turn: -22, fit: [1090, 940] },
  { tilt: 48, turn: -28, fit: [1060, 960] },
  { tilt: 56, turn: 24, fit: [980, 980], rise: 185 },
  { tilt: 46, turn: -25, fit: [1020, 940] },
  { tilt: 58, turn: -32, fit: [980, 960], rise: 285 },
  { tilt: 48, turn: -28, fit: [980, 900] },
];

export function at({ x = 0, y = 0, z = 0, delay = 0 }) {
  return {
    "--x": `${x}px`,
    "--y": `${y}px`,
    "--z": `${z}px`,
    "--delay": `${delay}s`,
  } as CSSProperties;
}

function cameraAt(position: number, width: number, height: number, wide: boolean): Camera {
  const from = Math.floor(position);
  const part = position - from;
  const [a, b] = [stops[from], stops[Math.min(from + 1, stops.length - 1)]].map((stop) => ({
    ...stop,
    shift: wide ? width * 0.205 : 0,
    scale: Math.min((width * (wide ? 0.58 : 0.94)) / stop.fit[0], (height * 0.86) / stop.fit[1]),
  }));
  const mix = (start: number, stop: number) => start + (stop - start) * part;
  return {
    y: position * spacing,
    tilt: mix(a.tilt, b.tilt),
    turn: mix(a.turn, b.turn),
    rise: mix(a.rise ?? 0, b.rise ?? 0),
    shift: mix(a.shift, b.shift),
    // The camera rises between two stops.
    scale: mix(a.scale, b.scale) * (1 - 0.22 * Math.sin(Math.PI * part)),
  };
}

/** One step of a critically damped spring, the same at 60 and 120 Hz. */
function follow(position: number, speed: number, target: number, seconds: number) {
  const stiffness = 2 / settle;
  // One section takes about a second, and a jump over several flies faster but never cuts.
  const limit = (2.2 + 0.9 * Math.abs(target - position)) * settle;
  const behind = Math.max(-limit, Math.min(limit, position - target));
  const push = (speed + stiffness * behind) * seconds;
  const decay = Math.exp(-stiffness * seconds);
  return {
    position: position - behind + (behind + push) * decay,
    speed: (speed - stiffness * push) * decay,
  };
}

function toward(from: Camera, to: Camera, part: number): Camera {
  const mix = (key: keyof Camera) => from[key] + (to[key] - from[key]) * part;
  return {
    y: mix("y"),
    tilt: mix("tilt"),
    turn: mix("turn"),
    scale: mix("scale"),
    shift: mix("shift"),
    rise: mix("rise"),
  };
}

const ease = (part: number) => part * part * (3 - 2 * part);

/** The stop at a scroll offset: whole while a section rests, a fraction on the way to the next. */
function positionAt(scroll: number, view: number, sections: { top: number; height: number }[]) {
  for (let index = sections.length - 1; index > 0; index--) {
    if (scroll >= sections[index].top) return index;
    const before = sections[index - 1];
    const leave = before.top + Math.max(0, before.height - view);
    if (scroll >= leave) {
      return index - 1 + ease((scroll - leave) / (sections[index].top - leave));
    }
  }
  return 0;
}

export function Stage({
  scenes,
  onStop,
}: {
  scenes: ReactNode[];
  onStop: (stop: number, resting: boolean) => void;
}) {
  const stage = useRef<HTMLDivElement>(null);
  const world = useRef<HTMLDivElement>(null);
  const road = useRef<HTMLDivElement>(null);
  const [near, setNear] = useState(0);
  // A scene rises when the camera first comes near and then stays up behind it.
  const [reached, setReached] = useState(0);
  const [resting, setResting] = useState(false);

  useEffect(() => {
    onStop(near, resting);
  }, [near, resting, onStop]);

  useEffect(() => {
    const still = matchMedia("(prefers-reduced-motion: reduce)");
    const counter = document.querySelector("[data-line]")!;
    const openTab = document.querySelector<HTMLElement>(".open-tab")!;
    const tabs = [...document.querySelectorAll<HTMLElement>(".tab")];
    let places: { left: number; width: number }[] = [];
    const texts = [...document.querySelectorAll<HTMLElement>("[data-stop]")];
    let sections: { top: number; height: number }[] = [];
    let wide = true;
    let view = innerHeight;
    let position = -1;
    let speed = 0;
    let camera: Camera | undefined;
    let last = 0;
    let width = 0;
    let height = 0;
    let look = { x: 0, y: 0 };
    let seen = { x: 0, y: 0 };
    let frame = 0;

    const measure = () => {
      wide = matchMedia("(width >= 64rem)").matches;
      ({ offsetWidth: width, offsetHeight: height } = stage.current!);
      // A resize moves the frame, not the camera, so nothing flies.
      camera = undefined;
      places = tabs.map((tab) => ({ left: tab.offsetLeft, width: tab.offsetWidth }));
      const above = wide ? 0 : height + 48;
      view = innerHeight - above;
      sections = texts.map((section) => ({
        top: section.getBoundingClientRect().top + scrollY - above,
        height: section.offsetHeight,
      }));
      request();
    };

    const draw = (now: number) => {
      frame = 0;
      const seconds = last ? Math.min(0.05, (now - last) / 1000) : 1 / 60;
      last = now;
      const target = positionAt(scrollY, view, sections);
      if (still.matches) {
        position = Math.round(target);
        speed = 0;
        look = seen = { x: 0, y: 0 };
      } else if (position < 0) position = target;
      else {
        ({ position, speed } = follow(position, speed, target, seconds));
        // The spring can swing a little past the first or the last stop.
        position = Math.min(stops.length - 1, Math.max(0, position));
      }
      if (Math.abs(target - position) < 0.0005 && Math.abs(speed) < 0.005) {
        position = target;
        speed = 0;
      }
      const glance = 1 - Math.exp(-seconds / 0.2);
      seen = { x: seen.x + (look.x - seen.x) * glance, y: seen.y + (look.y - seen.y) * glance };

      const goal = cameraAt(position, width, height, wide);
      camera =
        camera && !still.matches ? toward(camera, goal, 1 - Math.exp(-seconds / trail)) : goal;
      const { y, tilt, turn, scale, shift, rise } = camera;
      world.current!.style.transform = `translate(${shift}px, 14px) scale3d(${scale}, ${scale}, ${scale}) rotateX(${tilt - seen.y * 5}deg) rotateZ(${turn + seen.x * 5}deg) translate3d(0, ${-y}px, ${-rise}px)`;
      const start = Math.floor((y - 2100) / tile) * tile;
      road.current!.style.transform = `translateY(${start}px)`;
      counter.textContent = `Ln ${1 + Math.round(y / line)}, Col 1`;
      // The hero has no tab, so tab 0 belongs to stop 1.
      const along = Math.max(0, position - 1);
      const from = places[Math.floor(along)];
      const to = places[Math.ceil(along)];
      const left = from.left + (to.left - from.left) * (along % 1);
      openTab.style.width = `${from.width + (to.width - from.width) * (along % 1)}px`;
      openTab.style.transform = `translate(${left}px, ${Math.max(0, 1 - position) * 100}%)`;
      // Text fades while the camera travels, so no scene passes behind readable words.
      texts.forEach((text, index) => {
        const away = Math.abs(position - index);
        text.style.opacity = wide ? String(Math.min(1, Math.max(0, 1.15 - away * 4))) : "";
      });
      const closest = Math.round(position);
      setNear(closest);
      setReached((before) => Math.max(before, Math.ceil(position - 0.12)));
      setResting(Math.abs(position - closest) < 0.06);

      const settled =
        position === target &&
        Math.abs(goal.y - y) < 0.1 &&
        Math.abs(look.x - seen.x) < 0.002 &&
        Math.abs(look.y - seen.y) < 0.002;
      if (settled || still.matches) last = 0;
      else request();
    };
    const request = () => {
      frame ||= requestAnimationFrame(draw);
    };
    const point = (event: PointerEvent) => {
      if (still.matches || event.pointerType !== "mouse") return;
      look = { x: event.clientX / innerWidth - 0.5, y: event.clientY / innerHeight - 0.5 };
      request();
    };

    // Tab scrolls no further than the link it reaches, where the text of its section can still be faded.
    const reveal = ({ target }: FocusEvent) => {
      if (!wide || !(target instanceof Element) || !target.matches(":focus-visible")) return;
      const index = texts.findIndex((text) => text.contains(target));
      if (index >= 0 && positionAt(scrollY, view, sections) !== index) {
        texts[index].scrollIntoView();
      }
    };

    // Before the listeners: a pointer can ask for a frame ahead of the observer's first call.
    measure();
    const resize = new ResizeObserver(measure);
    resize.observe(document.body);
    resize.observe(stage.current!);
    // The tabs change width when their font arrives.
    tabs.forEach((tab) => resize.observe(tab));
    still.addEventListener("change", request);
    window.addEventListener("scroll", request, { passive: true });
    window.addEventListener("pointermove", point);
    window.addEventListener("focusin", reveal);
    return () => {
      cancelAnimationFrame(frame);
      resize.disconnect();
      still.removeEventListener("change", request);
      window.removeEventListener("scroll", request);
      window.removeEventListener("pointermove", point);
      window.removeEventListener("focusin", reveal);
    };
  }, []);

  return (
    <div ref={stage} aria-hidden className="stage">
      <div
        ref={world}
        className="world"
        style={{
          transform: `translateX(min(20.5vw, 100vw - 64rem)) scale(0.68) rotateX(${stops[0].tilt}deg) rotateZ(${stops[0].turn}deg)`,
        }}
      >
        <div ref={road} className="road">
          {[-440, 500].map((x) => (
            <div key={x} className="stream" style={{ left: x }}>
              <i />
              <i />
              <i />
            </div>
          ))}
        </div>
        {scenes.map((scene, index) => (
          <div
            key={index}
            className="group"
            data-near={index >= near - 3 && index <= near + 1}
            data-on={index <= reached}
            style={{ "--stop": `${index * spacing}px` } as CSSProperties}
          >
            {scene}
          </div>
        ))}
      </div>
      <div className="veil" />
    </div>
  );
}
