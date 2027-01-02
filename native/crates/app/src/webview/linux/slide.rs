//! A view that shows a part of a page that can be taller than itself: a notebook's back layer, whose page is as tall as
//! the notebook (`ClipView`).
//!
//! WebKit hands an offscreen view over as one shared-memory image of the whole view for every frame. A view as tall as
//! the notebook cost a copy of all of it for each frame of an animation anywhere in it (a full core for 10 frames a
//! second at 16000 pixels), and past the GPU's largest texture (16384 pixels) WebKit painted nothing, so the outputs and
//! Markdown of a long notebook were gone.
//!
//! The view is at most about two screens tall instead, and the host page moves its frames, which keep the height of the notebook,
//! up behind it: the page inside lays out and measures as upstream's does. The scripts run later than the scroll, so a
//! frame has to say which part it shows: the host page paints the part's top into a mark below the part in the same
//! rendering update that moves the frames. The texture stays where its own mark says until a frame of the next part
//! comes, so what it shows always scrolls with the cells. The pointer goes by the part the page was told last instead: WebKit
//! runs the script before it takes an event sent after it, whether or not a frame of that part came. In the other
//! direction a script can pass a button event queued behind a hover (`PressOrder`). Keep the page in place until the
//! button is up and the page has reported both events.

use std::time::Instant;

use super::press_order::PRESS_REPORT_TIMEOUT;

/// The mark's size in the page's pixels: two halves of `MARK_WIDTH`, `MAGIC` and the top as a color.
pub(super) const MARK_WIDTH: f32 = 8.;
pub(super) const MARK_HEIGHT: f32 = 8.;
/// Tells a page with the mark from one that has not run the script yet.
const MAGIC: u32 = 0xa53c69;
/// Tops are multiples of this, whole device pixels at every quarter, third and tenth of a scale.
const STEP: f32 = 60.;
/// The least a part holds beyond what is shown, but for `STEP`s: a small window scrolls as fast as a large one.
const SPARE: f32 = 1000.;

/// The part of the page the view shows, in the page's pixels.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Slide {
    /// The height of the part, and of the page.
    pub height: f32,
    page_height: f32,
    /// The top of what is shown of the page, as last given.
    shown_top: f32,
    /// The part's top: asked for, told the page last with the page's height, and in the pixels the texture holds.
    top: f32,
    told: Option<(f32, f32)>,
    painted: Option<f32>,
    /// Pixels without a mark came since: what they changed is not in the texture.
    missed: bool,
    /// Ask once more after an unmarked frame, keeping the last input origin until the script actually goes.
    retry: bool,
    /// Releases and presses wait separately. A late mousedown cannot acknowledge a release after a long drag.
    /// This outlives keyboard focus, which the view can give up before the button reports arrive.
    unreported: [u32; 2],
    wait_until: Option<Instant>,
}

impl Slide {
    /// Asks for a part that holds the `height` pixels shown from `top` of a page of `page_height`. A frame of a new part
    /// takes some 30 ms, so most of what the part holds beyond them lies ahead of the scroll, and the next one is asked
    /// for with half of it left.
    pub fn follow(&mut self, top: f32, height: f32, page_height: f32) {
        let spare = (height.max(SPARE) + STEP * 4.).ceil();
        self.height = (height.ceil() + spare).min(page_height.ceil());
        self.page_height = page_height;
        let last = ((page_height - self.height) / STEP).ceil().max(0.) * STEP;
        let (above, below) = (top - self.top, self.top + self.height - (top + height));
        let scrolled = top - std::mem::replace(&mut self.shown_top, top);
        let above_needed = if scrolled < 0. { spare / 2. } else { 0. };
        let below_needed = if scrolled > 0. { spare / 2. } else { 0. };
        let covers = (self.top == 0. || above >= above_needed) && (self.top == last || below >= below_needed);
        if self.top > last || !covers {
            let behind = (spare / 8.).max(STEP);
            let above = if scrolled < 0. { spare - behind } else { behind };
            self.top = (((top - above) / STEP).floor() * STEP).clamp(0., last);
        }
    }

