use crate::detector::{diff_ms, Detector, Exchange, Reading};
use crate::history::{History, Incident};
use crate::trend::{Event, Tracker};
use crate::view::{Snapshot, View};
use crate::{epoch_secs, wire, Options};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn resolve(host: &str) -> Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, 4590));
    }
    let addresses = if host.contains(':') {
        host.to_socket_addrs()
    } else {
        (host, 4590).to_socket_addrs()
    };
    let mut addresses = addresses.with_context(|| format!("cannot resolve {host}"))?;
    // Prefer IPv4 for dual-stack names, matching the default responder.
    addresses
        .clone()
        .find(SocketAddr::is_ipv4)
        .or_else(|| addresses.next())
        .context("no address for peer")
}

struct Pending {
    seq: u64,
    sent: u64,
    answer: Option<Exchange>,
    send_failed: bool,
}

fn receive(queue: &mut VecDeque<Pending>, reply: wire::Reply, now: u64, timeout: u64) {
    // We send probes in sequence and only remove them from the front.
    // That lets us find a reply's slot without searching the queue or
    // allocating space for a sequence number supplied by the peer.
    let Some(head) = queue.front() else { return };
    let Some(index) = reply
        .seq
        .checked_sub(head.seq)
        .and_then(|n| usize::try_from(n).ok())
    else {
        return;
    };
    let Some(slot) = queue.get_mut(index) else {
        return;
    };
    if slot.answer.is_none() && !slot.send_failed && now - slot.sent <= timeout {
        slot.answer = Some(Exchange {
            a: slot.sent,
            b: reply.received,
            c: reply.sent,
            d: now,
            epoch: reply.epoch,
        });
    }
}

struct Run {
    kind: &'static str,
    start: u64,
    end: u64,
    peak: f64,
    confirmed: bool,
}

impl Run {
    // A single flagged probe gets one sampling period on the display.
    // That doesn't tell us how long the delay lasted. For a duration
    // filter we need another matching observation far enough apart.
    fn update(&mut self, at: u64, period: u64, peak: Option<f64>, min_ns: u64) -> bool {
        self.end = at + period;
        self.peak = self.peak.max(peak.unwrap_or_default());
        if self.confirmed || (peak.is_some() && at - self.start < min_ns) {
            return false;
        }
        self.confirmed = true;
        true
    }
}

struct Reporter {
    peer: String,
    detector: Detector,
    db: History,
    view: Option<View>,
    active: Option<Run>,
    min_ns: u64,
    skip_uncertain: bool,
    trend: Option<Tracker>,
    last: String,
    received: u64,
    lost: u64,
}

