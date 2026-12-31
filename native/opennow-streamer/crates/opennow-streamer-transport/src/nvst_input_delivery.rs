use opennow_streamer_protocol::text_input::UnicodeText;
use std::collections::VecDeque;

use crate::nvst_budget::{TEXT_BATCH_GUARD, WriteClass};
use crate::nvst_input::{
    MotionSource, NvstEncodedInput, NvstInputCodec, NvstInputCodecError, NvstInputHeldState,
    NvstInputWrite, text_batch_fits, unicode_text_messages,
};

const PENDING_INPUT_MESSAGES: usize = 256;
const PENDING_INPUT_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) enum NvstInputDeliveryError {
    Encoding(NvstInputCodecError),
    Exhausted,
    Closed,
}

#[derive(Default)]
pub(crate) struct NvstInputDelivery {
    held: NvstInputHeldState,
    pending: VecDeque<PendingInput>,
    pending_messages: usize,
    pending_bytes: usize,
    pending_text_messages: usize,
    pending_text_bytes: usize,
    deferred_writes: u64,
    dropped_motion: u64,
    merged_motion: u64,
}

enum PendingInput {
    Discrete(NvstEncodedInput),
    Text {
        reservation: UnicodeText,
        messages: VecDeque<NvstEncodedInput>,
    },
}

