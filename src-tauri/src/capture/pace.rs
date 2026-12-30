//! Which screen frame goes in which of the clip's slots.
//!
//! The screen changes when it likes; a clip has a frame every 1/fps s. Each slot takes the first frame that belongs to
//! it (its time is nearest to that slot), unless the one that came before that shows something the clip hasn't had yet:
//! then that goes first, and the new one is next. That's how a game running at about the clip's own rate, but not in
//! step with it, keeps every frame. Only when there's nothing new at all is the last frame shown again.
//!
//! Whether a frame shows anything new can't be told from its time. Windows hands over most games' frames twice: once
//! when the screen first shows it, and once more when the game has made the next one. (Not when the game lets its frames
//! tear.) Counted as frames, the copies took the place of real ones: a clip at 120 fps of a game at 110 repeated one
//! frame in eight for nothing. So the graphics card looks what's in them (convert.rs).

/// What a slot shows.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Fill {
    /// The frame that just arrived, or the one that came before it if that has anything the clip hasn't.
    New,
    /// The frame that came last, again if need be.
    Latest,
}

/// How long a slot nothing came for waits, in case its frame is only late: Windows hands frames over a little after
/// they were on screen, and more so while a game keeps the GPU busy.
const LATE_SECS: f64 = 0.08;

/// The two frames of a pair come within this many seconds: often the frame before once more, and then the new one. On an
/// RTX 3080 at 3440x1440 it's up to 0.6 ms. This leaves room for a slower card or a larger screen, where the copying
/// takes longer.
pub const PAIR: f64 = 0.0015;

pub struct Pacer {
    fps: f64,
    next: Option<u64>,
}

impl Pacer {
    pub fn new(fps: u32) -> Pacer {
        Pacer { fps: fps as f64, next: None }
    }

    /// The slot a frame from `t` seconds into the recording belongs to.
    fn slot(&self, t: f64) -> u64 {
        (t * self.fps).round().max(0.0) as u64
    }

    /// Whether a frame from `t` can go: another came right after it, from `then`, for the same slot. The first of such a pair
    /// shows the same as the second, or as the one before the pair.
    pub fn first_of_a_pair(&self, t: f64, then: f64) -> bool {
        then - t < PAIR && self.slot(then) == self.slot(t)
    }

    /// A frame from `t` seconds in arrived. Calls `emit` for each slot that's settled now, in order. Then keep this frame
    /// until another comes: the next slot may need it.
    pub fn arrived(&mut self, t: f64, mut emit: impl FnMut(u64, Fill)) {
        let slot = self.slot(t);
        let next = *self.next.get_or_insert(slot);
        for s in next..slot {
            emit(s, Fill::Latest);
        }
        if slot >= next {
            emit(slot, Fill::New);
            self.next = Some(slot + 1);
        }
    }

    /// It's `t` seconds in: settle the slots whose frame isn't coming any more.
    pub fn tick(&mut self, t: f64, mut emit: impl FnMut(u64, Fill)) {
        let Some(mut next) = self.next else { return };
        while (next as f64 + 0.5) / self.fps + LATE_SECS < t {
            emit(next, Fill::Latest);
            next += 1;
        }
        self.next = Some(next);
    }

    /// How far (seconds) the next slot is behind `t`; negative while it's still to come.
    pub fn behind(&self, t: f64) -> f64 {
        self.next.map_or(0.0, |n| t - n as f64 / self.fps)
    }