impl Reporter {
    fn record(&mut self, kind: String, duration_ms: u64, delta_ms: f64) -> Result<()> {
        let event = Incident {
            at: epoch_secs(),
            peer: self.peer.clone(),
            kind,
            duration_ms,
            delta_ms,
        };
        self.db.record(&event)?;
        self.last = format!("{} ({} ms)", event.kind, event.duration_ms);
        if self.view.is_none() {
            writeln!(io::stdout().lock(), "{}", self.db.line(&event)?)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(run) = self.active.take().filter(|r| r.confirmed) {
            self.record(run.kind.into(), (run.end - run.start) / 1_000_000, run.peak)?;
        }
        Ok(())
    }

    fn finish_trend(&mut self, event: Event) -> Result<()> {
        let suffix = if event.recovered { "" } else { "-cut" };
        self.record(
            format!("trend-{}{suffix}", event.leg),
            event.duration_ms,
            event.peak,
        )
    }

    fn alert(&self, kind: &str) -> Result<()> {
        if self.view.is_none() {
            writeln!(
                io::stdout().lock(),
                "at={} peer={} alert={kind}",
                epoch_secs(),
                self.peer
            )?;
        }
        Ok(())
    }

    fn report(&mut self, probe: Pending, sent: u64, period: u64) -> Result<()> {
        let reading = if let Some(x) = probe.answer {
            self.received += 1;
            self.detector.observe(x)
        } else {
            self.lost += 1;
            Reading {
                status: if probe.send_failed {
                    "send-error"
                } else {
                    "timeout"
                },
                ..Reading::default()
            }
        };
        let kind = reading.status;
        if self
            .active
            .as_ref()
            .is_some_and(|r| r.kind != kind || probe.sent > r.end + period)
        {
            self.finish()?;
        }
        let suppressed =
            matches!(kind, "normal" | "warming-up") || (self.skip_uncertain && kind == "uncertain");
        if !suppressed {
            let r = self.active.get_or_insert(Run {
                kind,
                start: probe.sent,
                end: probe.sent,
                peak: 0.,
                confirmed: false,
            });
            if r.update(probe.sent, period, reading.peak, self.min_ns) {
                self.alert(kind)?;
            }
        }
        if let Some(trend) = &mut self.trend {
            let was_active = trend.active_leg().is_some();
            if let Some(event) = trend.observe(probe.sent, probe.answer, reading) {
                self.finish_trend(event)?;
            } else if !was_active {
                if let Some(leg) = trend.active_leg() {
                    self.alert(&format!("trend-{leg}"))?;
                }
            }
        }
        if let Some(view) = &mut self.view {
            view.draw(&Snapshot {
                peer: &self.peer,
                seq: probe.seq,
                sent,
                received: self.received,
                lost: self.lost,
                rtt_ms: probe.answer.map(|x| diff_ms(x.d, x.a)),
                out_delta_ms: reading.changes.map(|v| v[0]),
                in_delta_ms: reading.changes.map(|v| v[1]),
                bounds: reading.bounds,
                error_ms: reading.error_ms,
                status: kind,
                trend: self.trend.as_ref().map(Tracker::label),
                last_event: &self.last,
            })?;
        }
        Ok(())
    }
}

pub fn run(opts: Options, mut db: History, stop: &AtomicBool) -> Result<()> {
    let peer = resolve(&opts.peer)?;
    let socket = UdpSocket::bind(if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })?;
    socket.connect(peer)?;
    db.set_retention(opts.retention_days)?;
    let keyboard = if opts.plain || opts.quiet || std::env::var("TERM").as_deref() == Ok("dumb") {
        None
    } else {
        crate::terminal::Keyboard::enter()?
    };
    let live = keyboard.is_some();
    let mut reporter = Reporter {
        peer: peer.to_string(),
        db,
        detector: Detector::new(opts.threshold_ms.into(), opts.ppm),
        view: (!opts.quiet).then(|| View::new(live)),
        active: None,
        min_ns: u64::from(opts.min_duration_ms) * 1_000_000,
        skip_uncertain: opts.skip_uncertain,
        trend: opts.trend_ms.map(Tracker::new),
        last: "none".into(),
        received: 0,
        lost: 0,
    };
    let session = wire::nonce()?;
    let period = 1_000_000_000 / u64::from(opts.hz);
    let timeout = opts.timeout_ms * 1_000_000;
    let mut queue = VecDeque::<Pending>::new();
    let mut sent = 0;
    let mut next = 0;
    let mut buf = [0; wire::SIZE + 1];
    let origin = Instant::now();
    let clock = || wire::ticks(origin);
    while !stop.load(Ordering::Relaxed) {
        if let Some(keys) = &keyboard {
            if keys.quit()? {
                break;
            }
        }
        // If reply 42 beats reply 41, keep its arrival time but wait to
        // report it. That keeps the baseline in send order without charging
        // the wait to probe 42. We can still send new probes while we wait.
        while queue
            .front()
            .is_some_and(|p| p.answer.is_some() || p.send_failed || clock() >= p.sent + timeout)
        {
            reporter.report(queue.pop_front().unwrap(), sent, period)?;
        }
        let sending = opts.count.is_none_or(|count| sent < count);
        if sending && clock() >= next {
            sent += 1;
            let msg = wire::request(session, sent);
            let at = clock();
            let send_failed = socket.send(&msg).is_err();
            queue.push_back(Pending {
                seq: sent,
                sent: at,
                answer: None,
                send_failed,
            });
            // Schedule from the previous deadline so small delays don't add
            // up. After a long pause, leave at least half a period before
            // the next probe instead of sending a burst to catch up.
            next = (next + period).max(at + period / 2);
            continue;
        }
        if !sending && queue.is_empty() {
            break;
        }
        let expiry = queue.front().map_or(u64::MAX, |p| p.sent + timeout);
        let wake = if sending { expiry.min(next) } else { expiry };
        let wait = wake.saturating_sub(clock()).min(250_000_000);
        if wait == 0 {
            continue;
        }
        socket.set_read_timeout(Some(Duration::from_nanos(wait)))?;
        match socket.recv(&mut buf) {
            Ok(n) => {
                let now = clock();
                if let Some(reply) = wire::decode(&buf[..n], session) {
                    receive(&mut queue, reply, now, timeout);
                }
            }
            Err(e)
                if wire::retryable(&e)
                    || matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::HostUnreachable
                            | io::ErrorKind::NetworkUnreachable
                    ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    reporter.finish()?;
    if let Some(event) = reporter.trend.as_mut().and_then(Tracker::interrupt) {
        reporter.finish_trend(event)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_once_at_observed_duration_even_when_period_is_longer() {
        let mut run = Run {
            kind: "outbound",
            start: 0,
            end: 0,
            peak: 0.,
            confirmed: false,
        };
        assert!(!run.update(0, 200_000_000, Some(50.), 150_000_000));
        assert!(!run.update(149_999_999, 200_000_000, Some(30.), 150_000_000));
        assert!(run.update(150_000_000, 200_000_000, Some(25.), 150_000_000));
        assert!(!run.update(350_000_000, 200_000_000, Some(20.), 150_000_000));
        assert_eq!(run.peak, 50.);
    }
}
