//! Measures how long input waits before it reaches the server, on a simulated link with a virtual
//! clock: the real encoder, delivery queue, data channels and SCTP/DTLS stack, no sockets or sleeps.
//!
//! The far end stands in for the NVIDIA server. It acknowledges every second packet, which matches
//! one inbound packet per two outbound ones in recorded sessions.
use super::tests::budget_tests::connect_bundle_pair;
use super::*;
use std::collections::VecDeque;
use std::ops::Range;
use str0m::net::Receive;

/// Frames are acknowledged for a while before the player moves, so that the round trip is known.
const WARM_UP_MS: u64 = 2_000;
const LOAD_MS: u64 = 5_000;
const DRAIN_MS: u64 = 2_000;
/// Frame acknowledgements share the channel with mouse motion.
const FRAME_ACK_BYTES: usize = 32;
/// How much a congested uplink buffers before it drops packets.
const UPLINK_QUEUE_MS: u64 = 200;

#[derive(Clone)]
struct Case {
    name: &'static str,
    seed: u64,
    rtt_ms: u64,
    loss: f64,
    outage: Range<u64>,
    /// Bytes per millisecond the uplink carries.
    uplink_rate: Option<u64>,
    /// Limits: milliseconds a key may wait at the 95th percentile, the longest pause between two
    /// mouse moves, and mouse counts lost out of 5000.
    key_p95_ms: u64,
    freeze_ms: u64,
    lost_counts: i64,
}

#[derive(Default)]
struct Pipe {
    packets: VecDeque<(u64, Vec<u8>)>,
}

impl Pipe {
    /// Extra delay from jitter holds the packets behind it back too, as a router queue does.
    fn push(&mut self, arrives_ms: u64, packet: Vec<u8>) {
        let last = self.packets.back().map_or(0, |(arrival, _)| *arrival);
        self.packets.push_back((arrives_ms.max(last), packet));
    }

    fn pop(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        self.packets
            .front()
            .is_some_and(|(arrival, _)| *arrival <= now_ms)
            .then(|| self.packets.pop_front().unwrap().1)
    }
}

#[derive(Default)]
struct Outcome {
    /// Capture time of every key event, in order of arrival.
    keys: Vec<u64>,
    /// Milliseconds a key event spent beyond the one-way delay of the link.
    key_late_ms: Vec<u64>,
    /// When the last mouse move arrived, and the longest wait for the next one while the mouse moved.
    motion_at_ms: u64,
    freeze_ms: u64,
    mouse_counts: i64,
    /// Newest gamepad state that arrived. Late resends of older ones do not count.
    gamepad_us: u64,
}

fn receive(rtc: &mut Rtc, to_server: bool, now: Instant, packet: &[u8]) {
    let client = "192.0.2.1:1000".parse().unwrap();
    let server = "192.0.2.2:2000".parse().unwrap();
    let (source, destination) = if to_server {
        (client, server)
    } else {
        (server, client)
    };
    rtc.handle_input(Input::Receive(
        now,
        Receive {
            proto: RtcProtocol::Udp,
            source,
            destination,
            contents: packet.try_into().unwrap(),
        },
    ))
    .unwrap();
}

fn poll(rtc: &mut Rtc, mut transmit: impl FnMut(Vec<u8>), mut data: impl FnMut(&[u8])) {
    loop {
        match rtc.poll_output().unwrap() {
            Output::Timeout(_) => break,
            Output::Transmit(packet) => transmit(packet.contents.to_vec()),
            Output::Event(str0m::Event::ChannelData(message)) => data(&message.data),
            Output::Event(_) => {}
        }
    }
}

fn key_packet(pressed: bool, timestamp_us: u64) -> Vec<u8> {
    let mut packet = vec![0; 18];
    packet[..4].copy_from_slice(&(if pressed { 3_u32 } else { 4 }).to_le_bytes());
    packet[4..6].copy_from_slice(&0x57_u16.to_be_bytes());
    packet[10..].copy_from_slice(&timestamp_us.to_be_bytes());
    packet
}