    /// Whether `slot` is only being settled now, `t` seconds in, because something held the recording up: then there's
    /// no time left to wait for anything.
    pub fn late(&self, slot: u64, t: f64) -> bool {
        t - slot as f64 / self.fps > LATE_SECS + 2.0 / self.fps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_only_late_when_something_held_it_up() {
        for fps in [30, 60, 120, 144] {
            let mut p = Pacer::new(fps);
            p.arrived(0.0, |_, _| ());
            // A still screen, looked at once a slot: as late as slots get settled when all is well.
            for i in 1..500 {
                let t = i as f64 / fps as f64;
                let mut settled = Vec::new();
                p.tick(t, |slot, _| settled.push(slot));
                assert!(!settled.iter().any(|s| p.late(*s, t)), "{fps} fps, {t} s: {settled:?}");
            }
            assert!(p.late(490, 500.0 / fps as f64 + 0.1));
        }
    }

    /// What the clip shows in each slot, for frames given as the time they come and what's in them. As the camera does it
    /// (mod.rs), with the graphics card's part played by comparing.
    fn clip(fps: u32, frames: impl IntoIterator<Item = (f64, u32)>) -> Vec<u32> {
        let mut p = Pacer::new(fps);
        let mut slots: Vec<(u64, u32)> = Vec::new();
        let mut before = None;
        let mut frames = frames.into_iter().peekable();
        while let Some((t, what)) = frames.next() {
            if frames.peek().is_some_and(|next| p.first_of_a_pair(t, next.0)) {
                continue;
            }
            let mut show = |slot, fill, new: u32| {
                let last = slots.last().map(|s| s.1);
                let what = match fill {
                    Fill::New => before.filter(|b| last.is_some_and(|l| l != *b)).unwrap_or(new),
                    Fill::Latest => before.unwrap(),
                };
                slots.push((slot, what));
            };
            p.tick(t, |slot, fill| show(slot, fill, u32::MAX));
            p.arrived(t, |slot, fill| show(slot, fill, what));
            before = Some(what);
        }
        assert!(slots.windows(2).all(|w| w[1].0 == w[0].0 + 1), "every slot once, in order: {slots:?}");
        assert!(slots.windows(2).all(|w| w[1].1 >= w[0].1), "never back: {slots:?}");
        slots.into_iter().map(|s| s.1).collect()
    }

    fn repeats(clip: &[u32]) -> usize {
        clip.windows(2).filter(|w| w[0] == w[1]).count()
    }

    /// A game's frames the way Windows hands them over on a screen of `hz`, unless the game lets them tear: each one when
    /// the screen first shows it, and once more: when the game has made the next one, or `pair` s before the next is shown.
    fn twice(game: f64, hz: f64, secs: f64, pair: Option<f64>) -> Vec<(f64, u32)> {
        let shown = |i: u32| ((1.0 + i as f64 / game) * hz).floor() / hz + 1.0 / hz;
        let mut frames: Vec<(f64, u32)> = Vec::new();
        for i in 0..(game * secs) as u32 {
            // Only the newest of those made since the screen's last refresh is ever shown.
            if shown(i + 1) > shown(i) {
                frames.push((shown(i) + 0.0004, i));
                let again = pair.map_or(1.0 + (i + 1) as f64 / game, |p| shown(i + 1) + 0.0004 - p);
                frames.push((again.max(shown(i) + 0.0005), i));
            }
        }
        frames.sort_by(|a, b| a.0.total_cmp(&b.0));
        frames
    }

    /// Frames at the clip's own rate that land right on the edge between two slots, some a little early and some a
    /// little late, all make it into the clip.
    #[test]
    fn frames_on_the_edge_of_a_slot_arent_lost() {
        let jitter = [0.003, -0.003, 0.002, -0.004, 0.004, -0.001];
        let got = clip(60, (0..600).map(|i| (1.0 + (i as f64 + 0.5) / 60.0 + jitter[i as usize % 6], i)));
        assert_eq!(repeats(&got), 0, "{got:?}");
    }

    #[test]
    fn a_faster_game_gives_every_slot_a_new_frame() {
        for hz in [75.0, 100.0, 144.0, 240.0] {
            assert_eq!(repeats(&clip(60, (0..1000).map(|i| (i as f64 / hz, i)))), 0, "{hz} Hz");
        }
    }

    #[test]
    fn a_slower_game_repeats_only_what_it_has_to() {
        let got = clip(60, (0..300).map(|i| (i as f64 / 30.0, i)));
        assert_eq!(got.len() - repeats(&got), 300);
    }

    /// Each frame comes twice, and still the clip shows all it has room for: the copies never take the place of a frame
    /// that hasn't been shown.
    #[test]
    fn frames_that_come_twice_dont_push_others_out() {
        for (game, fps) in [(100.0, 120), (110.0, 120), (72.0, 120), (72.0, 60), (65.0, 60), (58.0, 60), (90.0, 60), (144.0, 120), (45.0, 60)] {
            for pair in [None, Some(0.0001), Some(0.0004), Some(0.0012)] {
                let got = clip(fps, twice(game, 144.0, 20.0, pair));
                let needless = repeats(&got) as f64 / got.len() as f64 - (1.0 - game / fps as f64).max(0.0);
                assert!(needless < 0.012, "a game at {game}, a clip at {fps}, {pair:?}: {:.1}% needless repeats", needless * 100.0);
            }
        }
    }

    /// From a recording of a game at 110 fps on a screen at 144 Hz: the frame before comes once more, and right after it the
    /// new one. The slot is for that.
    #[test]
    fn a_slot_takes_the_new_frame_that_comes_right_after_the_old_one() {
        let got = clip(120, [
            (1.7097, 285), (1.7165, 285), (1.7234, 285), (1.7238, 286), (1.7303, 286), (1.7305, 287), (1.7373, 287), (1.7374, 288),
            (1.7444, 288), (1.7446, 289), (1.7527, 289),
        ]);
        assert_eq!(got, [285, 285, 286, 287, 288, 289]);
    }

    /// Nothing arrives while the screen is still: the slots show the last frame again, but not before a late one has had
    /// its chance.
    #[test]
    fn a_still_screen_repeats_and_a_late_frame_is_waited_for() {
        let mut p = Pacer::new(60);
        let mut out = Vec::new();
        p.arrived(1.0, |s, f| out.push((s, f)));
        p.tick(1.05, |s, f| out.push((s, f)));
        assert_eq!(out, [(60, Fill::New)], "50 ms later it's still waiting");
        p.tick(2.0, |s, f| out.push((s, f)));
        assert!(out.len() > 50 && out[1..].iter().all(|s| s.1 == Fill::Latest));
        assert!(p.behind(2.0) > 0.0 && p.behind(2.0) < 0.12);
    }
}
