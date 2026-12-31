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

use super::screen::POOL;
use std::collections::VecDeque;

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

    /// The first slot that isn't settled.
    pub fn next(&self) -> u64 {
        self.next.unwrap_or(0)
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

/// Whether Windows may hand over every frame it has, or one for each slot.
///
/// It copies each of them on the graphics card, and that costs a game which needs the whole card about a third of a
/// millisecond a time (at 3440x1440). A game at 240 fps has four for every one that a clip at 60 can show. So while a
/// game has plenty, Windows gets room for one when a slot's time begins, and then none until the next slot's. Slots
/// that get nothing new show there isn't plenty after all: then it's every frame again, for a while.
pub struct Gate {
    fps: f64,
    /// One for each slot: the slots still waiting for theirs, and the next one to ask for. None: every frame.
    one: Option<(VecDeque<u64>, u64)>,
    /// The slot that began with.
    since: u64,
    /// How many slots got nothing new, in the second that began with the first number.
    dull: (u64, u32),
    /// The slot since which it's been waiting for Windows to run out of room, which is how that begins.
    filling: Option<u64>,
    /// Every frame: how many have come that showed something new, in how many slots.
    frames: u32,
    slots: u32,
    /// One for each slot didn't work: not again before this slot, and how many slots to wait the next time.
    not_before: u64,
    pause: u64,
}

/// How many slots may wait for their frame at a time. On a busy card a frame takes longer than a slot lasts to get here.
const WAITING: usize = 3;
/// How many slots it may take until Windows has run out of room. With plenty of frames it's two.
const FILLING: u64 = 6;

impl Gate {
    pub fn new(fps: u32) -> Gate {
        Gate { fps: fps as f64, one: None, since: 0, dull: (0, 0), filling: None, frames: 0, slots: 0, not_before: 0, pause: fps as u64 }
    }

    pub fn one_each(&self) -> bool {
        self.one.is_some()
    }

    /// A frame arrived. The slot it was asked for, if it's one for each.
    pub fn frame(&mut self) -> Option<u64> {
        self.one.as_mut().and_then(|(waiting, _)| waiting.pop_front())
    }

    /// A frame showed something that the one before it didn't. Only those count: a frame that comes twice is one, and a game
    /// at the clip's own rate would look as if it had twice what it needs.
    pub fn new_frame(&mut self) {
        self.frames += 1;
    }

    /// A slot was settled.
    pub fn settled(&mut self) {
        self.slots += 1;
    }

    /// How many of the `held` frames Windows can have the room of back, the oldest first. It's `t` seconds in, `next` is the
    /// first slot that isn't settled, and Windows has room for `POOL` frames in all.
    pub fn give_back(&mut self, held: usize, t: f64, next: u64) -> usize {
        if let Some((waiting, ask)) = &mut self.one {
            if t < (*ask as f64 - 0.5) / self.fps {
                return 0;
            }
            if waiting.len() < WAITING {
                waiting.push_back(*ask);
                *ask += 1;
                return 1;
            }
            self.every_frame(next);
        } else if self.plenty(next) {
            // None, until it has no room left. From then on it's one for each slot.
            if held >= POOL {
                let ask = next.max((t * self.fps + 0.5).max(0.0) as u64 + 1);
                (self.one, self.since, self.dull, self.filling) = (Some((VecDeque::new(), ask)), ask, (ask, 0), None);
                return 0;
            }
            if next < *self.filling.get_or_insert(next) + FILLING {
                return 0;
            }
            self.every_frame(next);
        }
        // All but the latest, which the next slot may need.
        held.saturating_sub(1)
    }

    /// When `give_back` has to be asked again at the latest.
    pub fn opens(&self) -> Option<f64> {
        self.one.as_ref().map(|(_, ask)| (*ask as f64 - 0.5) / self.fps)
    }

    /// Whether there have been plenty of frames for half a second.
    fn plenty(&mut self, next: u64) -> bool {
        if (self.slots as f64) < self.fps / 2.0 {
            return false;
        }
        let plenty = self.frames * 2 >= self.slots * 3 && next >= self.not_before;
        if !plenty {
            self.start_over();
        }
        plenty
    }

    /// Every frame, and count again from here. For when Windows has new textures too, all of them free: what it was asked for
    /// with the old ones no longer counts.
    pub fn start_over(&mut self) {
        (self.one, self.filling, self.frames, self.slots) = (None, None, 0, 0);
    }

    /// A slot got nothing new. In the first half second that settles it. Later on it happens now and then, and only more
    /// than one in fifty is too many.
    pub fn nothing_new(&mut self) {
        let Some(next) = self.one.as_ref().map(|(_, next)| *next) else { return };
        if (next - self.dull.0) as f64 > self.fps {
            self.dull = (next, 0);
        }
        self.dull.1 += 1;
        if ((next - self.since) as f64) < self.fps / 2.0 || self.dull.1 as f64 > self.fps / 50.0 {
            self.every_frame(next);
        }
    }

    /// One for each slot isn't enough now. The more often that happens, the longer until it's tried again.
    fn every_frame(&mut self, next: u64) {
        let second = self.fps as u64;
        if self.one_each() && next > self.since + second * 5 {
            self.pause = second;
        }
        self.not_before = next + self.pause;
        self.pause = (self.pause * 2).min(second * 60);
        self.start_over();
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

    /// The camera's loop (mod.rs) with a game that has a new frame `game(t)` times a second (0: it stands still), each of
    /// which Windows hands over `times` times, `delay` s after the game had it. Windows has room for `room` frames; the
    /// newest one there was no room for comes as soon as there is. Returns, for each second, how many frames Windows copied,
    /// how many slots showed nothing new, and how many frames behind the game the clip was at the end.
    fn play_in(room: usize, fps: u32, secs: u32, times: u32, delay: f64, game: impl Fn(f64) -> f64) -> Vec<(u32, u32, u32)> {
        let (mut gate, mut pacer) = (Gate::new(fps), Pacer::new(fps));
        let (mut held, mut due, mut handed) = (Vec::new(), 0.0, 0u32);
        let (mut coming, mut waits): (VecDeque<(f64, u32)>, _) = (VecDeque::new(), None);
        let (mut shown, mut seen) = (u32::MAX, vec![(0, 0, 0); secs as usize]);
        let mut last = None;
        for tick in 0..secs as u64 * 10_000 {
            let t = tick as f64 / 10_000.0;
            let mut slots = Vec::new();
            held.drain(..gate.give_back(held.len(), t, pacer.next()));
            if game(t) == 0.0 {
                due = t;
            } else if t >= due {
                due += 1.0 / game(t) / times as f64;
                waits = Some(handed / times);
                handed += 1;
            }
            if held.len() + coming.len() < room {
                if let Some(what) = waits.take() {
                    coming.push_back((t, what));
                    seen[t as usize].0 += 1;
                }
            }
            while coming.front().is_some_and(|c| c.0 + delay <= t) {
                let (at, what) = coming.pop_front().unwrap();
                let at = gate.frame().map_or(at, |slot| slot as f64 / fps as f64);
                if last.replace(what) != Some(what) {
                    gate.new_frame();
                }
                pacer.arrived(at, |_, fill| slots.push(fill));
                for fill in slots.drain(..) {
                    gate.settled();
                    let left = held.last().copied().unwrap_or(what);
                    let now = if fill == Fill::New && (gate.one_each() || left == shown) { what } else { left };
                    if now == shown {
                        seen[t as usize].1 += 1;
                        gate.nothing_new();
                    }
                    shown = now;
                }
                held.push(what);
            }
            pacer.tick(t, |_, fill| slots.push(fill));
            for _ in slots {
                gate.settled();
                let latest = *held.last().expect("a frame to show");
                seen[t as usize].1 += (latest == shown) as u32;
                shown = latest;
            }
            held.drain(..gate.give_back(held.len(), t, pacer.next()));
            seen[t as usize].2 = ((handed.max(1) - 1) / times).wrapping_sub(shown);
        }
        seen
    }

    fn play(fps: u32, secs: u32, times: u32, delay: f64, game: impl Fn(f64) -> f64) -> Vec<(u32, u32, u32)> {
        play_in(POOL, fps, secs, times, delay, game)
    }

    #[test]
    fn a_fast_game_has_only_the_frames_copied_that_the_clip_can_show() {
        for (fps, game) in [(60, 144.0), (60, 240.0), (120, 240.0), (120, 400.0), (30, 100.0)] {
            // They get here right away, or three frames later: as far as a game gets ahead of a card that's fully busy.
            for delay in [0.001, 3.0 / game] {
                let seen = play(fps, 10, 1, delay, |_| game);
                for (copied, dull, _) in &seen[2..] {
                    assert!(*copied <= fps + 1 && *dull == 0, "{game} fps, clip {fps}, {delay} s late: {seen:?}");
                }
            }
        }
    }

    /// One whose frames come twice doesn't have more of them for that: at the clip's own rate it has none to spare.
    #[test]
    fn a_game_without_frames_to_spare_has_them_all_copied() {
        for (fps, game, times) in [(60, 60.0, 1), (60, 75.0, 1), (120, 144.0, 1), (60, 40.0, 1), (120, 99.0, 2), (60, 58.0, 2), (60, 45.0, 2), (60, 60.0, 2), (120, 120.0, 2), (60, 62.0, 2), (60, 75.0, 2)] {
            for delay in [0.001, 0.004, 0.009] {
                let seen = play(fps, 60, times, delay, |_| game);
                let (copied, dull) = seen.iter().fold((0, 0), |a, s| (a.0 + s.0, a.1 + s.1));
                let needless = dull as f64 - (fps as f64 - game).max(0.0) * 60.0;
                assert!(copied as f64 > game * times as f64 * 60.0 * 0.99, "{game} fps, clip {fps}: {copied} copied, {seen:?}");
                assert!(needless < fps as f64 * 60.0 * 0.001, "{game} fps, clip {fps}: {needless} for nothing, {seen:?}");
            }
        }
    }

    /// A game that slows down gets every frame copied again right away, and one that's fast again only what's needed.
    #[test]
    fn it_follows_a_game_that_slows_down_and_speeds_up() {
        let seen = play(60, 20, 1, 0.002, |t| if (5.0..10.0).contains(&t) { 45.0 } else { 240.0 });
        assert!(seen[1..5].iter().all(|s| s.0 <= 61), "{seen:?}");
        assert!(seen[6..10].iter().all(|s| (44..=46).contains(&s.0)), "all of a slow game's frames: {seen:?}");
        assert!(seen[13..].iter().all(|s| s.0 <= 61 && s.1 == 0), "{seen:?}");
    }

    /// Whatever goes on, Windows never ends up without room for good: that would freeze the clip.
    #[test]
    fn windows_always_gets_room_again() {
        let mut dice = 7u64;
        for _ in 0..300 {
            let mut roll = |n: u64| {
                dice = dice.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (dice >> 33) % n
            };
            let (fps, times, delay) = ([30, 60, 120, 144][roll(4) as usize], 1 + roll(2) as u32, roll(20) as f64 / 1000.0);
            let speeds: Vec<f64> = (0..12).map(|_| 20.0 + roll(300) as f64).collect();
            let seen = play(fps, 12, times, delay, |t| speeds[t as usize % 12]);
            for (second, (copied, ..)) in seen.iter().enumerate() {
                let least = (speeds[second].min(fps as f64) * 0.5) as u32;
                assert!(*copied >= least, "second {second}: {copied} frames of {:.0}, clip {fps}, {times}x, {delay} s: {seen:?}", speeds[second]);
            }
        }
    }

    /// What a game showed last before it stopped, when it starts to load for example, is what the clip shows then.
    #[test]
    fn a_game_that_stops_leaves_its_last_frame_in_the_clip() {
        for (fps, game) in [(60, 240.0), (60, 230.0), (120, 330.0), (30, 144.0), (60, 60.0), (60, 75.0)] {
            for (times, delay) in [(1, 0.001), (1, 0.009), (2, 0.004)] {
                let seen = play(fps, 9, times, delay, |t| if (5.0..7.5).contains(&t) { 0.0 } else { game });
                assert_eq!(seen[6].2, 0, "{game} fps, clip {fps}, {times}x, {delay} s: {seen:?}");
                assert!(seen[8].0 as f64 >= game.min(fps as f64) - 2.0, "and it goes on: {seen:?}");
            }
        }
    }

    /// If Windows kept one of its textures to itself, it would never run out of room with all of them held here. Then it
    /// has to be every frame, and the clip mustn't stand still for more than a moment while that's found out.
    #[test]
    fn it_gives_up_when_windows_doesnt_run_out_of_room() {
        let seen = play_in(POOL - 1, 60, 300, 1, 0.002, |_| 240.0);
        let dull: u32 = seen.iter().map(|s| s.1).sum();
        assert!(seen.iter().all(|s| s.0 > 60 && s.1 <= 10) && dull < 100, "{dull} for nothing: {seen:?}");
    }

    /// With new textures, none of which it has had, Windows needs no asking.
    #[test]
    fn a_new_size_starts_it_over() {
        let mut gate = Gate::new(60);
        for slot in 0..200 {
            (0..4).for_each(|_| _ = (gate.frame(), gate.new_frame()));
            gate.settled();
            gate.give_back(POOL, slot as f64 / 60.0, slot);
        }
        assert!(gate.one_each());
        gate.start_over();
        assert_eq!((gate.frame(), gate.opens(), gate.give_back(POOL, 4.0, 240)), (None, None, POOL - 1));
    }

    /// When it keeps turning out not to be enough, it's tried less and less often.
    #[test]
    fn nothing_new_too_often_means_every_frame_for_longer_and_longer() {
        let (mut gate, mut tries) = (Gate::new(60), Vec::new());
        for slot in 0..60 * 600u64 {
            (0..4).for_each(|_| _ = (gate.frame(), gate.new_frame()));
            gate.settled();
            gate.give_back(POOL, slot as f64 / 60.0, slot);
            if gate.one_each() {
                tries.push(slot / 60);
                gate.nothing_new();
                assert!(!gate.one_each());
            }
        }
        let waits: Vec<u64> = tries.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(waits.windows(2).all(|w| w[1] + 1 >= w[0]) && *waits.last().unwrap() >= 60 && tries.len() < 20, "{tries:?}");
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
