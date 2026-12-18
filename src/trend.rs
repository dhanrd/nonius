//! A long slowdown eventually looks normal to the spike detector because
//! its baseline moves with the traffic. To estimate how long a slowdown
//! lasts, we hold the reference fixed until the path recovers.
//!
//! We track the total delay because it doesn't depend on the clocks
//! agreeing about the time. The direction is a guess made at the start.
use crate::detector::{diff_ms, median, Exchange, Reading};
use std::collections::VecDeque;

const PERIOD: u64 = 200_000_000;
const WINDOW: usize = 50;
const RECENT: usize = 6;
const WARMUP: usize = 25;

#[derive(Clone, Copy)]
struct Sample {
    at: u64,
    net: f64,
    legs: [f64; 2],
}

pub struct Event {
    pub leg: &'static str,
    pub duration_ms: u64,
    pub peak: f64,
    pub recovered: bool,
}

struct Active {
    leg: &'static str,
    baseline: f64,
    start: u64,
    last: u64,
    peak: f64,
    low: VecDeque<(u64, bool)>,
}

pub struct Tracker {
    floor: f64,
    baseline: VecDeque<f64>,
    recent: VecDeque<Sample>,
    score: f64,
    active: Option<Active>,
    last_valid: Option<u64>,
    missed: u8,
}

impl Tracker {
    pub fn new(floor: u32) -> Self {
        Self {
            floor: floor.into(),
            baseline: VecDeque::new(),
            recent: VecDeque::new(),
            score: 0.,
            active: None,
            last_valid: None,
            missed: 0,
        }
    }

    pub fn active_leg(&self) -> Option<&'static str> {
        self.active.as_ref().map(|a| a.leg)
    }

    pub fn label(&self) -> &'static str {
        match &self.active {
            Some(active) => active.leg,
            None if self.baseline.len() < WARMUP => "warming",
            None => "none",
        }
    }

    pub fn interrupt(&mut self) -> Option<Event> {
        self.baseline.clear();
        self.recent.clear();
        self.last_valid = None;
        self.missed = 0;
        self.score = 0.;
        let event = self.active.take()?;
        Some(event.close(event.last + PERIOD, false))
    }

    pub fn observe(&mut self, at: u64, x: Option<Exchange>, reading: Reading) -> Option<Event> {
        // Allow up to two missing replies. After a longer gap we can't tell
        // whether the same slowdown continued, so report an interrupted event.
        if self
            .last_valid
            .is_some_and(|t| at - t > 3 * PERIOD + PERIOD / 2)
            || matches!(
                reading.status,
                "peer-restart" | "clock-conflict" | "invalid-timing"
            )
        {
            return self.interrupt();
        }
        let Some(x) = x else {
            self.missed += 1;
            if self.missed >= 3 {
                return self.interrupt();
            }
            self.score = 0.;
            self.recent.clear();
            if let Some(a) = self.active.as_mut() {
                a.low.clear();
            }
            return None;
        };
        self.missed = 0;
        self.last_valid = Some(at);
        // Subtract the time spent at the responder so a slow turnaround
        // doesn't look like a slower path. Each interval uses just one clock.
        let net = diff_ms(x.d, x.a) - diff_ms(x.c, x.b);
        if let Some(a) = self.active.as_mut() {
            a.last = at;
            let increase = net - a.baseline;
            a.peak = a.peak.max(increase);
            // Use a lower threshold for recovery so small fluctuations near
            // the opening threshold don't split one slowdown into many.
            // Four low readings out of five allow for one more slow packet.
            a.low.push_back((at, increase < self.floor / 2.));
            if a.low.len() > 5 {
                a.low.pop_front();
            }
            if a.low.len() == 5 && a.low.iter().filter(|(_, v)| *v).count() >= 4 {
                // Waiting for confirmation takes time. Count back to the
                // first low reading so that wait doesn't inflate the duration.
                let end = a.low.iter().find(|(_, v)| *v).unwrap().0;
                self.recent.clear();
                self.score = 0.;
                return Some(self.active.take().unwrap().close(end, true));
            }
            return None;
        }

        if self.baseline.len() >= WARMUP {
            if let Some(legs) = reading.changes {
                // Finding the median rearranges the values. Work on a copy
                // so we still know which sample to discard next.
                let base = median(&mut self.baseline.iter().copied().collect::<Vec<_>>());
                self.recent.push_back(Sample { at, net, legs });
                if self.recent.len() > RECENT {
                    self.recent.pop_front();
                }
                // Page's cumulative sum rewards repeated increases. Subtracting
                // 1.5 lets small changes fade away. Capping the input at 5
                // keeps a single huge spike from opening a trend on its own.
                // These settings came from experiments at five probes per second.
                self.score = (self.score + (net - base).clamp(-5., 5.) - 1.5).max(0.);
                if self.score > 16.1 && self.recent.len() == RECENT && self.open(base) {
                    return None;
                }
            }
        }
        if self.baseline.len() == WINDOW {
            self.baseline.pop_front();
        }
        self.baseline.push_back(net);
        None
    }

    fn open(&mut self, base: f64) -> bool {
        let mut totals = [0.; RECENT];
        let mut out = [0.; RECENT];
        let mut inbound = [0.; RECENT];
        for (i, s) in self.recent.iter().enumerate() {
            totals[i] = s.net - base;
            [out[i], inbound[i]] = s.legs;
        }
        // Small increases can build a high score without ever reaching the
        // user's threshold. Require at least four of six readings to reach it.
        if totals.iter().filter(|&&v| v >= self.floor).count() < 4 {
            return false;
        }
        // Compare both legs over the same six probes. When both slow down,
        // picking whichever crosses first often gives the wrong answer.
        // Leave a gap between quiet and elevated so we can withhold a guess.
        let (x, y) = (median(&mut out), median(&mut inbound));
        let leg = if x > 1.9 && y > 1.9 {
            "both"
        } else if x > 1.9 && y.abs() < 1.5 {
            "out"
        } else if y > 1.9 && x.abs() < 1.5 {
            "in"
        } else {
            "unknown"
        };
        let first = self
            .recent
            .iter()
            .find(|s| s.net - base >= self.floor / 2.)
            .unwrap();
        self.active = Some(Active {
            leg,
            start: first.at,
            last: self.recent.back().unwrap().at,
            baseline: base,
            peak: totals.into_iter().fold(0., f64::max),
            low: VecDeque::new(),
        });
        true
    }
}

