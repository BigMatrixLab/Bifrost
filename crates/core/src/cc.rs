//! "Steady" congestion control for long, lossy paths.
//!
//! Loss-based controllers (Cubic) read every lost packet as congestion. On
//! an intercontinental path that loses packets for other reasons, that pins
//! them far below what the path carries: at 230 ms and 1 % random loss Cubic
//! reaches about 0.15 MB/s on a 6 MB/s link, and with 15 % loss 0.03 MB/s.
//!
//! This controller follows the measured delivery rate instead:
//! - Every round trip gives one sample of how fast data arrived. The highest
//!   of the last `BW_ROUNDS` samples, times the lowest recent round-trip
//!   time, is what the path holds; the window is a small multiple of it.
//! - A cycle of rounds first sends more (`UP`), then less (`DOWN`), then
//!   cruises. If sending more delivered more, it keeps going up.
//! - Loss that stays when sending less is not caused by this sender, so the
//!   window makes up for it. Loss that goes away when sending less is
//!   congestion: it isn't made up for, and the window settles at the rate
//!   that gets through.
//! - A growing round-trip time means a queue: the window shrinks to what the
//!   path holds.
//!
//! Only the window is controlled; acknowledgements clock the sending. The
//! QUIC library's pacer saves up at most 2-10 ms of sending between timer
//! ticks, but Windows timers tick every ~15 ms. A controller that follows
//! the delivery rate reads the lost ticks as a slower path and spirals down
//! (the library's BBR ends at 40 KB/s on a clean 6 MB/s link this way), so
//! the pacer gets `PACING_ROOM` times the real rate and only splits bursts.
//! On short paths (LAN, loopback) Cubic decides.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use noq_proto::congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig};
use noq_proto::RttEstimator;

/// Below this round-trip time Cubic decides.
const SHORT_PATH: Duration = Duration::from_millis(10);
/// Delivery-rate samples kept, in round trips (a bit over one cycle).
const BW_ROUNDS: usize = 10;
const UP: f64 = 1.5;
const DOWN: f64 = 0.9;
const CRUISE: f64 = 1.25;
const CYCLE: [f64; 8] = [UP, DOWN, CRUISE, CRUISE, CRUISE, CRUISE, CRUISE, CRUISE];
/// Most while a queue shows. All of these are above what the path holds on
/// paper: acknowledgements arrive up to ~40 ms late (delayed ACKs, timers).
const QUEUED: f64 = 1.1;
/// A round that raised the rate by this much keeps going up.
const GREW: f64 = 1.1;
/// Packets needed for one loss sample, and how many samples are kept.
const LOSS_PACKETS: u64 = 60;
const LOSS_SAMPLES: usize = 10;
/// Most loss the window makes up for.
const MAX_LOSS: f64 = 0.4;
/// The lowest round-trip time is measured again after this long.
const RTT_SPAN: Duration = Duration::from_secs(10);
/// Pacer rate as a multiple of window / round trip: 2 ms at this rate cover
/// a whole ~15 ms timer tick with some room.
const PACING_ROOM: f64 = 12.0;
const MIN_PACKETS: u64 = 10;
const INITIAL_PACKETS: u64 = 32;
const MAX_WINDOW: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct SteadyConfig;

impl ControllerFactory for SteadyConfig {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Steady::new(now, mtu))
    }
}

#[derive(Debug)]
struct Steady {
    cubic: Box<dyn Controller>,
    mtu: u64,
    window: u64,
    startup: bool,
    /// Startup rounds in a row without a clearly higher rate.
    flat: u32,
    phase: usize,

    /// The round ends when a packet sent after its start is acknowledged.
    round_end: u64,
    round_start: Instant,
    largest_sent: u64,
    acked: u64,
    /// The app had nothing to send at some point in this round.
    app_limited: bool,

    rates: VecDeque<f64>,
    /// Highest rate before the current round's sample.
    prev_bw: f64,

    loss: VecDeque<f64>,
    loss_acked: u64,
    loss_lost: u64,

    /// Lowest round-trip time in this and the previous half span.
    rtt_low: [Option<Duration>; 2],
    rtt_since: Instant,
    srtt: Duration,
}

impl Clone for Steady {
    fn clone(&self) -> Self {
        Steady {
            cubic: self.cubic.clone_box(),
            rates: self.rates.clone(),
            loss: self.loss.clone(),
            ..*self
        }
    }
}

impl Steady {
    fn new(now: Instant, mtu: u16) -> Self {
        Steady {
            cubic: Arc::new(CubicConfig::default()).build(now, mtu),
            mtu: mtu as u64,
            window: INITIAL_PACKETS * mtu as u64,
            startup: true,
            flat: 0,
            phase: 2,
            round_end: 0,
            round_start: now,
            largest_sent: 0,
            acked: 0,
            app_limited: false,
            rates: VecDeque::new(),
            prev_bw: 0.0,
            loss: VecDeque::new(),
            loss_acked: 0,
            loss_lost: 0,
            rtt_low: [None, None],
            rtt_since: now,
            srtt: Duration::ZERO,
        }
    }

    fn base_rtt(&self) -> Option<Duration> {
        self.rtt_low.iter().flatten().min().copied()
    }

    fn short_path(&self) -> bool {
        self.base_rtt().is_some_and(|r| r < SHORT_PATH)
    }

    fn bw(&self) -> f64 {
        self.rates.iter().copied().fold(0.0, f64::max)
    }

    /// Loss that is there whatever this sender does.
    fn path_loss(&self) -> f64 {
        self.loss.iter().copied().reduce(f64::min).unwrap_or(0.0).min(MAX_LOSS)
    }

