use super::*;
use crate::nvst_server_control::{GAME_FPS_TIMEOUT, log_first_game_fps_report, read_game_fps};
use str0m::stats::{MediaIngressStats, PeerStats};

const PING_TIMEOUT: Duration = Duration::from_secs(5);

/// Game FPS from a server `stats_channel` report: `[3]` and a body, or a body alone. The body is a
/// version byte, three `f64` network figures, then the game FPS.
fn stats_channel_game_fps(bytes: &[u8]) -> Option<f64> {
    let body = match bytes {
        [3, body @ ..] => body,
        [4, ..] => bytes,
        _ => return None,
    };
    if *body.first()? < 4 {
        return None;
    }
    read_game_fps(body.get(25..)?)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TransportStats {
    pub ping_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub packet_loss_percent: Option<f64>,
    pub socket_receive_bytes: Option<u64>,
    /// The game's own frame rate as the server reports it, not the rate of received video.
    pub game_fps: Option<f64>,
}

pub(super) struct Stats {
    video_mid: Mid,
    video_clock_rate: Frequency,
    previous_responses: u64,
    ice_ping: Option<(Instant, Duration)>,
    game_fps: Option<(Instant, f64)>,
    game_fps_logged: bool,
    peer_loss: Option<f32>,
    video_loss: Option<f32>,
    latest: TransportStats,
}

impl Stats {
    pub(super) fn new(video_mid: Mid, video_clock_rate: Frequency) -> Self {
        Self {
            video_mid,
            video_clock_rate,
            previous_responses: 0,
            ice_ping: None,
            game_fps: None,
            game_fps_logged: false,
            peer_loss: None,
            video_loss: None,
            latest: TransportStats::default(),
        }
    }

    /// Kept for the next [`Self::peer`]. An event for each report could fill the event queue.
    pub(super) fn server_report(&mut self, bytes: &[u8], now: Instant) {
        let game_fps = stats_channel_game_fps(bytes);
        if !std::mem::replace(&mut self.game_fps_logged, true) {
            log_first_game_fps_report("stats_channel", game_fps, bytes);
        }
        if let Some(fps) = game_fps {
            self.game_fps = Some((now, fps));
        }
    }

    pub(super) fn peer(&mut self, stats: PeerStats) -> TransportStats {
        match stats.selected_candidate_pair {
            None => {
                self.previous_responses = 0;
                self.ice_ping = None;
            }
            Some(pair) if pair.responses_received != self.previous_responses => {
                self.previous_responses = pair.responses_received;
                self.ice_ping = pair
                    .current_round_trip_time
                    .map(|rtt| (stats.timestamp, rtt));
            }
            Some(_) => {}
        }
        self.latest.ping_ms = self
            .ice_ping
            .filter(|(at, _)| stats.timestamp.saturating_duration_since(*at) < PING_TIMEOUT)
            .map(|(_, rtt)| rtt.as_secs_f64() * 1_000.0);
        self.latest.game_fps = self
            .game_fps
            .filter(|(at, _)| stats.timestamp.saturating_duration_since(*at) < GAME_FPS_TIMEOUT)
            .map(|(_, fps)| fps);
        self.latest.socket_receive_bytes = Some(stats.peer_bytes_rx);
        self.peer_loss = stats.ingress_loss_fraction;
        self.latest.packet_loss_percent = self
            .video_loss
            .or(self.peer_loss)
            .map(|loss| f64::from(loss) * 100.0);
        self.latest
    }

    pub(super) fn media(&mut self, stats: MediaIngressStats) -> Option<TransportStats> {
        if stats.mid != self.video_mid {
            return None;
        }
        self.latest.jitter_ms =
            Some(f64::from(stats.jitter) * 1_000.0 / f64::from(self.video_clock_rate.get()));
        self.video_loss = stats.loss;
        self.latest.packet_loss_percent = self
            .video_loss
            .or(self.peer_loss)
            .map(|loss| f64::from(loss) * 100.0);
        Some(self.latest)
    }
}
