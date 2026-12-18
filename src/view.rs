//! The dashboard redraws in place so the terminal doesn't scroll five
//! times a second. Plain output keeps one line per probe so a file or
//! another program can use the full sequence of measurements.

use std::io::{self, Write};

#[derive(Clone, Copy, Debug)]
pub struct Snapshot<'a> {
    pub peer: &'a str,
    pub seq: u64,
    pub sent: u64,
    pub received: u64,
    pub lost: u64,
    pub rtt_ms: Option<f64>,
    pub out_delta_ms: Option<f64>,
    pub in_delta_ms: Option<f64>,
    pub bounds: Option<[(f64, f64); 2]>,
    pub error_ms: Option<f64>,
    pub status: &'a str,
    pub trend: Option<&'a str>,
    pub last_event: &'a str,
}

const SPARK: &[char] = &[' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];

// We scan the chart history on every redraw. Keep that work the same
// whether the monitor has been running for a minute or a week.
const HISTORY_CAP: usize = 256;

// A fixed height lets us move back to the first line on every redraw.
const FRAME_LINES: usize = 7;

const MIN_WIDTH: usize = 8;

pub struct View {
    live: bool,
    // Leave a gap for a missing reply. Drawing a zero would make a
    // timeout look like the fastest response we've seen.
    history: Vec<Option<f64>>,
    drawn: usize,
}

impl View {
    pub fn new(live: bool) -> Self {
        Self {
            live,
            history: Vec::new(),
            drawn: 0,
        }
    }

    pub fn draw(&mut self, s: &Snapshot<'_>) -> io::Result<()> {
        if self.live {
            self.history.push(s.rtt_ms);
            if self.history.len() > HISTORY_CAP {
                self.history.remove(0);
            }
            self.draw_live(s)
        } else {
            self.draw_plain(s)
        }
    }

    fn draw_live(&mut self, s: &Snapshot<'_>) -> io::Result<()> {
        let width = term_width();
        let prev = self.drawn;
        let lines = self.frame(s, width);
        self.drawn = lines.len();

        let mut buf = String::with_capacity(1024);
        if prev > 0 {
            // Move the cursor back to the top of the previous frame, then
            // repaint line by line. Clearing each line first also removes
            // leftovers after a terminal resize.
            buf.push_str(&format!("\x1b[{}A", prev));
        }
        for line in &lines {
            buf.push_str("\x1b[2K");
            buf.push_str(line);
            buf.push_str("\r\n");
        }

        let stdout = io::stdout();
        let mut out = stdout.lock();
        out.write_all(buf.as_bytes())?;
        out.flush()
    }

    fn draw_plain(&self, s: &Snapshot<'_>) -> io::Result<()> {
        let mut line = format!(
            "peer={} seq={} sent={} recv={} lost={} rtt={} delta_out={} delta_in={} status={} {}",
            s.peer,
            s.seq,
            s.sent,
            s.received,
            s.lost,
            match s.rtt_ms {
                Some(v) => format!("{:.3}ms", v),
                None => "--".to_string(),
            },
            match s.out_delta_ms {
                Some(v) => format!("{:+.3}ms", v),
                None => "--".to_string(),
            },
            match s.in_delta_ms {
                Some(v) => format!("{:+.3}ms", v),
                None => "--".to_string(),
            },
            s.status,
            bounds_line(s),
        );
        if let Some(leg) = s.trend {
            line.push_str(&format!(" trend={leg}"));
        }
        let stdout = io::stdout();
        let mut out = stdout.lock();
        writeln!(out, "{}", line)
    }

    fn frame(&self, s: &Snapshot<'_>, width: usize) -> Vec<String> {
        let mut v = Vec::with_capacity(FRAME_LINES);

        v.push(fit_ansi(
            &format!("\x1b[1mnonius\x1b[0m · {}", s.peer),
            width,
        ));

        v.push("─".repeat(width));

        // Shorten labels before cutting off numbers on narrow terminals.
        let lost = if s.lost > 0 {
            format!("\x1b[31m{}\x1b[0m", s.lost)
        } else {
            s.lost.to_string()
        };
        let counters = if width >= 36 {
            format!("sent {}   recv {}   lost {}", s.sent, s.received, lost)
        } else if width >= 24 {
            format!("sent {} recv {} lost {}", s.sent, s.received, lost)
        } else {
            format!("s {} r {} l {}", s.sent, s.received, lost)
        };
        v.push(counters);

        let latency = if width >= 24 {
            format!(
                "rtt {}   Δout {}   Δin {}",
                ms_abs(s.rtt_ms),
                ms_delta(s.out_delta_ms),
                ms_delta(s.in_delta_ms)
            )
        } else {
            format!(
                "rtt {} {} {}",
                match s.rtt_ms {
                    Some(x) => format!("{:.1}", x),
                    None => "--".to_string(),
                },
                match s.out_delta_ms {
                    Some(x) => format!("{:+.1}", x),
                    None => "--".to_string(),
                },
                match s.in_delta_ms {
                    Some(x) => format!("{:+.1}", x),
                    None => "--".to_string(),
                },
            )
        };
        v.push(latency);
        v.push(bounds_line(s));

        let mut status = format!("\x1b[{}m{}\x1b[0m", hue(s.status), s.status);
        if let Some(leg) = s.trend {
            status.push_str(&format!(" · trend {leg}"));
        }
        let state = if width >= 24 {
            format!("status {} · last \x1b[2m{}\x1b[0m", status, s.last_event)
        } else {
            format!("st {} · \x1b[2m{}\x1b[0m", status, s.last_event)
        };
        v.push(state);

        // Let old peaks age out so one large spike doesn't flatten the
        // chart for the rest of the session.
        let all_max = self
            .history
            .iter()
            .flatten()
            .fold(0.0_f64, |m, &x| m.max(x))
            .max(1.0);
        let scale = format!("  0-{} ms", ms_trim(all_max));
        let mut series_w = width.saturating_sub(4 + scale.chars().count());
        let scale = if series_w < 8 {
            series_w = width.saturating_sub(4);
            String::new()
        } else {
            scale
        };
        let series = self.spark(series_w.max(1), all_max);
        v.push(format!("rtt {}{}", series, scale));

        debug_assert_eq!(v.len(), FRAME_LINES);
        v.into_iter().map(|l| fit_ansi(&l, width)).collect()
    }

    fn spark(&self, n: usize, max: f64) -> String {
        let take = n.min(self.history.len());
        let start = self.history.len() - take;
        self.history[start..]
            .iter()
            .map(|opt| match opt {
                None => ' ',
                Some(v) => {
                    let idx = ((v / max) * (SPARK.len() - 1) as f64).round() as usize;
                    SPARK[idx.min(SPARK.len() - 1)]
                }
            })
            .collect()
    }
}

fn bounds_line(s: &Snapshot<'_>) -> String {
    match (s.bounds, s.error_ms) {
        (Some([(x, y), (u, v)]), Some(e)) => {
            // Rounding to the nearest value could make the displayed range
            // narrower than the one we can justify from the timestamps.
            let down = |n: f64| (n * 100.).floor() / 100.;
            let up = |n: f64| (n * 100.).ceil() / 100.;
            format!(
                "bounds(ms) out={:.2}..{:.2} in={:.2}..{:.2} change_error<={:.3}ms",
                down(x),
                up(y),
                down(u),
                up(v),
                (e * 1000.).ceil() / 1000.
            )
        }
        _ => "bounds=--".into(),
    }
}

/// Terminal width: `COLUMNS` first, then terminal geometry, then 80.
fn term_width() -> usize {
    if let Ok(v) = std::env::var("COLUMNS") {
        if let Ok(n) = v.trim().parse::<usize>() {
            if (MIN_WIDTH..=1000).contains(&n) {
                return n;
            }
        }
    }
    terminal_size::terminal_size()
        .map(|(w, _)| usize::from(w.0))
        .unwrap_or(80)
        .clamp(MIN_WIDTH, 1000)
}

fn hue(status: &str) -> u8 {
    match status {
        "timeout" | "send-error" => 31,
        "warming-up" => 36,
        "normal" => 32,
        _ => 33,
    }
}

fn ms_abs(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{:.3} ms", x),
        None => "-- ms".to_string(),
    }
}