    fn queued(&self) -> bool {
        self.base_rtt().is_some_and(|b| self.srtt > b + (b / 4).max(Duration::from_millis(40)))
    }

    fn note_rtt(&mut self, now: Instant, rtt: Duration) {
        if now.duration_since(self.rtt_since) >= RTT_SPAN / 2 {
            self.rtt_low = [None, self.rtt_low[0]];
            self.rtt_since = now;
        }
        self.rtt_low[0] = Some(self.rtt_low[0].map_or(rtt, |r| r.min(rtt)));
    }

    fn end_round(&mut self, now: Instant) {
        let dt = now.duration_since(self.round_start).as_secs_f64();
        let limited = self.app_limited;
        if dt > 0.0 && self.acked > 0 {
            let rate = self.acked as f64 / dt;
            self.prev_bw = self.bw();
            // With nothing to send, a sample can only show that the path is
            // faster than thought, never slower.
            if !limited || rate > self.prev_bw {
                self.rates.push_back(rate);
                while self.rates.len() > BW_ROUNDS {
                    self.rates.pop_front();
                }
            }
            if self.loss_acked + self.loss_lost >= LOSS_PACKETS * self.mtu {
                self.loss.push_back(self.loss_lost as f64 / (self.loss_acked + self.loss_lost) as f64);
                while self.loss.len() > LOSS_SAMPLES {
                    self.loss.pop_front();
                }
                (self.loss_acked, self.loss_lost) = (0, 0);
            }
            if self.startup {
                self.startup_round(limited);
            } else {
                let grew = rate >= self.prev_bw * GREW;
                // The effect of a round's window shows one round later.
                if !(grew && !limited && self.phase <= 1 && !self.queued()) {
                    self.phase = (self.phase + 1) % CYCLE.len();
                } else {
                    self.phase = 0;
                }
            }
        }
        self.round_start = now;
        self.round_end = self.largest_sent + 1;
        self.acked = 0;
        self.app_limited = false;
        self.set_window();
    }

    fn startup_round(&mut self, limited: bool) {
        if limited {
            return;
        }
        if self.bw() >= self.prev_bw * 1.25 {
            self.flat = 0;
        } else {
            self.flat += 1;
        }
        if self.flat >= 3 || self.queued() {
            self.startup = false;
            self.phase = 1;
        }
    }

    fn set_window(&mut self) {
        let Some(base) = self.base_rtt() else { return };
        if self.startup || self.rates.is_empty() {
            return;
        }
        let gain = if self.queued() { CYCLE[self.phase].min(QUEUED) } else { CYCLE[self.phase] };
        let w = self.bw() * base.as_secs_f64() * gain / (1.0 - self.path_loss());
        // A few packets on top, so rounding never holds a slow path down.
        self.window = (w as u64 + 3 * self.mtu).clamp(MIN_PACKETS * self.mtu, MAX_WINDOW);
    }
}

impl Controller for Steady {
    fn on_sent(&mut self, now: Instant, bytes: u64, largest_pn: u64) {
        self.cubic.on_sent(now, bytes, largest_pn);
        self.largest_sent = self.largest_sent.max(largest_pn);
    }

    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.cubic.on_packet_sent(now, bytes, pn);
        self.largest_sent = self.largest_sent.max(pn);
    }

    fn on_cwnd_limited(&mut self) {
        self.cubic.on_cwnd_limited();
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, pn: u64, app_limited: bool, rtt: &RttEstimator) {
        self.cubic.on_ack(now, sent, bytes, pn, app_limited, rtt);
        self.srtt = rtt.get();
        self.note_rtt(now, now.saturating_duration_since(sent));
        self.acked += bytes;
        self.loss_acked += bytes;
        self.app_limited |= app_limited;
        if self.startup && !app_limited {
            self.window = (self.window + bytes).min(MAX_WINDOW);
        }
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_acked: Option<u64>) {
        self.cubic.on_end_acks(now, in_flight, app_limited, largest_acked);
        self.app_limited |= app_limited;
        if largest_acked.is_some_and(|pn| pn >= self.round_end) {
            self.end_round(now);
        }
    }

    fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, is_ecn: bool, lost: u64, largest_lost: u64) {
        self.cubic.on_congestion_event(now, sent, persistent, is_ecn, lost, largest_lost);
        self.loss_lost += lost;
        if persistent && !self.startup {
            // Nothing got through for a while: the path may have changed.
            // Measure it again, from half the window.
            self.window = (self.window / 2).max(MIN_PACKETS * self.mtu);
            self.rates.clear();
            self.loss.clear();
            self.startup = true;
            self.flat = 0;
        }
    }

    fn on_packet_lost(&mut self, lost_bytes: u16, pn: u64, now: Instant) {
        self.cubic.on_packet_lost(lost_bytes, pn, now);
    }

    fn on_spurious_congestion_event(&mut self) {
        self.cubic.on_spurious_congestion_event();
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.cubic.on_mtu_update(new_mtu);
        self.mtu = new_mtu as u64;
        self.window = self.window.max(MIN_PACKETS * self.mtu);
    }

    fn on_ack_frequency_update(&mut self, threshold: u64, max_ack_delay: Duration) {
        self.cubic.on_ack_frequency_update(threshold, max_ack_delay);
    }

    fn window(&self) -> u64 {
        if self.short_path() {
            self.cubic.window()
        } else {
            self.window
        }
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = ControllerMetrics::default();
        m.congestion_window = self.window();
        if !self.short_path() && !self.srtt.is_zero() {
            m.pacing_rate = Some((self.window as f64 / self.srtt.as_secs_f64() * PACING_ROOM) as u64);
            m.bandwidth_estimate = Some((self.bw() * 8.0) as u64);
        }
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        INITIAL_PACKETS * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