    /// Where the painted part starts in the page.
    pub fn painted_top(&self) -> f32 {
        self.painted.unwrap_or(0.)
    }

    /// Where the part the page was told to show starts in the page: the origin of the pointer events it is sent.
    pub fn told_top(&self) -> f32 {
        self.told.map_or(0., |(top, _)| top)
    }

    /// GTK can queue both the press and its release before the page sees either. A grab or a missing DOM event
    /// must not hold up the next part forever. A release after a long drag gets its own wait.
    pub fn button_sent(&mut self, down: bool, now: Instant) {
        if self.wait_until.is_some_and(|until| now >= until) {
            self.unreported = [0; 2];
        }
        self.unreported[usize::from(down)] += 1;
        self.wait_until = Some(now + PRESS_REPORT_TIMEOUT);
    }

    pub fn button_reported(&mut self, down: bool) {
        let pending = &mut self.unreported[usize::from(down)];
        *pending = pending.saturating_sub(1);
    }

    /// The latest request replaces any made while waiting. The GTK pump asks for a new placement even if the
    /// report changed no pixels, so the script, the popup anchor and the listeners change together.
    pub fn ready(&self, pressed: bool) -> bool {
        if !self.retry && self.told == Some((self.top, self.page_height)) {
            return false;
        }
        (!pressed && self.unreported == [0; 2]) || self.wait_until.is_none_or(|until| Instant::now() >= until)
    }

    /// A script sent to the initial empty document may have used up the retry before the host page loaded.
    pub fn loaded(&mut self) {
        self.retry = true;
    }

    /// Reads the `mark` of the pixels GTK painted: the top of their part, and whether all of them are new to the
    /// texture, as those of another part are and the first after some without a mark. `None` if they have none, as of a
    /// page that is still to run the script, which it is then told again. The texture has them once `uploaded` says so.
    pub fn painted(&mut self, mark: [u32; 2]) -> Option<(f32, bool)> {
        let [MAGIC, top @ 0..=0x00ff_ffff] = mark else {
            self.retry |= !self.missed;
            self.missed = true;
            return None;
        };
        let top = top as f32 * STEP;
        Some((top, self.painted != Some(top) || self.missed))
    }

    /// The texture took the pixels of the part at `top`. Until then it is drawn where the pixels it still has belong.
    pub fn uploaded(&mut self, top: f32) {
        self.painted = Some(top);
        self.missed = false;
    }

    /// The script that has the host page show the part, if it was not told to yet.
    pub fn script(&mut self, pressed: bool) -> Option<String> {
        if !self.ready(pressed) {
            return None;
        }
        self.retry = false;
        self.told = Some((self.top, self.page_height));
        let (top, page_height, color) = (self.top, self.page_height, (self.top / STEP) as u32);
        Some(format!(
            r#"(() => {{
	let mark = document.getElementById('rscode-slide');
	if (!mark) {{
		const style = document.createElement('style');
		// `clip`, not `hidden`: focusing or revealing an element in a frame would scroll the host page.
		style.textContent = `html {{ overflow: hidden; }}
			body {{ position: relative; overflow: clip !important; }}
			body > iframe {{ top: var(--rscode-slide-top); height: var(--rscode-slide-height) !important; }}
			#rscode-slide {{ position: fixed; left: 0; bottom: 0; box-sizing: border-box; width: {mark_width}px; height: {MARK_HEIGHT}px; border-left: {MARK_WIDTH}px solid #{MAGIC:06x}; pointer-events: none; }}`;
		mark = document.createElement('div');
		mark.id = 'rscode-slide';
		mark.setAttribute('aria-hidden', 'true');
		document.documentElement.append(style, mark);
	}}
	document.documentElement.style.setProperty('--rscode-slide-top', '-{top}px');
	document.documentElement.style.setProperty('--rscode-slide-height', '{page_height}px');
	mark.style.backgroundColor = '#{color:06x}';
}})();"#,
            mark_width = MARK_WIDTH * 2.,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{Instant, MAGIC, PRESS_REPORT_TIMEOUT, STEP, Slide};