fn motion_packet(timestamp_us: u64) -> Vec<u8> {
    let mut packet = vec![0; 22];
    packet[..4].copy_from_slice(&7_u32.to_le_bytes());
    packet[4..6].copy_from_slice(&1_i16.to_be_bytes());
    packet[14..].copy_from_slice(&timestamp_us.to_be_bytes());
    packet
}

fn gamepad_packet(stick: i16, timestamp_us: u64) -> Vec<u8> {
    let mut packet = vec![0; 38];
    packet[..4].copy_from_slice(&12_u32.to_le_bytes());
    packet[4..6].copy_from_slice(&26_u16.to_le_bytes());
    packet[8..10].copy_from_slice(&1_u16.to_le_bytes());
    packet[10..12].copy_from_slice(&20_u16.to_le_bytes());
    packet[16..18].copy_from_slice(&stick.to_le_bytes());
    packet[30..].copy_from_slice(&timestamp_us.to_le_bytes());
    packet
}

impl Outcome {
    fn record(&mut self, bytes: &[u8], load_ms: u64, one_way_ms: u64) {
        let kind = match u16::from_le_bytes([bytes[0], bytes[1]]) {
            0x0206 => bytes[16],
            0x020d if bytes[13] == 0x26 => 12,
            _ => return,
        };
        let captured_us = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
        match kind {
            3 | 4 => {
                self.keys.push(captured_us);
                self.key_late_ms
                    .push(load_ms.saturating_sub(captured_us / 1000 + one_way_ms));
            }
            7 => {
                if self.mouse_counts != 0 && load_ms < LOAD_MS {
                    self.freeze_ms = self.freeze_ms.max(load_ms - self.motion_at_ms);
                }
                self.motion_at_ms = load_ms;
                self.mouse_counts += i64::from(i16::from_be_bytes([bytes[20], bytes[21]]));
            }
            12 => self.gamepad_us = self.gamepad_us.max(captured_us),
            _ => {}
        }
    }
}

/// A 1000 Hz mouse, a 250 Hz gamepad, ten key taps a second and 60 frame acknowledgements.
fn run(case: &Case) -> Outcome {
    let (mut client, mut server, channels, _) = connect_bundle_pair();
    let start = Instant::now();
    let mut random = fastrand::Rng::with_seed(case.seed);
    let mut codec = NvstInputCodec::default();
    let mut delivery = NvstInputDelivery::default();
    let (mut up, mut down) = (Pipe::default(), Pipe::default());
    let mut uplink_free_us = 0;
    let mut outcome = Outcome::default();
    let one_way_ms = case.rtt_ms / 2;
    for ms in 0..WARM_UP_MS + LOAD_MS + DRAIN_MS {
        let now = start + Duration::from_millis(ms);
        let load_ms = ms.saturating_sub(WARM_UP_MS);
        let loading = ms >= WARM_UP_MS && load_ms < LOAD_MS;
        let link_down = loading && case.outage.contains(&load_ms);
        let mut arrival = |packet: &[u8]| {
            // Only the DTLS packets draw from the seed, so that ICE checks cannot move the losses.
            let lossy = case.loss > 0.0 && loading && looks_like_dtls(packet);
            let lost = lossy && random.f64() < case.loss;
            let jitter_ms = if lossy { random.u64(0..=5) } else { 0 };
            (!lost && !link_down).then_some(ms + one_way_ms + jitter_ms)
        };

        let mut to_client = Vec::new();
        let mut deliver = |bytes: &[u8]| outcome.record(bytes, load_ms, one_way_ms);
        while let Some(packet) = up.pop(ms) {
            receive(&mut server, true, now, &packet);
            poll(&mut server, |packet| to_client.push(packet), &mut deliver);
        }
        server.handle_input(Input::Timeout(now)).unwrap();
        poll(&mut server, |packet| to_client.push(packet), &mut deliver);
        for packet in to_client {
            if let Some(arrives) = arrival(&packet) {
                down.push(arrives, packet);
            }
        }

        let mut to_server = Vec::new();
        while let Some(packet) = down.pop(ms) {
            receive(&mut client, false, now, &packet);
            poll(&mut client, |packet| to_server.push(packet), |_| {});
        }
        client.handle_input(Input::Timeout(now)).unwrap();
        if loading {
            let captured_us = load_ms * 1000;
            let mut packets = vec![motion_packet(captured_us)];
            if load_ms % 4 == 0 {
                packets.push(gamepad_packet(load_ms as i16, captured_us));
            }
            if load_ms % 50 == 7 {
                packets.push(key_packet(load_ms % 100 == 7, captured_us));
            }
            for packet in packets {
                delivery
                    .submit(&mut codec, &packet, captured_us, |message, class| {
                        channels.send_encoded(&mut client, message, class)
                    })
                    .expect("input must survive a bad link");
            }
        }
        if ms % 17 == 0 && ms > case.rtt_ms * 2 && ms < WARM_UP_MS + LOAD_MS {
            channels.send_partial_control(&mut client, &[0; FRAME_ACK_BYTES]);
        }
        delivery
            .flush(|message, class| channels.send_encoded(&mut client, message, class))
            .unwrap();
        poll(&mut client, |packet| to_server.push(packet), |_| {});
        for packet in to_server {
            let mut queued_ms = 0;
            if let Some(rate) = case.uplink_rate {
                let starts_us = uplink_free_us.max(ms * 1000);
                queued_ms = starts_us / 1000 - ms;
                if queued_ms > UPLINK_QUEUE_MS {
                    continue;
                }
                uplink_free_us = starts_us + packet.len() as u64 * 1000 / rate;
            }
            if let Some(arrives) = arrival(&packet) {
                up.push(arrives + queued_ms, packet);
            }
        }
    }
    assert!(delivery.is_empty(), "{}: input is still held", case.name);
    outcome
}