fn ms_delta(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{:+.1} ms", x),
        None => "-- ms".to_string(),
    }
}

/// Format a milliseconds value for the scale hint, without trailing zeros.
fn ms_trim(v: f64) -> String {
    let s = format!("{:.1}", v);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Count visible characters, skipping ANSI SGR escape sequences.
#[cfg(test)]
fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            if c == 'm' {
                esc = false;
            }
            continue;
        }
        if c == '\x1b' {
            esc = true;
            continue;
        }
        n += 1;
    }
    n
}

/// Truncate a possibly ANSI-colored string to `width` visible columns,
/// keeping escape sequences intact and terminating color state on cut.
fn fit_ansi(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut vis = 0;
    let mut esc = false;
    let mut escapes = false;
    for c in s.chars() {
        if esc {
            out.push(c);
            if c == 'm' {
                esc = false;
            }
            continue;
        }
        if c == '\x1b' {
            esc = true;
            escapes = true;
            out.push(c);
            continue;
        }
        if vis >= width {
            break;
        }
        out.push(c);
        vis += 1;
    }
    if escapes && out.len() != s.len() {
        out.push_str("\x1b[0m");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap<'a>(peer: &'a str, rtt: Option<f64>) -> Snapshot<'a> {
        Snapshot {
            peer,
            seq: 118,
            sent: 120,
            received: 118,
            lost: 0,
            rtt_ms: rtt,
            out_delta_ms: Some(0.4),
            in_delta_ms: Some(-0.2),
            bounds: None,
            error_ms: None,
            status: "outbound",
            trend: None,
            last_event: "none",
        }
    }

    fn spark_index(c: char) -> usize {
        SPARK.iter().position(|&s| s == c).unwrap_or(0)
    }

    #[test]
    fn series_rises_with_rtt() {
        let mut v = View::new(true);
        for i in 0..16 {
            v.history.push(Some(i as f64));
        }
        let frame = v.frame(&snap("p", Some(15.0)), 60);
        let line = &frame[6];
        let chars: Vec<char> = line.chars().skip(4).take_while(|&c| c != ' ').collect();
        for w in chars.windows(2) {
            assert!(
                spark_index(w[1]) >= spark_index(w[0]),
                "not rising: {:?}",
                chars
            );
        }
    }

    #[test]
    fn narrow_frames_fit() {
        let v = View::new(true);
        for w in [MIN_WIDTH, 12, 20, 40, 79] {
            let frame = v.frame(&snap("very-long-peer-name.example.net", Some(1.0)), w);
            assert_eq!(frame.len(), FRAME_LINES);
            for line in frame {
                assert!(visible_len(&line) <= w, "line wider than {}: {:?}", w, line);
            }
        }
    }

    #[test]
    fn gaps_render_as_blanks() {
        let mut v = View::new(true);
        v.history.push(None);
        v.history.push(None);
        let frame = v.frame(&snap("p", None), 60);
        let series = &frame[6];
        assert!(
            series.starts_with("rtt "),
            "series line missing: {}",
            series
        );
        // The two gap samples must render as blanks; only the scale
        // legend follows once the window fills.
        let after: Vec<char> = series.chars().skip(4).take(2).collect();
        assert!(after.iter().all(|&c| c == ' '), "gap leaked: {:?}", series);
        assert!(series.contains("0-1 ms"), "scale missing: {:?}", series);
    }

    #[test]
    fn fit_ansi_preserves_colors() {
        let s = "\x1b[1mhello\x1b[0m world";
        let cut = fit_ansi(s, 5);
        assert_eq!(visible_len(&cut), 5);
        assert!(cut.starts_with("\x1b[1mhello"));
        assert!(cut.ends_with("\x1b[0m"));
    }
}