    /// A slide over a page of 100000 pixels in a list 1000 high.
    fn at(top: f32) -> Slide {
        let mut slide = Slide::default();
        slide.follow(top, 1000., 100_000.);
        slide
    }

    #[test]
    fn a_view_is_as_tall_as_its_page_up_to_two_screens() {
        for (page_height, view_height) in [(500., 500.), (2000.5, 2001.), (5000., 2240.), (1_000_000., 2240.)] {
            let mut slide = Slide::default();
            slide.follow(0., 1000., page_height);
            assert_eq!((slide.top, slide.height), (0., view_height), "a page of {page_height}");
        }
    }

    #[test]
    fn a_scroll_asks_for_another_part_with_half_of_what_lies_ahead_left() {
        let mut slide = at(50_000.);
        let first = slide.top;
        // The page's pixels above and below the 1000 shown.
        let around = |slide: &Slide, top: f32| (top - slide.top, slide.top + slide.height - top - 1000.);
        let (above, below) = around(&slide, 50_000.);
        assert!(above > 100. && below > 1000., "most of it below: {above} and {below}");
        slide.follow(50_400., 1000., 100_000.);
        assert_eq!(slide.top, first);
        slide.follow(50_500., 1000., 100_000.);
        assert!(slide.top > first);
        let second = slide.top;
        // Back up a little it has all it needs above, then asks for a part that lies above.
        slide.follow(50_500., 1000., 100_000.);
        assert_eq!(slide.top, second);
        slide.follow(50_450., 1000., 100_000.);
        let (above, below) = around(&slide, 50_450.);
        assert!(above > 1000. && below > 100., "most of it above: {above} and {below}");
    }

    #[test]
    fn every_scroll_position_of_every_page_is_inside_its_part() {
        for page_height in [900_f32, 2240., 2241., 7777., 100_000.] {
            for height in [40_f32, 333., 1000.] {
                let mut slide = Slide::default();
                let last = (page_height - height).max(0.);
                // Down in uneven steps, then up in larger ones.
                let down = (0..).map(|step| step as f32 * 97.).take_while(|top| *top < last);
                let up = (0..).map(|step| last - step as f32 * 811.).take_while(|top| *top > 0.);
                for top in down.chain([last]).chain(up).chain([0.]) {
                    slide.follow(top, height, page_height);
                    assert_eq!(slide.top % STEP, 0.);
                    assert!(slide.top <= top && (top + height).min(page_height) <= slide.top + slide.height, "{top} of {page_height} in {slide:?}");
                }
            }
        }
        // Cells that go away leave the part past the end of the page.
        let mut slide = at(90_000.);
        slide.follow(0., 1000., 3000.);
        assert_eq!(slide.top, 0.);
    }

    #[test]
    fn pixels_stay_where_their_mark_says_until_the_next_part_is_painted() {
        let mut slide = at(0.);
        assert!(slide.script(false).is_some());
        assert_eq!(slide.script(false), None, "told once");
        assert_eq!(slide.painted([u32::MAX; 2]), None);
        assert!(slide.script(false).is_some(), "a page without the mark is told again");
        assert_eq!(slide.painted([MAGIC, 0]), Some((0., true)));
        slide.uploaded(0.);
        assert_eq!(slide.painted([MAGIC, 0]), Some((0., false)));
        assert_eq!(slide.painted([u32::MAX; 2]), None);
        assert_eq!(slide.painted([MAGIC, 0]), Some((0., true)), "what the pixels without a mark changed is still to be taken");
        slide.uploaded(0.);
        assert!(slide.script(false).is_some());
        slide.follow(50_000., 1000., 100_000.);
        let script = slide.script(false).expect("another part");
        assert_eq!(slide.painted_top(), 0.);
        let color = (slide.top / STEP) as u32;
        assert!(script.contains(&format!("'#{color:06x}'")) && script.contains(&format!("'-{}px'", slide.top)), "{script}");
        assert_eq!(slide.painted([MAGIC, color]), Some((slide.top, true)));
        assert_eq!(slide.painted_top(), 0., "a refused upload leaves the pixels of the part before");
        assert_eq!(slide.painted([MAGIC, color]), Some((slide.top, true)), "all of them go again");
        slide.uploaded(slide.top);
        assert_eq!(slide.painted_top(), slide.top);
        assert_eq!(slide.painted([MAGIC, color]), Some((slide.top, false)));
        // An unreadable second sample is not a 24-bit RGB offset.
        assert_eq!(slide.painted([MAGIC, u32::MAX]), None);
        assert_eq!(slide.painted_top(), slide.top);
        assert!(slide.script(false).is_some());
        assert_eq!(slide.painted([MAGIC, color]), Some((slide.top, true)));
    }