fn cases() -> Vec<Case> {
    let base = Case {
        name: "congested uplink",
        seed: 0,
        rtt_ms: 60,
        loss: 0.0,
        outage: 0..0,
        uplink_rate: Some(64),
        key_p95_ms: 200,
        freeze_ms: 100,
        lost_counts: 0,
    };
    let clear = Case {
        uplink_rate: None,
        ..base.clone()
    };
    let mut cases = vec![
        base,
        Case {
            name: "150 ms outage",
            rtt_ms: 20,
            outage: 1_000..1_150,
            key_p95_ms: 300,
            freeze_ms: 450,
            ..clear.clone()
        },
        Case {
            name: "3.5 s outage",
            rtt_ms: 20,
            outage: 500..4_000,
            key_p95_ms: 4_500,
            freeze_ms: 4_500,
            // Motion that was already on its way expires after 300 ms.
            lost_counts: 300,
            ..clear.clone()
        },
    ];
    for seed in 2..=3 {
        cases.push(Case {
            name: "rtt 60 loss 1%",
            seed,
            loss: 0.01,
            freeze_ms: 150,
            lost_counts: 50,
            ..clear.clone()
        });
        cases.push(Case {
            name: "rtt 120 loss 2%",
            seed,
            rtt_ms: 120,
            loss: 0.02,
            key_p95_ms: 500,
            freeze_ms: 250,
            lost_counts: 50,
            ..clear.clone()
        });
    }
    cases
}

