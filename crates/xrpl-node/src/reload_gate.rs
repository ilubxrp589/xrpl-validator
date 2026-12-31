//! When the ledger copy in memory may be loaded again ([`ReloadGate`]).
//!
//! While the copy is out, every ledger is written from the network's bytes and goes unsigned, so a wait costs
//! about 15 ledgers a minute. On 2026-12-29 one Batch wallet broke the copy twice within minutes, and the fixed
//! 10-minute wait after the first reload cost most of that night's 299 unsigned ledgers.
//!
//! The wait is there for a reason: in August 2026 a reload made the node fall behind, falling behind broke the
//! copy again, and it reloaded forever. So quick reloads are capped, not free.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The wait once the quick reloads are used up, and after a reload skipped for lack of memory.
pub const COOLDOWN: Duration = Duration::from_secs(600);
/// This many reloads inside [`WINDOW`] may start with no wait.
pub const QUICK_RELOADS: usize = 3;
/// How far back a reload counts against [`QUICK_RELOADS`].
pub const WINDOW: Duration = Duration::from_secs(30 * 60);
/// Further behind the network than this, a reload has to wait: the next ledger would land past the copy.
pub const MAX_LAG: u32 = 2;

/// Decides whether the copy may be loaded now. It keeps no clock: every call is given the time.
#[derive(Debug, Default)]
pub struct ReloadGate {
    /// When the latest reloads started, at most [`QUICK_RELOADS`] of them, the oldest first.
    starts: VecDeque<Instant>,
    /// When the latest reload started or finished.
    last: Option<Instant>,
    /// When a reload was last skipped for lack of memory.
    skipped: Option<Instant>,
}

impl ReloadGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// May a reload start at `now`, `lag` ledgers behind the network?
    pub fn may_reload(&self, now: Instant, lag: u32) -> bool {
        let cooled = |since: Option<Instant>| since.is_none_or(|t| now.duration_since(t) > COOLDOWN);
        let recent = self.starts.iter().filter(|t| now.duration_since(**t) < WINDOW).count();
        lag <= MAX_LAG && cooled(self.skipped) && (recent < QUICK_RELOADS || cooled(self.last))
    }

    /// A reload started.
    pub fn started(&mut self, now: Instant) {
        if self.starts.len() == QUICK_RELOADS {
            self.starts.pop_front();
        }
        self.starts.push_back(now);
        self.last = Some(now);
    }

    /// The reload that started last is in place. A wait counts from here.
    pub fn finished(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// A reload was due and there was too little free memory for it.
    pub fn skipped_low_memory(&mut self, now: Instant) {
        self.skipped = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);
    /// About what a reload takes on the live validator.
    const LOAD: Duration = Duration::from_secs(180);

    /// `n` reloads one after the other from `t`, each in place [`LOAD`] later; returns when the last one was.
    fn reloads(gate: &mut ReloadGate, mut t: Instant, n: usize) -> Instant {
        for i in 0..n {
            assert!(gate.may_reload(t, 0), "reload {} of {n}", i + 1);
            gate.started(t);
            t += LOAD;
            gate.finished(t);
            t += SEC;
        }
        t - SEC
    }

    #[test]
    fn first_reload_is_allowed() {
        assert!(ReloadGate::new().may_reload(Instant::now(), 0));
    }

    #[test]
    fn a_second_reload_right_after_is_allowed() {
        let mut gate = ReloadGate::new();
        let done = reloads(&mut gate, Instant::now(), 1);
        assert!(gate.may_reload(done + SEC, 0));
    }

    #[test]
    fn the_fourth_within_30_minutes_waits_600_s() {
        let mut gate = ReloadGate::new();
        let done = reloads(&mut gate, Instant::now(), 3);
        assert!(!gate.may_reload(done + SEC, 0), "three quick ones are used up");
        assert!(!gate.may_reload(done + COOLDOWN, 0), "the wait counts from the end of the last one");
        assert!(gate.may_reload(done + COOLDOWN + SEC, 0), "then one more, though three are still inside the window");
    }

    /// The August loop: every reload breaks again as soon as it is in place, for six hours. The old rule allowed 36
    /// quick failures or 28 full loads in that time; the quick ones may not add up to more than a few.
    #[test]
    fn a_loop_of_failing_reloads_stays_rare() {
        for load in [SEC, LOAD] {
            let (mut gate, begin) = (ReloadGate::new(), Instant::now());
            let (mut t, mut starts) = (begin, Vec::new());
            while t < begin + WINDOW * 12 {
                if gate.may_reload(t, 0) {
                    gate.started(t);
                    starts.push(t);
                    t += load;
                    gate.finished(t);
                } else {
                    t += SEC;
                }
            }
            assert!((36..=38).contains(&starts.len()), "{} in six hours", starts.len());
            for s in &starts {
                let near = starts.iter().filter(|x| (*s..*s + WINDOW).contains(*x)).count();
                assert!(near <= 5, "{near} in half an hour");
            }
        }
    }

    #[test]
    fn quick_reloads_are_back_after_a_quiet_half_hour() {
        let mut gate = ReloadGate::new();
        let done = reloads(&mut gate, Instant::now(), 3);
        reloads(&mut gate, done + WINDOW + SEC, 3);
    }

    /// A build that dies never reports that it finished; it still counts.
    #[test]
    fn reloads_that_never_finish_count_too() {
        let mut gate = ReloadGate::new();
        let t = Instant::now();
        for i in 0..3 {
            assert!(gate.may_reload(t + SEC * i, 0));
            gate.started(t + SEC * i);
        }
        assert!(!gate.may_reload(t + SEC * 3, 0));
        assert!(gate.may_reload(t + SEC * 3 + COOLDOWN, 0));
    }

    #[test]
    fn never_while_more_than_2_ledgers_behind() {
        let gate = ReloadGate::new();
        let now = Instant::now();
        assert!(gate.may_reload(now, 2));
        assert!(!gate.may_reload(now, 3));
    }

    #[test]
    fn after_a_low_memory_skip_it_waits_600_s() {
        let mut gate = ReloadGate::new();
        let t = Instant::now();
        gate.skipped_low_memory(t);
        assert!(!gate.may_reload(t + SEC, 0), "not at every ledger");
        assert!(!gate.may_reload(t + COOLDOWN, 0));
        assert!(gate.may_reload(t + COOLDOWN + SEC, 0));
        // Nothing was loaded, so none of the quick ones is used.
        reloads(&mut gate, t + COOLDOWN + SEC, 3);
    }
}
