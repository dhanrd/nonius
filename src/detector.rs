//! The two clocks can disagree about what time it is. That makes it hard
//! to say how long a packet spent on each leg, but we can still tell
//! whether one leg took longer than usual.
use std::collections::VecDeque;

const WINDOW_NS: u64 = 10_000_000_000;
const MIN_BASELINE: usize = 8;
const GUARD_MS: f64 = 0.001;

// The client records send (a) and receive (d). The responder records
// receive (b) and send (c). Each process counts nanoseconds from its own start.
#[derive(Clone, Copy, Debug)]
pub struct Exchange {
    pub a: u64,
    pub b: u64,
    pub c: u64,
    pub d: u64,
    pub epoch: u64,
}

pub fn diff_ms(end: u64, start: u64) -> f64 {
    // A reading from the other clock can be smaller even if it came later.
    // Subtract as signed integers so we keep small differences between large readings.
    (i128::from(end) - i128::from(start)) as f64 / 1e6
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Reading {
    pub status: &'static str,
    pub changes: Option<[f64; 2]>,
    pub bounds: Option<[(f64, f64); 2]>,
    pub error_ms: Option<f64>,
    pub peak: Option<f64>,
}

struct Sample {
    sent: u64,
    received: u64,
    q: f64,
    p: f64,
}

pub struct Detector {
    samples: VecDeque<Sample>,
    epoch: Option<u64>,
    floor: f64,
    rho: f64,
}

pub(crate) fn median(values: &mut [f64]) -> f64 {
    let len = values.len();
    let mid = len / 2;
    let (lower, center, _) = values.select_nth_unstable_by(mid, f64::total_cmp);
    if lower.len() * 2 == len {
        (lower.iter().copied().fold(f64::NEG_INFINITY, f64::max) + *center) / 2.
    } else {
        *center
    }
}

struct Change {
    delta: f64,
    threshold: f64,
}

impl Change {
    fn measure(now: f64, mut prior: Vec<f64>, floor: f64) -> Self {
        // A few slow packets can pull the mean up and hide the next spike.
        // The median is less sensitive to those packets. We use the median
        // absolute deviation to judge how much this particular leg varies.
        let base = median(&mut prior);
        for v in &mut prior {
            *v = (*v - base).abs();
        }
        Self {
            delta: now - base,
            // Six is a sensitivity setting, not a statistical confidence level.
            threshold: floor.max(6. * median(&mut prior)),
        }
    }
}

fn classify(out: &Change, inbound: &Change, error: f64) -> (&'static str, Option<f64>) {
    // To name just one leg, we need evidence about both. Even after allowing
    // for clock error, one increase must clear its threshold and the other
    // leg must stay within its usual range. A large decrease matters too:
    // a clock adjustment can make one leg look slower and the other faster.
    let elevated = |leg: &Change| leg.delta - error > leg.threshold;
    let quiet = |leg: &Change| leg.delta.abs() + error <= leg.threshold;
    let peak = out.delta.max(inbound.delta);
    if out.delta <= out.threshold && inbound.delta <= inbound.threshold {
        ("normal", None)
    } else if elevated(out) && elevated(inbound) {
        ("both", Some(peak))
    } else if elevated(out) && quiet(inbound) {
        ("outbound", Some(out.delta))
    } else if elevated(inbound) && quiet(out) {
        ("inbound", Some(inbound.delta))
    } else {
        ("uncertain", Some(peak))
    }
}

impl Detector {
    pub fn new(floor_ms: f64, ppm: u32) -> Self {
        Self {
            samples: VecDeque::new(),
            epoch: None,
            floor: floor_ms,
            rho: f64::from(ppm) / 1e6,
        }
    }

    /// Process probes in send order so a fast reply cannot become part of
    /// the baseline for a slower probe that left before it.
    pub fn observe(&mut self, x: Exchange) -> Reading {
        let rtt = diff_ms(x.d, x.a);
        if x.c < x.b || x.d < x.a || diff_ms(x.c, x.b) > rtt * (1. + self.rho) + GUARD_MS {
            return Reading {
                status: "invalid-timing",
                ..Reading::default()
            };
        }
        let restart = self
            .epoch
            .replace(x.epoch)
            .is_some_and(|old| old != x.epoch);
        if restart {
            self.samples.clear();
        }
        let history = &mut self.samples;
        while history
            .front()
            .is_some_and(|old| x.a.saturating_sub(old.sent) > WINDOW_NS)
        {
            history.pop_front();
        }
        // The remote clock's offset adds to q and subtracts from p.
        // Comparing each reading with its own history cancels a fixed offset.
        let q = diff_ms(x.b, x.a);
        let p = diff_ms(x.d, x.c);
        let mut latest = x.d;
        let (mut min_q, mut min_p) = (q, p);
        for sample in history.iter() {
            latest = latest.max(sample.received);
            min_q = min_q.min(sample.q);
            min_p = min_p.min(sample.p);
        }
        let earliest = history.front().map_or(x.a, |s| s.sent);
        // A previous reply may have arrived after this one. Use the full
        // time span so we don't underestimate how far the clocks could drift.
        let error = self.rho * diff_ms(latest, earliest) + GUARD_MS;
        // Neither leg can take negative time. So each q puts an upper bound
        // on the offset, and each -p puts a lower bound on it. If even the
        // allowed drift can't bridge the gap, we can't trust this baseline.
        if -min_p - min_q > error {
            history.clear();
            return Reading {
                status: "clock-conflict",
                ..Reading::default()
            };
        }
        let mut reading = Reading {
            status: if restart {
                "peer-restart"
            } else {
                "warming-up"
            },
            bounds: Some([
                ((q - min_q - error).max(0.), (q + min_p + error).min(rtt)),
                ((p - min_p - error).max(0.), (p + min_q + error).min(rtt)),
            ]),
            error_ms: Some(error),
            ..Reading::default()
        };
        if history.len() >= MIN_BASELINE {
            let out = Change::measure(q, history.iter().map(|s| s.q).collect(), self.floor);
            let inbound = Change::measure(p, history.iter().map(|s| s.p).collect(), self.floor);
            reading.changes = Some([out.delta, inbound.delta]);
            (reading.status, reading.peak) = classify(&out, &inbound, error);
        }
        // Compare first. Otherwise the spike we're testing could raise
        // its own threshold. A lasting change will still become normal
        // once it accounts for most of the recent samples.
        history.push_back(Sample {
            sent: x.a,
            received: x.d,
            q,
            p,
        });
        reading
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(i: u64, out: u64, inbound: u64, offset: i64) -> Exchange {
        let a = 100_000_000_000 + i * 200_000_000;
        let b = (a + out * 1_000_000).checked_add_signed(offset).unwrap();
        Exchange {
            a,
            b,
            c: b + 3_000_000,
            d: a + (out + inbound + 3) * 1_000_000,
            epoch: 99,
        }
    }

    #[test]
    fn threshold_must_be_cleared_by_the_entire_change_interval() {
        let leg = |delta| Change {
            delta,
            threshold: 10.,
        };
        for (out, back, expected) in [
            (9.999, 0., "normal"),
            (10., 0., "normal"),
            (10.001, 0., "uncertain"),
            (12., 0., "uncertain"),
            (12.001, 8., "outbound"),
            (12.001, 8.001, "uncertain"),
            (12.001, -8.001, "uncertain"),
            (12.001, 12.001, "both"),
        ] {
            assert_eq!(classify(&leg(out), &leg(back), 2.).0, expected);
        }
    }

    #[test]
    fn attribution_does_not_depend_on_origin() {
        for offset in [-90_000_000_000, 0, 8_000_000_000_000] {
            for (out, back, label) in [
                (8, 12, "normal"),
                (38, 12, "outbound"),
                (8, 32, "inbound"),
                (25, 25, "both"),
                (14, 12, "uncertain"),
            ] {
                let mut detector = Detector::new(5., 200);
                for i in 0..50 {
                    detector.observe(probe(i, 8, 12, offset));
                }
                let r = detector.observe(probe(50, out, back, offset));
                assert_eq!(r.status, label);
                assert_eq!(r.changes, Some([out as f64 - 8., back as f64 - 12.]));
            }
        }
    }

    #[test]
    fn bounded_rate_error_and_variable_delays() {
        for ppm in [-200, 0, 200] {
            let mut detector = Detector::new(5., 200);
            let mut prior = VecDeque::new();
            for i in 0..300 {
                let out = (i * 47) % 13;
                let back = (i * 73) % 19;
                let mut x = probe(i, out, back, 0);
                let remote = |t: u64| (t as i64 + t as i64 * ppm / 1_000_000) as u64;
                x.b = remote(x.b);
                x.c = remote(x.c);
                let r = detector.observe(x);
                let actual = [out as f64, back as f64];
                for (j, (lo, hi)) in r.bounds.unwrap().into_iter().enumerate() {
                    assert!((lo..=hi).contains(&actual[j]));
                    if let Some(change) = r.changes {
                        let mut baseline: Vec<f64> =
                            prior.iter().map(|v: &[f64; 2]| v[j]).collect();
                        assert!(
                            (change[j] - actual[j] + median(&mut baseline)).abs()
                                <= r.error_ms.unwrap()
                        );
                    }
                }
                prior.push_back(actual);
                if prior.len() > 50 {
                    prior.pop_front();
                }
            }
        }
    }

    #[test]
    fn opposite_changes_can_be_indistinguishable_from_a_clock_step() {
        let mut detector = Detector::new(5., 200);
        for i in 0..20 {
            detector.observe(probe(i, 20, 20, 0));
        }
        let changed_path = probe(20, 32, 8, 0);
        let stepped_clock = probe(20, 20, 20, 12_000_000);
        let observations = |x: Exchange| (x.a, x.b, x.c, x.d);
        assert_eq!(observations(changed_path), observations(stepped_clock));
        assert_eq!(detector.observe(changed_path).status, "uncertain");
    }

    #[test]
    fn noisy_outbound_baseline_does_not_mask_inbound_spikes() {
        let mut detector = Detector::new(5., 200);
        for i in 0..20 {
            detector.observe(probe(i, 10 + i % 2 * 20, 8, 0));
        }
        // A normal high sample on the noisy leg exceeds the fixed floor.
        assert_eq!(detector.observe(probe(20, 30, 25, 0)).status, "inbound");
    }

    #[test]
    fn reject_discontinuities_and_expire_stale_baselines() {
        let mut d = Detector::new(5., 200);
        for i in 0..10 {
            d.observe(probe(i, 1, 1, 0));
        }
        assert_eq!(
            d.observe(probe(10, 1, 1, 100_000_000)).status,
            "clock-conflict"
        );
        let mut next = probe(11, 1, 1, 0);
        next.epoch = 100;
        assert_eq!(d.observe(next).status, "peer-restart");
        next.c += 10_000_000;
        assert_eq!(d.observe(next).status, "invalid-timing");
        for i in 12..30 {
            d.observe(probe(i, 1, 1, 0));
        }
        assert_eq!(d.observe(probe(99, 80, 1, 0)).status, "warming-up");
    }
}