#[test]
fn input_stays_quick_and_complete_on_a_bad_link() {
    let results = std::thread::scope(|scope| {
        cases()
            .into_iter()
            .map(|case| scope.spawn(|| (run(&case), case)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut failures = Vec::new();
    for (mut outcome, case) in results {
        let Case { name, seed, .. } = case;
        assert_eq!(outcome.keys.len() as u64, LOAD_MS / 50, "{name}: keys");
        assert!(outcome.keys.is_sorted(), "{name}: keys out of order");
        assert_eq!(
            outcome.gamepad_us,
            (LOAD_MS - 4) * 1000,
            "{name}: last gamepad state"
        );
        outcome.key_late_ms.sort_unstable();
        let key_p95 = outcome.key_late_ms[outcome.key_late_ms.len() * 95 / 100];
        let lost = LOAD_MS as i64 - outcome.mouse_counts;
        let freeze = outcome.freeze_ms;
        let line =
            format!("{name} seed {seed}: key p95 {key_p95} ms, freeze {freeze} ms, lost {lost}");
        println!("{line}");
        if key_p95 > case.key_p95_ms || freeze > case.freeze_ms || lost > case.lost_counts {
            failures.push(line);
        }
    }
    assert!(failures.is_empty(), "too slow: {failures:#?}");
}

#[test]
fn a_lost_key_with_nothing_behind_it_is_resent_within_half_a_second() {
    let (mut client, mut server, channels, _) = connect_bundle_pair();
    let start = Instant::now();
    let (mut up, mut down) = (Pipe::default(), Pipe::default());
    let mut codec = NvstInputCodec::default();
    const LOST_AT_MS: u64 = 500;
    let resent_at_ms = (0..3_000).find(|&ms| {
        let now = start + Duration::from_millis(ms);
        while let Some(packet) = up.pop(ms) {
            receive(&mut server, true, now, &packet);
        }
        server.handle_input(Input::Timeout(now)).unwrap();
        poll(&mut server, |packet| down.push(ms + 10, packet), |_| {});
        while let Some(packet) = down.pop(ms) {
            receive(&mut client, false, now, &packet);
        }
        client.handle_input(Input::Timeout(now)).unwrap();
        if ms % 20 == 0 && ms <= LOST_AT_MS {
            let message = codec.encode(&key_packet(true, ms), ms).unwrap().remove(0);
            assert!(
                channels
                    .send_encoded(&mut client, &message, WriteClass::Normal)
                    .is_sent()
            );
        }
        let mut resent = false;
        poll(
            &mut client,
            |packet| {
                resent |= ms > LOST_AT_MS && looks_like_dtls(&packet);
                if ms < LOST_AT_MS {
                    up.push(ms + 10, packet);
                }
            },
            |_| {},
        );
        resent
    });
    let waited_ms = resent_at_ms.expect("the key must be resent") - LOST_AT_MS;
    assert!((300..=500).contains(&waited_ms), "waited {waited_ms} ms");
}

/// The player moves to a network with twice the delay halfway. Nothing tells the data channels.
#[test]
fn the_control_channels_measure_the_ping_across_a_change_of_network() {
    let (mut client, mut server, channels, _) = connect_bundle_pair();
    let start = Instant::now();
    let (mut up, mut down) = (Pipe::default(), Pipe::default());
    let feedback = NvstFeedbackState::default();
    for ms in 0..6_000 {
        let now = start + Duration::from_millis(ms);
        let one_way_ms = if ms < 3_000 { 30 } else { 60 };
        while let Some(packet) = up.pop(ms) {
            receive(&mut server, true, now, &packet);
        }
        server.handle_input(Input::Timeout(now)).unwrap();
        poll(
            &mut server,
            |packet| down.push(ms + one_way_ms, packet),
            |_| {},
        );
        while let Some(packet) = down.pop(ms) {
            receive(&mut client, false, now, &packet);
        }
        client.handle_input(Input::Timeout(now)).unwrap();
        if ms % 17 == 0 {
            channels.send_partial_control(&mut client, &[0; FRAME_ACK_BYTES]);
        }
        poll(
            &mut client,
            |packet| up.push(ms + one_way_ms, packet),
            |_| {},
        );
        if let Some((at, elapsed)) = client.sctp_round_trip() {
            feedback.publish_sctp_ping(at, elapsed);
        }
        let expected = match ms {
            1_000..3_000 => 60.0..80.0,
            4_500.. => 120.0..140.0,
            _ => continue,
        };
        let ping = feedback.sctp_ping_ms(now).unwrap();
        assert!(expected.contains(&ping), "{ping} ms after {ms} ms");
    }
    let silent = start + Duration::from_millis(6_000) + STREAM_PING_TIMEOUT;
    assert_eq!(feedback.sctp_ping_ms(silent), None);
    assert_eq!(
        feedback.ping_ms(start),
        None,
        "the exact sources stay apart"
    );
}