impl Active {
    fn close(&self, end: u64, recovered: bool) -> Event {
        Event {
            leg: self.leg,
            duration_ms: (end - self.start) / 1_000_000,
            peak: self.peak,
            recovered,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detector::Detector;

    struct Path {
        detector: Detector,
        trend: Tracker,
        at: u64,
    }

    impl Path {
        fn new() -> Self {
            let mut path = Self {
                detector: Detector::new(5., 200),
                trend: Tracker::new(10),
                at: 0,
            };
            path.repeat(55, 0);
            path
        }

        fn tick(&mut self, increase: Option<u64>) -> Option<Event> {
            self.at += PERIOD;
            let probe = increase.map(|extra| {
                let b = self.at + 100_000_000_000 + (10 + extra) * 1_000_000;
                let service = (self.at / PERIOD % 4) * 20_000_000;
                Exchange {
                    a: self.at,
                    b,
                    c: b + service,
                    d: self.at + (20 + extra) * 1_000_000 + service,
                    epoch: 1,
                }
            });
            let reading = probe.map(|x| self.detector.observe(x)).unwrap_or_default();
            self.trend.observe(self.at, probe, reading)
        }

        fn repeat(&mut self, count: usize, extra: u64) {
            for _ in 0..count {
                assert!(self.tick(Some(extra)).is_none());
            }
        }
    }

    #[test]
    fn recovery_after_baseline_adapts_and_two_replies_go_missing() {
        let mut path = Path::new();
        path.repeat(50, 20);
        assert!(path.tick(None).is_none());
        assert!(path.tick(None).is_none());
        path.repeat(48, 20);
        assert_eq!(path.trend.label(), "out");
        path.repeat(3, 0);
        let event = path.tick(Some(0)).unwrap();
        assert!(event.recovered);
        assert_eq!(event.duration_ms, 20_000);
        assert_eq!(event.peak, 20.);
        assert_eq!(path.trend.label(), "none");
    }

    #[test]
    fn subfloor_evidence_and_an_isolated_spike_do_not_open_a_trend() {
        let mut path = Path::new();
        path.repeat(12, 9);
        path.repeat(1, 80);
        path.repeat(15, 0);
        assert_eq!(path.trend.label(), "none");
        path.repeat(8, 10);
        assert_eq!(path.trend.label(), "out");
    }

    #[test]
    fn loss_and_discontinuities_cut_active_events_without_claiming_recovery() {
        for reason in [
            "timeout",
            "peer-restart",
            "clock-conflict",
            "invalid-timing",
            "stop",
        ] {
            let mut path = Path::new();
            path.repeat(10, 15);
            let event = match reason {
                "timeout" => {
                    assert!(path.tick(None).is_none());
                    assert!(path.tick(None).is_none());
                    path.tick(None)
                }
                "stop" => path.trend.interrupt(),
                _ => path.trend.observe(
                    path.at + PERIOD,
                    None,
                    Reading {
                        status: reason,
                        ..Reading::default()
                    },
                ),
            }
            .unwrap();
            assert!(!event.recovered);
            assert_eq!(event.duration_ms, 2000);
            assert_eq!(path.trend.label(), "warming");
            assert!(path.trend.interrupt().is_none());
        }
    }
}