impl PendingInput {
    fn motion_source(&self) -> Option<MotionSource> {
        match self {
            Self::Discrete(message) => message.motion_source(),
            Self::Text { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NvstInputDeliverySnapshot {
    pub(crate) pending_messages: usize,
    pub(crate) pending_bytes: usize,
    pub(crate) pending_text_messages: usize,
    pub(crate) pending_text_bytes: usize,
    pub(crate) deferred_writes: u64,
    pub(crate) dropped_motion: u64,
    pub(crate) merged_motion: u64,
}

impl NvstInputDelivery {
    pub(crate) fn take_neutral_input(&mut self, timestamp_us: u64) -> Vec<NvstEncodedInput> {
        std::mem::take(self).held.neutralize(timestamp_us)
    }

    pub(crate) fn snapshot(&self) -> NvstInputDeliverySnapshot {
        NvstInputDeliverySnapshot {
            pending_messages: self.pending_messages,
            pending_bytes: self.pending_bytes,
            pending_text_messages: self.pending_text_messages,
            pending_text_bytes: self.pending_text_bytes,
            deferred_writes: self.deferred_writes,
            dropped_motion: self.dropped_motion,
            merged_motion: self.merged_motion,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// HID reports leave on their own path and need to wait only for keys, buttons and text.
    pub(crate) fn holds_only_motion(&self) -> bool {
        self.pending
            .iter()
            .all(|entry| entry.motion_source().is_some())
    }

    /// Forgets unsent plain states of controllers that now report through HID. Sent after the
    /// server was told they left, they would bring the plain controller back.
    pub(crate) fn retire_gamepads(&mut self, slots: u16) {
        let (messages, bytes) = (&mut self.pending_messages, &mut self.pending_bytes);
        self.pending.retain(|entry| match entry {
            PendingInput::Discrete(message)
                if matches!(message.motion_source(), Some(MotionSource::Gamepad(slot)) if slots & (1 << slot) != 0) =>
            {
                *messages -= 1;
                *bytes -= message.bytes.len();
                false
            }
            _ => true,
        });
    }

    pub(crate) fn submit(
        &mut self,
        codec: &mut NvstInputCodec,
        bytes: &[u8],
        timestamp_us: u64,
        mut send: impl FnMut(&NvstEncodedInput, WriteClass) -> NvstInputWrite,
    ) -> Result<(), NvstInputDeliveryError> {
        self.flush(&mut send)?;
        let previous_codec = codec.clone();
        let messages = match codec.encode(bytes, timestamp_us) {
            Ok(messages) => messages,
            Err(error) => {
                *codec = previous_codec;
                return Err(NvstInputDeliveryError::Encoding(error));
            }
        };
        // Motion merges or is dropped when the queue is full. Losing it must not end the session.
        if messages
            .iter()
            .any(|message| message.motion_source().is_none())
        {
            let bytes = messages.iter().map(|message| message.bytes.len()).sum();
            if self.is_full(messages.len(), bytes) {
                *codec = previous_codec;
                return Err(NvstInputDeliveryError::Exhausted);
            }
        }
        for message in messages {
            self.enqueue(message);
        }
        self.flush(send)
    }

    fn is_full(&self, messages: usize, bytes: usize) -> bool {
        self.pending_messages.saturating_add(messages) > PENDING_INPUT_MESSAGES
            || self.pending_bytes.saturating_add(bytes) > PENDING_INPUT_BYTES
    }

    /// Queues a message behind everything captured before it. Motion first tries to merge into
    /// waiting motion, but never past a key, button or other discrete input.
    fn enqueue(&mut self, message: NvstEncodedInput) {
        if let Some(source) = message.motion_source() {
            let last = self
                .pending
                .iter_mut()
                .rev()
                .map_while(|entry| match entry {
                    PendingInput::Discrete(waiting) => {
                        waiting.motion_source().map(|other| (other, waiting))
                    }
                    PendingInput::Text { .. } => None,
                })
                .find(|(other, _)| *other == source);
            if let Some((_, waiting)) = last
                && waiting.merge_motion(&message)
            {
                self.merged_motion = self.merged_motion.saturating_add(1);
                return;
            }
            if self.is_full(1, message.bytes.len()) {
                let waiting = self
                    .pending
                    .iter_mut()
                    .rev()
                    .find(|entry| entry.motion_source() == Some(source));
                match (source, waiting) {
                    (MotionSource::Mouse, _) => {}
                    // A lost release would stay pressed, so the newest state always survives. With
                    // none to replace it is queued anyway: at most one extra per controller.
                    (MotionSource::Gamepad(_), Some(waiting)) => {
                        *waiting = PendingInput::Discrete(message);
                    }
                    (MotionSource::Gamepad(_), None) => return self.push(message),
                }
                self.dropped_motion = self.dropped_motion.saturating_add(1);
                return;
            }
        }
        self.push(message);
    }

    fn push(&mut self, message: NvstEncodedInput) {
        self.pending_bytes += message.bytes.len();
        self.pending_messages += 1;
        self.pending.push_back(PendingInput::Discrete(message));
    }

    pub(crate) fn submit_text(
        &mut self,
        text: UnicodeText,
        timestamp_us: u64,
        mut send: impl FnMut(&NvstEncodedInput, WriteClass) -> NvstInputWrite,
    ) -> Result<(), NvstInputDeliveryError> {
        self.flush(&mut send)?;
        if text.is_cancelled() {
            return Ok(());
        }
        if self.pending_text_messages != 0 {
            return Err(NvstInputDeliveryError::Exhausted);
        }
        let messages = unicode_text_messages(&text, timestamp_us);
        let bytes = messages.iter().map(|message| message.bytes.len()).sum();
        if !text_batch_fits(0, bytes, TEXT_BATCH_GUARD) {
            return Err(NvstInputDeliveryError::Exhausted);
        }
        self.pending_text_messages = messages.len();
        self.pending_text_bytes = bytes;
        self.pending.push_back(PendingInput::Text {
            reservation: text,
            messages: messages.into(),
        });
        self.flush(send)
    }

    pub(crate) fn flush(
        &mut self,
        mut send: impl FnMut(&NvstEncodedInput, WriteClass) -> NvstInputWrite,
    ) -> Result<(), NvstInputDeliveryError> {
        // A key or button takes the motion captured before it along, so that motion neither delays
        // it nor moves where a click lands. Only motion with nothing discrete behind it is limited.
        let motion_tail = self
            .pending
            .iter()
            .rev()
            .take_while(|entry| entry.motion_source().is_some())
            .count();
        loop {
            let class = if self.pending.len() > motion_tail {
                WriteClass::Normal
            } else {
                WriteClass::Motion
            };
            let Some(pending) = self.pending.front_mut() else {
                return Ok(());
            };
            if let PendingInput::Text { reservation, .. } = pending
                && reservation.is_cancelled()
            {
                self.pending_text_messages = 0;
                self.pending_text_bytes = 0;
                self.pending.pop_front();
                continue;
            }
            let message = match pending {
                PendingInput::Discrete(message) => message,
                PendingInput::Text { messages, .. } => {
                    messages.front().expect("pending text message")
                }
            };
            match send(message, class) {
                NvstInputWrite::Sent => {
                    self.held.record_sent(message);
                    match pending {
                        PendingInput::Discrete(message) => {
                            self.pending_bytes -= message.bytes.len();
                            self.pending_messages -= 1;
                            self.pending.pop_front();
                        }
                        PendingInput::Text { messages, .. } => {
                            self.pending_text_bytes -=
                                messages.pop_front().expect("sent text message").bytes.len();
                            self.pending_text_messages -= 1;
                            if messages.is_empty() {
                                self.pending.pop_front();
                            }
                        }
                    }
                }
                NvstInputWrite::Deferred => {
                    self.deferred_writes = self.deferred_writes.saturating_add(1);
                    return Ok(());
                }
                NvstInputWrite::Closed => return Err(NvstInputDeliveryError::Closed),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(pressed: bool) -> Vec<u8> {
        let mut bytes = vec![0; 18];
        bytes[..4].copy_from_slice(&(if pressed { 3_u32 } else { 4_u32 }).to_le_bytes());
        bytes
    }

    fn motion(x: i16, y: i16, timestamp: u64) -> Vec<u8> {
        let mut bytes = vec![0; 22];
        bytes[..4].copy_from_slice(&7_u32.to_le_bytes());
        bytes[4..6].copy_from_slice(&x.to_be_bytes());
        bytes[6..8].copy_from_slice(&y.to_be_bytes());
        bytes[14..].copy_from_slice(&timestamp.to_be_bytes());
        bytes
    }

    fn absolute(x: u16, width: u16) -> Vec<u8> {
        let mut bytes = vec![0; 26];
        bytes[..4].copy_from_slice(&5_u32.to_le_bytes());
        bytes[4..6].copy_from_slice(&x.to_be_bytes());
        bytes[10..12].copy_from_slice(&width.to_be_bytes());
        bytes
    }

    fn gamepad(slot: u16, buttons: u16, stick: i16) -> Vec<u8> {
        let mut bytes = vec![0; 38];
        bytes[..4].copy_from_slice(&12_u32.to_le_bytes());
        bytes[6..8].copy_from_slice(&slot.to_le_bytes());
        bytes[8..10].copy_from_slice(&0x0303_u16.to_le_bytes());
        bytes[12..14].copy_from_slice(&buttons.to_le_bytes());
        bytes[16..18].copy_from_slice(&stick.to_le_bytes());
        bytes
    }

    /// Submits `packets` while nothing can be sent, then returns what goes out and at which budget.
    fn held(
        delivery: &mut NvstInputDelivery,
        codec: &mut NvstInputCodec,
        packets: &[Vec<u8>],
    ) -> Vec<(NvstEncodedInput, WriteClass)> {
        for packet in packets {
            delivery
                .submit(codec, packet, 1, |_, _| NvstInputWrite::Deferred)
                .unwrap();
        }
        let mut sent = Vec::new();
        delivery
            .flush(|message, class| {
                sent.push((message.clone(), class));
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!((delivery.pending_messages, delivery.pending_bytes), (0, 0));
        sent
    }

    fn connected_codec() -> NvstInputCodec {
        let mut codec = NvstInputCodec::default();
        codec.encode(&gamepad(0, 0, 0), 1).unwrap();
        codec
    }

    #[test]
    fn held_relative_motion_adds_up_and_keeps_the_newest_timestamp() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let sent = held(
            &mut delivery,
            &mut codec,
            &[motion(5, -3, 10), motion(-7, -4, 20), motion(1, 1, 30)],
        );
        let expected = codec.encode(&motion(-1, -6, 30), 1).unwrap().remove(0);
        assert_eq!(sent, [(expected, WriteClass::Motion)]);
        assert_eq!(delivery.snapshot().merged_motion, 2);
        assert_eq!(delivery.snapshot().dropped_motion, 0);

        let sent = held(
            &mut delivery,
            &mut codec,
            &[motion(i16::MAX, 0, 1), motion(1, 0, 2), motion(2, 0, 3)],
        );
        let expected = [motion(i16::MAX, 0, 1), motion(3, 0, 3)].map(|packet| {
            (
                codec.encode(&packet, 1).unwrap().remove(0),
                WriteClass::Motion,
            )
        });
        assert_eq!(sent, expected);
    }

    #[test]
    fn held_absolute_motion_is_replaced_but_never_moves_past_relative_motion() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let sent = held(
            &mut delivery,
            &mut codec,
            &[
                absolute(1, 100),
                absolute(2, 100),
                absolute(3, 200),
                motion(5, 0, 1),
                absolute(4, 200),
            ],
        );
        let expected = [
            absolute(2, 100),
            absolute(3, 200),
            motion(5, 0, 1),
            absolute(4, 200),
        ]
        .map(|packet| {
            (
                codec.encode(&packet, 1).unwrap().remove(0),
                WriteClass::Motion,
            )
        });
        assert_eq!(sent, expected);
    }

    #[test]
    fn held_gamepad_state_is_replaced_unless_a_button_changed() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = connected_codec();
        let mut expected = codec.clone();
        let packets = [
            gamepad(0, 0, 1),
            gamepad(1, 0, 10),
            gamepad(0, 0, 2),
            gamepad(0, 0x1000, 3),
            gamepad(0, 0, 4),
            gamepad(0, 0, 5),
            gamepad(1, 0, 11),
        ];
        let encoded: Vec<_> = packets
            .iter()
            .map(|packet| expected.encode(packet, 1).unwrap().remove(0))
            .collect();
        let sent: Vec<_> = held(&mut delivery, &mut codec, &packets)
            .into_iter()
            .map(|(message, _)| message)
            .collect();
        // The press and release of pad 0 both survive, and every state keeps its own sequence number.
        assert_eq!(sent, [2, 6, 3, 5].map(|index| encoded[index].clone()));
    }

    #[test]
    fn a_key_takes_earlier_motion_along_and_later_motion_stays_limited_behind_it() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let packets = [
            motion(1, 0, 1),
            motion(2, 0, 2),
            key(true),
            motion(4, 0, 3),
            motion(8, 0, 4),
        ];
        let sent = held(&mut delivery, &mut codec, &packets);
        let expected = [
            (motion(3, 0, 2), WriteClass::Normal),
            (key(true), WriteClass::Normal),
            (motion(12, 0, 4), WriteClass::Motion),
        ]
        .map(|(packet, class)| (codec.encode(&packet, 1).unwrap().remove(0), class));
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_full_queue_drops_motion_but_keeps_the_newest_state_of_every_controller() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = connected_codec();
        let mut packets = vec![gamepad(0, 0x1000, 0)];
        packets.resize(PENDING_INPUT_MESSAGES, key(false));
        packets.extend([
            motion(1, 0, 1),
            gamepad(0, 0, 7),
            gamepad(1, 0x2000, 8),
            gamepad(1, 0, 9),
        ]);
        let sent = held(&mut delivery, &mut codec, &packets);
        assert_eq!(sent.len(), PENDING_INPUT_MESSAGES + 1);
        assert_eq!(delivery.snapshot().dropped_motion, 3);
        for (index, stick) in [(0, 7_i16), (PENDING_INPUT_MESSAGES, 9)] {
            let report = &sent[index].0.bytes[20..];
            assert_eq!(report[12..14], [0, 0], "released");
            assert_eq!(report[16..18], stick.to_le_bytes());
        }
    }

    #[test]
    fn retired_controllers_lose_only_their_own_unsent_states() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = connected_codec();
        for (packet, only_motion) in [
            (gamepad(0, 0, 1), true),
            (key(true), false),
            (gamepad(1, 0, 2), false),
        ] {
            delivery
                .submit(&mut codec, &packet, 1, |_, _| NvstInputWrite::Deferred)
                .unwrap();
            assert_eq!(delivery.holds_only_motion(), only_motion);
        }
        delivery.retire_gamepads(0b01);
        let sent = held(&mut delivery, &mut codec, &[]);
        let sources: Vec<_> = sent
            .iter()
            .map(|(message, _)| message.motion_source())
            .collect();
        assert_eq!(sources, [None, Some(MotionSource::Gamepad(1))]);
    }

    #[test]
    fn unsent_gamepad_state_is_not_neutralized_as_if_the_server_knew_it() {
        let mut delivery = NvstInputDelivery::default();
        delivery
            .submit(&mut connected_codec(), &gamepad(0, 0x1000, 1), 1, |_, _| {
                NvstInputWrite::Deferred
            })
            .unwrap();
        assert!(delivery.take_neutral_input(1).is_empty());
        assert!(delivery.is_empty());
    }

    #[test]
    fn shutdown_neutralizes_sent_gamepad_state_over_reliable_control() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let mut gamepad = vec![0; 38];
        gamepad[..4].copy_from_slice(&12_u32.to_le_bytes());
        gamepad[8..10].copy_from_slice(&1_u16.to_le_bytes());
        gamepad[12..14].copy_from_slice(&1_u16.to_le_bytes());
        delivery
            .submit(&mut codec, &gamepad, 0, |_, _| NvstInputWrite::Sent)
            .unwrap();
        let neutral = delivery.take_neutral_input(42);
        assert_eq!(neutral.len(), 2);
        assert!(
            neutral
                .iter()
                .all(|message| message.route == crate::nvst_input::NvstInputRoute::ControlReliable)
        );
        assert_eq!(neutral[0].bytes[13], 0x22);
        assert_eq!(&neutral[0].bytes[26..38], &[0; 12]);
        assert_eq!(&neutral[1].bytes[22..24], &[0; 2]);
        assert!(delivery.take_neutral_input(42).is_empty());
    }

    #[test]
    fn neutralization_uses_successful_writes_not_deferred_releases_or_presses() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let mut press = key(true);
        press[4..6].copy_from_slice(&65_u16.to_be_bytes());
        let mut release = press.clone();
        release[..4].copy_from_slice(&4_u32.to_le_bytes());
        delivery
            .submit(&mut codec, &press, 0, |_, _| NvstInputWrite::Sent)
            .unwrap();
        delivery
            .submit(&mut codec, &release, 0, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(
            delivery.take_neutral_input(0),
            codec.encode(&release, 0).unwrap()
        );
        assert!(delivery.is_empty());
        assert!(delivery.take_neutral_input(0).is_empty());
        delivery
            .submit(&mut codec, &press, 0, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        assert!(delivery.take_neutral_input(0).is_empty());
        delivery
            .submit(&mut codec, &press, 0, |_, _| NvstInputWrite::Sent)
            .unwrap();
        delivery
            .submit(&mut codec, &release, 0, |_, _| NvstInputWrite::Sent)
            .unwrap();
        assert!(delivery.take_neutral_input(0).is_empty());
    }

    #[test]
    fn releases_wait_behind_deferred_presses_and_successful_prefixes_are_not_replayed() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let press = key(true);
        let release = key(false);
        let mut expected = codec.clone().encode(&press, 1).unwrap();
        expected.extend(codec.clone().encode(&release, 2).unwrap());
        delivery
            .submit(&mut codec, &press, 1, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        delivery
            .submit(&mut codec, &release, 2, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(delivery.pending.len(), 2);
        let mut delivered = Vec::new();
        delivery
            .flush(|message, _| {
                if delivered.is_empty() {
                    delivered.push(message.clone());
                    NvstInputWrite::Sent
                } else {
                    NvstInputWrite::Deferred
                }
            })
            .unwrap();
        assert_eq!(delivery.pending.len(), 1);
        delivery
            .flush(|message, _| {
                delivered.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        delivery
            .flush(|_, _| panic!("delivered input must not be retried"))
            .unwrap();
        assert_eq!(delivered, expected);
        assert_eq!(delivery.pending_bytes, 0);
    }

    #[test]
    fn repeated_rejections_keep_streaming_until_the_bounded_queue_is_exhausted() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        for _ in 0..PENDING_INPUT_MESSAGES {
            delivery
                .submit(&mut codec, &key(false), 1, |_, _| NvstInputWrite::Deferred)
                .unwrap();
        }
        assert!(matches!(
            delivery.submit(&mut codec, &key(false), 1, |_, _| NvstInputWrite::Deferred),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(delivery.pending.len(), PENDING_INPUT_MESSAGES);
        assert!(delivery.pending_bytes <= PENDING_INPUT_BYTES);
    }

    #[test]
    fn encoded_batch_admission_is_atomic_and_rejected_codec_state_is_restored() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        for _ in 0..PENDING_INPUT_MESSAGES - 1 {
            delivery
                .submit(&mut codec, &key(false), 1, |_, _| NvstInputWrite::Deferred)
                .unwrap();
        }
        let mut gamepad = vec![0; 38];
        gamepad[..4].copy_from_slice(&12_u32.to_le_bytes());
        gamepad[8..10].copy_from_slice(&1_u16.to_le_bytes());
        let expected = codec.clone().encode(&gamepad, 1).unwrap();
        assert_eq!(expected.len(), 2);
        assert!(matches!(
            delivery.submit(&mut codec, &gamepad, 1, |_, _| NvstInputWrite::Deferred),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(delivery.pending.len(), PENDING_INPUT_MESSAGES - 1);
        assert_eq!(codec.encode(&gamepad, 1).unwrap(), expected);
    }

    #[test]
    fn byte_capacity_rejects_a_batch_before_any_write() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        delivery
            .pending
            .push_back(PendingInput::Discrete(NvstEncodedInput {
                route: crate::nvst_input::NvstInputRoute::ControlReliable,
                bytes: vec![0; PENDING_INPUT_BYTES - 1],
                meaningful: false,
            }));
        delivery.pending_messages = 1;
        delivery.pending_bytes = PENDING_INPUT_BYTES - 1;
        let mut writes = 0;
        assert!(matches!(
            delivery.submit(&mut codec, &key(false), 1, |message, _| {
                writes += 1;
                assert_eq!(message.bytes.len(), PENDING_INPUT_BYTES - 1);
                NvstInputWrite::Deferred
            }),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(writes, 1);
        assert_eq!(delivery.pending.len(), 1);
        assert_eq!(delivery.pending_bytes, PENDING_INPUT_BYTES - 1);
    }

    #[test]
    fn motion_neither_accumulates_nor_overtakes_pending_discrete_input() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        delivery
            .submit(&mut codec, &key(true), 1, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        for _ in 0..1000 {
            delivery
                .submit(&mut codec, &motion(1, 0, 1), 1, |message, _| {
                    assert_eq!(
                        message.route,
                        crate::nvst_input::NvstInputRoute::ControlReliable
                    );
                    NvstInputWrite::Deferred
                })
                .unwrap();
        }
        assert_eq!(delivery.pending.len(), 2);
    }

    #[test]
    fn pending_release_reports_a_closed_transport_instead_of_retrying_forever() {
        let mut delivery = NvstInputDelivery::default();
        delivery
            .submit(&mut NvstInputCodec::default(), &key(false), 1, |_, _| {
                NvstInputWrite::Deferred
            })
            .unwrap();
        assert!(matches!(
            delivery.flush(|_, _| NvstInputWrite::Closed),
            Err(NvstInputDeliveryError::Closed)
        ));
        assert_eq!(delivery.pending.len(), 1);
    }

    #[test]
    fn diagnostics_track_pending_bytes_deferrals_and_merged_motion_without_resetting_history() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let packet = key(false);
        let bytes = codec.clone().encode(&packet, 1).unwrap()[0].bytes.len();
        delivery
            .submit(&mut codec, &packet, 1, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(
            delivery.snapshot(),
            NvstInputDeliverySnapshot {
                pending_messages: 1,
                pending_bytes: bytes,
                pending_text_messages: 0,
                pending_text_bytes: 0,
                deferred_writes: 1,
                dropped_motion: 0,
                merged_motion: 0,
            }
        );
        let move_bytes = codec.encode(&motion(1, 0, 1), 1).unwrap()[0].bytes.len();
        for _ in 0..2 {
            delivery
                .submit(&mut codec, &motion(1, 0, 1), 1, |_, _| {
                    NvstInputWrite::Deferred
                })
                .unwrap();
        }
        // Each submission retries the waiting key before and after it queues the move.
        let waiting = NvstInputDeliverySnapshot {
            pending_messages: 2,
            pending_bytes: bytes + move_bytes,
            pending_text_messages: 0,
            pending_text_bytes: 0,
            deferred_writes: 5,
            dropped_motion: 0,
            merged_motion: 1,
        };
        assert_eq!(delivery.snapshot(), waiting);
        delivery.flush(|_, _| NvstInputWrite::Sent).unwrap();
        assert_eq!(
            delivery.snapshot(),
            NvstInputDeliverySnapshot {
                pending_messages: 0,
                pending_bytes: 0,
                ..waiting
            }
        );
    }

    #[test]
    fn diagnostic_counters_saturate_under_prolonged_pressure() {
        let mut delivery = NvstInputDelivery {
            deferred_writes: u64::MAX,
            dropped_motion: u64::MAX,
            merged_motion: u64::MAX,
            ..NvstInputDelivery::default()
        };
        let mut codec = NvstInputCodec::default();
        let mut packets = vec![motion(1, 0, 1), motion(1, 0, 2)];
        packets.resize(PENDING_INPUT_MESSAGES + 1, key(false));
        packets.push(motion(1, 0, 3));
        held(&mut delivery, &mut codec, &packets);
        assert_eq!(delivery.snapshot().deferred_writes, u64::MAX);
        assert_eq!(delivery.snapshot().dropped_motion, u64::MAX);
        assert_eq!(delivery.snapshot().merged_motion, u64::MAX);
    }

    #[test]
    fn paste_waits_behind_deferred_press_and_before_subsequent_release() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let slot = opennow_streamer_protocol::text_input::TextInputSlot::default();
        let text = slot.submit("café 世界".as_bytes()).unwrap();
        let mut expected = codec.clone().encode(&key(true), 1).unwrap();
        expected.extend(unicode_text_messages(&text, 2));
        expected.extend(codec.clone().encode(&key(false), 3).unwrap());
        delivery
            .submit(&mut codec, &key(true), 1, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        delivery
            .submit_text(text, 2, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        delivery
            .submit(&mut codec, &key(false), 3, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(delivery.snapshot().pending_messages, 2);
        assert_eq!(delivery.snapshot().pending_text_messages, 1);
        let mut sent = Vec::new();
        delivery
            .flush(|message, _| {
                sent.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!(sent, expected);
        assert!(delivery.is_empty());
        assert_eq!(delivery.snapshot().pending_bytes, 0);
        assert_eq!(delivery.snapshot().pending_text_bytes, 0);
    }

    #[test]
    fn partial_paste_keeps_single_flight_reservation_and_never_replays_sent_prefix() {
        let mut delivery = NvstInputDelivery::default();
        let slot = opennow_streamer_protocol::text_input::TextInputSlot::default();
        let text = slot.submit("é世界🦫\r\n".repeat(400).as_bytes()).unwrap();
        let expected = unicode_text_messages(&text, 7);
        assert!(expected.len() > 2);
        let mut sent = Vec::new();
        delivery
            .submit_text(text, 7, |message, _| {
                if sent.is_empty() {
                    sent.push(message.clone());
                    NvstInputWrite::Sent
                } else {
                    NvstInputWrite::Deferred
                }
            })
            .unwrap();
        assert!(matches!(
            slot.submit(b"next"),
            Err(opennow_streamer_protocol::text_input::TextInputError::Busy)
        ));
        assert_eq!(
            delivery.snapshot().pending_text_messages,
            expected.len() - 1
        );
        delivery
            .flush(|message, _| {
                sent.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!(sent, expected);
        assert_eq!(delivery.snapshot().pending_text_messages, 0);
        assert!(slot.submit(b"next").is_ok());
    }

    #[test]
    fn cancellation_discards_remaining_text_without_discarding_key_releases() {
        let mut delivery = NvstInputDelivery::default();
        let mut codec = NvstInputCodec::default();
        let slot = opennow_streamer_protocol::text_input::TextInputSlot::default();
        let text = slot.submit(b"paste").unwrap();
        let mut expected = codec.clone().encode(&key(true), 1).unwrap();
        expected.extend(codec.clone().encode(&key(false), 3).unwrap());
        delivery
            .submit(&mut codec, &key(true), 1, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        delivery
            .submit_text(text, 2, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        delivery
            .submit(&mut codec, &key(false), 3, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        slot.cancel();
        let mut sent = Vec::new();
        delivery
            .flush(|message, _| {
                sent.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!(sent, expected);
        assert_eq!(delivery.snapshot().pending_text_bytes, 0);
        assert_eq!(delivery.snapshot().pending_text_messages, 0);
        assert!(slot.submit(b"next").is_ok());
    }

    #[test]
    fn maximum_paste_is_bounded_and_survives_a_full_sctp_normal_budget() {
        let mut delivery = NvstInputDelivery::default();
        let slot = opennow_streamer_protocol::text_input::TextInputSlot::default();
        let text = slot
            .submit(&vec![
                b'a';
                opennow_streamer_protocol::text_input::MAX_TEXT_BYTES
            ])
            .unwrap();
        let expected = unicode_text_messages(&text, 9);
        let total: usize = expected.iter().map(|message| message.bytes.len()).sum();
        assert!(total > crate::nvst_budget::NORMAL_BUDGET);
        assert!(total <= TEXT_BATCH_GUARD);
        delivery
            .submit_text(text, 9, |_, _| NvstInputWrite::Deferred)
            .unwrap();
        assert_eq!(delivery.snapshot().pending_text_bytes, total);
        let mut budget = crate::nvst_budget::NORMAL_BUDGET;
        let mut sent = Vec::new();
        delivery
            .flush(|message, _| {
                if message.bytes.len() > budget {
                    return NvstInputWrite::Deferred;
                }
                budget -= message.bytes.len();
                sent.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        assert!(!delivery.is_empty());
        delivery
            .flush(|message, _| {
                sent.push(message.clone());
                NvstInputWrite::Sent
            })
            .unwrap();
        assert_eq!(sent, expected);
        assert!(delivery.is_empty());
    }

    #[test]
    fn only_one_bounded_paste_batch_can_wait_at_a_time() {
        let mut delivery = NvstInputDelivery::default();
        let first = opennow_streamer_protocol::text_input::TextInputSlot::default();
        let second = opennow_streamer_protocol::text_input::TextInputSlot::default();
        delivery
            .submit_text(first.submit(b"first").unwrap(), 1, |_, _| {
                NvstInputWrite::Deferred
            })
            .unwrap();
        let snapshot = delivery.snapshot();
        assert!(matches!(
            delivery.submit_text(second.submit(b"second").unwrap(), 2, |_, _| {
                NvstInputWrite::Deferred
            }),
            Err(NvstInputDeliveryError::Exhausted)
        ));
        assert_eq!(
            delivery.snapshot().pending_text_messages,
            snapshot.pending_text_messages
        );
        assert_eq!(
            delivery.snapshot().pending_text_bytes,
            snapshot.pending_text_bytes
        );
        assert!(second.submit(b"retry").is_ok());
    }
}
