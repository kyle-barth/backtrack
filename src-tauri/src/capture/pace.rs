//! Which screen frame goes in which of the clip's slots.
//!
//! The screen changes when it likes; a clip has a frame every 1/fps s. Each slot takes the first frame that belongs to
//! it (its time is nearest to that slot). A slot nothing came for takes a frame that was left over from the slot
//! before, which is how a game running at the clip's own rate, but not in step with it, keeps every frame. Only when
//! there's nothing new at all is the last frame repeated.

/// What a slot shows.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Fill {
    /// The frame that just arrived.
    New,
    /// The frame that was kept back.
    Kept,
    /// The last one again.
    Repeat,
}

/// How long a slot nothing came for waits, in case its frame is only late: Windows hands frames over a little after
/// they were on screen, and more so while a game keeps the GPU busy.
const LATE_SECS: f64 = 0.08;

pub struct Pacer {
    fps: f64,
    next: Option<u64>,
    kept: bool,
}

impl Pacer {
    pub fn new(fps: u32) -> Pacer {
        Pacer { fps: fps as f64, next: None, kept: false }
    }

    /// The slot a frame from `t` seconds into the recording belongs to.
    fn slot(&self, t: f64) -> u64 {
        (t * self.fps).round().max(0.0) as u64
    }

    /// A frame from `t` seconds in arrived. Calls `emit` for each slot that's settled now, in order. True: keep this
    /// frame back (dropping any kept before it), the next slot may need it.
    pub fn arrived(&mut self, t: f64, mut emit: impl FnMut(u64, Fill)) -> bool {
        let slot = self.slot(t);
        let next = *self.next.get_or_insert(slot);
        if slot < next {
            self.kept = true;
            return true;
        }
        for s in next..slot {
            emit(s, self.fill());
        }
        emit(slot, Fill::New);
        self.next = Some(slot + 1);
        self.kept = false;
        false
    }

    /// It's `t` seconds in: settle the slots whose frame isn't coming any more.
    pub fn tick(&mut self, t: f64, mut emit: impl FnMut(u64, Fill)) {
        let Some(mut next) = self.next else { return };
        while (next as f64 + 0.5) / self.fps + LATE_SECS < t {
            emit(next, self.fill());
            next += 1;
        }
        self.next = Some(next);
    }

    fn fill(&mut self) -> Fill {
        if std::mem::take(&mut self.kept) { Fill::Kept } else { Fill::Repeat }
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

    /// Feed frames from the times given and list what each slot got.
    fn run(fps: u32, times: impl IntoIterator<Item = f64>) -> Vec<(u64, Fill)> {
        let mut p = Pacer::new(fps);
        let mut out = Vec::new();
        for t in times {
            p.tick(t, |s, f| out.push((s, f)));
            p.arrived(t, |s, f| out.push((s, f)));
        }
        assert!(out.windows(2).all(|w| w[1].0 == w[0].0 + 1), "every slot once, in order: {out:?}");
        out
    }

    fn repeats(slots: &[(u64, Fill)]) -> usize {
        slots.iter().filter(|s| s.1 == Fill::Repeat).count()
    }

    /// Frames at the clip's own rate that land right on the edge between two slots, some a little early and some a
    /// little late, all make it into the clip.
    #[test]
    fn frames_on_the_edge_of_a_slot_arent_lost() {
        let jitter = [0.003, -0.003, 0.002, -0.004, 0.004, -0.001];
        let got = run(60, (0..600).map(|i| 1.0 + (i as f64 + 0.5) / 60.0 + jitter[i % 6]));
        assert_eq!(repeats(&got), 0, "{got:?}");
    }

    #[test]
    fn a_faster_game_gives_every_slot_a_new_frame() {
        for hz in [75.0, 100.0, 144.0, 240.0] {
            let got = run(60, (0..1000).map(|i| i as f64 / hz));
            assert_eq!(repeats(&got), 0, "{hz} Hz");
            assert!(got.iter().filter(|s| s.1 == Fill::Kept).count() == 0, "{hz} Hz needs none kept back");
        }
    }

    #[test]
    fn a_slower_game_repeats_only_what_it_has_to() {
        let got = run(60, (0..300).map(|i| i as f64 / 30.0));
        assert_eq!(got.len() - repeats(&got), 300);
    }

    /// Nothing arrives while the screen is still: the slots fill up with repeats, but not before a late frame has had
    /// its chance.
    #[test]
    fn a_still_screen_repeats_and_a_late_frame_is_waited_for() {
        let mut p = Pacer::new(60);
        let mut out = Vec::new();
        p.arrived(1.0, |s, f| out.push((s, f)));
        p.tick(1.05, |s, f| out.push((s, f)));
        assert_eq!(out, [(60, Fill::New)], "50 ms later it's still waiting");
        p.tick(2.0, |s, f| out.push((s, f)));
        assert!(out.len() > 50 && repeats(&out) == out.len() - 1);
        assert!(p.behind(2.0) > 0.0 && p.behind(2.0) < 0.12);
    }
}