    #[test]
    fn the_pointer_goes_by_the_part_the_page_was_told_not_the_one_painted() {
        let mut slide = at(0.);
        slide.script(false);
        slide.painted([MAGIC, 0]);
        slide.uploaded(0.);
        slide.follow(50_000., 1000., 100_000.);
        assert_eq!(slide.told_top(), 0., "a page that was not told yet shows the part before");
        slide.script(false);
        assert_eq!((slide.told_top(), slide.painted_top()), (slide.top, 0.));
    }

    #[test]
    fn a_slide_cannot_pass_a_press_and_release_queued_behind_a_hover() {
        let mut slide = at(5000.);
        slide.script(false).unwrap();
        let first = slide.told_top();
        slide.uploaded(first);

        // No GTK iteration between the hover, down, scroll and up. GTK taking the release does not mean
        // that WebKit has delivered either event to the page.
        let now = Instant::now();
        slide.button_sent(true, now);
        slide.follow(5600., 1000., 100_000.);
        assert_eq!(slide.script(true), None);
        slide.button_sent(false, now);
        slide.follow(6200., 1000., 110_000.);
        assert_eq!(slide.script(false), None, "both events are still queued");
        // A second click before WebKit catches up needs reports of its own.
        slide.button_sent(true, now);
        slide.button_sent(false, now);
        slide.button_reported(true);
        slide.button_reported(false);
        assert_eq!(slide.script(false), None, "only the first click reached the page");
        slide.button_reported(true);
        assert_eq!(slide.script(false), None, "mousedown alone releases only the keys");
        assert_eq!(slide.told_top(), first);
        slide.button_reported(false);
        assert!(slide.ready(false), "mouseup wakes placement without waiting for damage");
        let script = slide.script(false).expect("only the latest request goes");
        assert!(script.contains(&format!("'-{}px'", slide.top)) && script.contains("'110000px'"));
        assert_eq!((slide.told_top(), slide.painted_top()), (slide.top, first));
        assert_eq!(slide.script(false), None);
    }

    #[test]
    fn a_held_button_delays_a_slide_but_a_lost_release_cannot_wedge_it() {
        let mut slide = at(0.);
        slide.script(false).unwrap();
        let now = Instant::now();
        slide.button_sent(true, now - PRESS_REPORT_TIMEOUT);
        slide.follow(1000., 1000., 100_000.);
        assert!(slide.script(true).is_some(), "a missing report and release time out");

        slide.follow(4000., 1000., 100_000.);
        slide.button_sent(false, now);
        slide.button_reported(true);
        assert_eq!(slide.script(false), None, "a late release gets its own wait");
        slide.button_reported(false);
        assert!(slide.script(false).is_some(), "an expired report is no longer owed");

        slide.button_sent(true, now);
        slide.button_reported(true);
        slide.follow(8000., 1000., 100_000.);
        assert_eq!(slide.script(true), None, "still held after mousedown");
    }

    #[test]
    fn repeated_unmarked_frames_retry_once_and_keep_the_input_origin() {
        let mut slide = at(7000.);
        slide.script(false).unwrap();
        for retry in [true, false, false] {
            assert_eq!(slide.painted([u32::MAX; 2]), None);
            assert_eq!(slide.told_top(), slide.top);
            assert_eq!(slide.script(false).is_some(), retry);
        }
        slide.loaded();
        assert!(slide.script(false).is_some(), "the host page replaced the initial document");
        assert_eq!(slide.script(false), None);
    }
}
