use crate::protocol::AUDIO_FLAG_END_OF_TURN;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::time::Instant;

/// Duration of a single downlink Opus frame (480 samples at 24 kHz).
pub const FRAME_DURATION_MS: u32 = 20;
/// Minimum adaptive target playout delay (2 frames).
pub const MIN_TARGET_DELAY_MS: u32 = 40;
/// Maximum adaptive target playout delay (10 frames).
pub const MAX_TARGET_DELAY_MS: u32 = 200;
/// Maximum number of packets held in the reorder queue.
pub const MAX_BUFFERED_PACKETS: usize = 32;
/// Maximum consecutive PLC frames emitted before falling back to silence.
pub const MAX_CONSECUTIVE_PLC_FRAMES: u32 = 5;

/// Compares two wrapping `u32` sequence numbers using signed difference arithmetic.
#[inline]
pub fn seq_cmp(a: u32, b: u32) -> Ordering {
    (a.wrapping_sub(b) as i32).cmp(&0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitterPop {
    Decode(Vec<u8>),
    DecodeFec(Vec<u8>),
    Plc,
    Silence,
    EndOfTurn,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JitterStats {
    pub jitter_ms: f64,
    pub target_delay_ms: u32,
    pub buffered_frames: usize,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_dropped_late: u64,
    pub packets_dropped_overflow: u64,
    pub plc_frames: u64,
    pub fec_recovered: u64,
}

#[derive(Debug, Clone)]
struct JitterPacket {
    seq: u32,
    flags: u8,
    payload: Vec<u8>,
}

/// Adaptive reorder and jitter buffer for 20 ms downlink Opus audio frames.
#[derive(Debug)]
pub struct AdaptiveJitterBuffer {
    packets: VecDeque<JitterPacket>,
    playing: bool,
    next_seq: Option<u32>,
    consecutive_plc: u32,
    pending_end_of_turn: bool,
    created_at: Instant,
    last_arrival_ms: Option<u64>,
    last_timestamp_ms: Option<u32>,
    jitter_ms: f64,
    target_delay_ms: u32,
    packets_received: u64,
    packets_lost: u64,
    packets_dropped_late: u64,
    packets_dropped_overflow: u64,
    plc_frames: u64,
    fec_recovered: u64,
}

impl Default for AdaptiveJitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl AdaptiveJitterBuffer {
    pub fn new() -> Self {
        Self {
            packets: VecDeque::with_capacity(MAX_BUFFERED_PACKETS + 1),
            playing: false,
            next_seq: None,
            consecutive_plc: 0,
            pending_end_of_turn: false,
            created_at: Instant::now(),
            last_arrival_ms: None,
            last_timestamp_ms: None,
            jitter_ms: 0.0,
            target_delay_ms: MIN_TARGET_DELAY_MS,
            packets_received: 0,
            packets_lost: 0,
            packets_dropped_late: 0,
            packets_dropped_overflow: 0,
            plc_frames: 0,
            fec_recovered: 0,
        }
    }

    /// Inserts an incoming audio frame using the buffer's monotonic arrival clock.
    pub fn push(&mut self, seq: u32, timestamp_ms: u32, flags: u8, payload: Vec<u8>) {
        let arrival_ms = self.created_at.elapsed().as_millis() as u64;
        self.push_at(seq, timestamp_ms, flags, payload, arrival_ms);
    }

    /// Inserts an incoming audio frame with an explicit arrival timestamp in milliseconds.
    pub fn push_at(
        &mut self,
        seq: u32,
        timestamp_ms: u32,
        flags: u8,
        payload: Vec<u8>,
        arrival_ms: u64,
    ) {
        self.packets_received += 1;

        if let Some(expected) = self.next_seq
            && seq_cmp(seq, expected) == Ordering::Less
        {
            self.packets_dropped_late += 1;
            return;
        }

        let insert_idx = match self.packets.binary_search_by(|pkt| seq_cmp(pkt.seq, seq)) {
            Ok(_) => {
                self.packets_dropped_late += 1;
                return;
            }
            Err(idx) => idx,
        };

        self.update_jitter(timestamp_ms, arrival_ms);

        self.packets.insert(
            insert_idx,
            JitterPacket {
                seq,
                flags,
                payload,
            },
        );

        if self.packets.len() > MAX_BUFFERED_PACKETS
            && let Some(dropped) = self.packets.pop_front()
        {
            self.packets_dropped_overflow += 1;
            if let Some(expected) = self.next_seq
                && seq_cmp(expected, dropped.seq) != Ordering::Greater
            {
                self.next_seq = Some(dropped.seq.wrapping_add(1));
            }
        }
    }

    /// Pops the next 20 ms playout action for the audio decoder loop.
    pub fn pop(&mut self) -> JitterPop {
        if !self.playing {
            let Some(first_seq) = self.packets.front().map(|pkt| pkt.seq) else {
                return JitterPop::Silence;
            };
            if self.packets.len() < self.target_frames() && !self.has_end_of_turn_queued() {
                return JitterPop::Silence;
            }
            self.playing = true;
            self.next_seq = Some(first_seq);
            self.consecutive_plc = 0;
        }

        if self.pending_end_of_turn {
            self.reset_stream_state();
            return JitterPop::EndOfTurn;
        }

        let Some(expected) = self.next_seq else {
            self.reset_stream_state();
            return JitterPop::Silence;
        };

        while self
            .packets
            .front()
            .is_some_and(|pkt| seq_cmp(pkt.seq, expected) == Ordering::Less)
        {
            self.packets.pop_front();
        }

        if self.packets.front().is_some_and(|pkt| pkt.seq == expected)
            && let Some(pkt) = self.packets.pop_front()
        {
            self.consecutive_plc = 0;
            self.next_seq = Some(expected.wrapping_add(1));

            let is_eot = (pkt.flags & AUDIO_FLAG_END_OF_TURN) != 0;
            if is_eot && pkt.payload.is_empty() {
                self.reset_stream_state();
                return JitterPop::EndOfTurn;
            }
            if is_eot {
                self.pending_end_of_turn = true;
            }
            return JitterPop::Decode(pkt.payload);
        }

        if self.consecutive_plc < MAX_CONSECUTIVE_PLC_FRAMES {
            let fec_seq = expected.wrapping_add(1);
            if let Some(next_pkt) = self.packets.front()
                && next_pkt.seq == fec_seq
                && !next_pkt.payload.is_empty()
            {
                let fec_payload = next_pkt.payload.clone();
                self.fec_recovered += 1;
                self.packets_lost += 1;
                self.next_seq = Some(fec_seq);
                return JitterPop::DecodeFec(fec_payload);
            }

            self.plc_frames += 1;
            self.packets_lost += 1;
            self.consecutive_plc += 1;
            self.next_seq = Some(expected.wrapping_add(1));
            return JitterPop::Plc;
        }

        self.reset_stream_state();
        JitterPop::Silence
    }

    /// Resets queued packets, playout state, jitter estimator, and counters.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn stats(&self) -> JitterStats {
        JitterStats {
            jitter_ms: self.jitter_ms,
            target_delay_ms: self.target_delay_ms,
            buffered_frames: self.packets.len(),
            packets_received: self.packets_received,
            packets_lost: self.packets_lost,
            packets_dropped_late: self.packets_dropped_late,
            packets_dropped_overflow: self.packets_dropped_overflow,
            plc_frames: self.plc_frames,
            fec_recovered: self.fec_recovered,
        }
    }

    fn target_frames(&self) -> usize {
        (self.target_delay_ms / FRAME_DURATION_MS) as usize
    }

    fn has_end_of_turn_queued(&self) -> bool {
        self.packets
            .iter()
            .any(|pkt| (pkt.flags & AUDIO_FLAG_END_OF_TURN) != 0)
    }

    fn reset_stream_state(&mut self) {
        self.playing = false;
        self.next_seq = None;
        self.consecutive_plc = 0;
        self.pending_end_of_turn = false;
        self.last_arrival_ms = None;
        self.last_timestamp_ms = None;
    }

    fn update_jitter(&mut self, timestamp_ms: u32, arrival_ms: u64) {
        if let (Some(last_arrival_ms), Some(last_timestamp_ms)) =
            (self.last_arrival_ms, self.last_timestamp_ms)
        {
            let arrival_delta_ms = i128::from(arrival_ms) - i128::from(last_arrival_ms);
            let timestamp_delta_ms =
                i128::from(timestamp_ms.wrapping_sub(last_timestamp_ms) as i32);
            let transit_diff_ms = (arrival_delta_ms - timestamp_delta_ms).unsigned_abs() as f64;
            self.jitter_ms += (transit_diff_ms - self.jitter_ms) / 16.0;
            self.update_target_delay();
        }
        self.last_arrival_ms = Some(arrival_ms);
        self.last_timestamp_ms = Some(timestamp_ms);
    }

    fn update_target_delay(&mut self) {
        let desired_ms = (f64::from(FRAME_DURATION_MS) + 4.0 * self.jitter_ms).clamp(
            f64::from(MIN_TARGET_DELAY_MS),
            f64::from(MAX_TARGET_DELAY_MS),
        );
        let frames = (desired_ms / f64::from(FRAME_DURATION_MS)).ceil() as u32;
        self.target_delay_ms =
            (frames * FRAME_DURATION_MS).clamp(MIN_TARGET_DELAY_MS, MAX_TARGET_DELAY_MS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u8) -> Vec<u8> {
        vec![id, id.wrapping_add(1), id.wrapping_add(2)]
    }

    #[test]
    fn seq_cmp_handles_wraparound() {
        assert_eq!(seq_cmp(0, 0), Ordering::Equal);
        assert_eq!(seq_cmp(1, 2), Ordering::Less);
        assert_eq!(seq_cmp(2, 1), Ordering::Greater);
        assert_eq!(seq_cmp(u32::MAX, 0), Ordering::Less);
        assert_eq!(seq_cmp(0, u32::MAX), Ordering::Greater);
        assert_eq!(seq_cmp(u32::MAX - 2, 3), Ordering::Less);
        assert_eq!(seq_cmp(3, u32::MAX - 2), Ordering::Greater);
    }

    #[test]
    fn in_order_waits_for_prebuffer_then_decodes() {
        let mut jb = AdaptiveJitterBuffer::new();
        assert_eq!(jb.pop(), JitterPop::Silence);

        // Default target delay is 40 ms (2 frames), so 1 frame remains in Silence.
        jb.push_at(0, 0, 0, frame(0), 1000);
        assert_eq!(jb.stats().buffered_frames, 1);
        assert_eq!(jb.pop(), JitterPop::Silence);

        // Second frame satisfies prebuffer threshold.
        jb.push_at(1, 20, 0, frame(1), 1020);
        jb.push_at(2, 40, 0, frame(2), 1040);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(1)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(2)));

        let stats = jb.stats();
        assert_eq!(stats.packets_received, 3);
        assert_eq!(stats.packets_lost, 0);
        assert_eq!(stats.packets_dropped_late, 0);
        assert_eq!(stats.packets_dropped_overflow, 0);
        assert_eq!(stats.buffered_frames, 0);
        assert!(stats.jitter_ms.abs() < f64::EPSILON);
        assert_eq!(stats.target_delay_ms, MIN_TARGET_DELAY_MS);
    }

    #[test]
    fn reorders_out_of_order_packets_before_and_during_playout() {
        let mut jb = AdaptiveJitterBuffer::new();

        // Out-of-order arrival during prebuffering.
        jb.push_at(2, 40, 0, frame(2), 1000);
        assert_eq!(jb.pop(), JitterPop::Silence);
        jb.push_at(0, 0, 0, frame(0), 1010);
        jb.push_at(1, 20, 0, frame(1), 1020);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));

        // Out-of-order arrival during active playout before seq 3 is needed.
        jb.push_at(4, 80, 0, frame(4), 1050);
        jb.push_at(3, 60, 0, frame(3), 1060);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(1)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(2)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(3)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(4)));
        assert_eq!(jb.stats().packets_lost, 0);
        assert_eq!(jb.stats().packets_dropped_late, 0);
    }

    #[test]
    fn wraparound_across_u32_max_preserves_order_fec_and_late_drop() {
        let mut jb = AdaptiveJitterBuffer::new();
        let start = u32::MAX - 2;

        // Push out-of-order across u32::MAX -> 0..5, omitting seq 1 to verify FEC across wrap.
        let arrivals: [(u32, u32, u8, u64); 7] = [
            (start.wrapping_add(1), 20, 1, 1020),
            (start, 0, 0, 1000),
            (start.wrapping_add(3), 60, 3, 1060),  // seq 0
            (start.wrapping_add(2), 40, 2, 1040),  // seq u32::MAX
            (start.wrapping_add(5), 100, 5, 1100), // seq 2 (seq 1 missing)
            (start.wrapping_add(6), 120, 6, 1120), // seq 3
            (start.wrapping_add(7), 140, 7, 1140), // seq 4
        ];
        for (seq, ts, id, arrival) in arrivals {
            jb.push_at(seq, ts, 0, frame(id), arrival);
        }

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0))); // u32::MAX - 2
        assert_eq!(jb.pop(), JitterPop::Decode(frame(1))); // u32::MAX - 1
        assert_eq!(jb.pop(), JitterPop::Decode(frame(2))); // u32::MAX
        assert_eq!(jb.pop(), JitterPop::Decode(frame(3))); // 0

        // Late packet from before wraparound is rejected.
        jb.push_at(u32::MAX, 40, 0, frame(99), 1150);
        assert_eq!(jb.stats().packets_dropped_late, 1);

        // seq 1 is missing, seq 2 is present -> DecodeFec(frame(5)) then Decode(frame(5)).
        assert_eq!(jb.pop(), JitterPop::DecodeFec(frame(5)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(5))); // 2
        assert_eq!(jb.pop(), JitterPop::Decode(frame(6))); // 3
        assert_eq!(jb.pop(), JitterPop::Decode(frame(7))); // 4

        let stats = jb.stats();
        assert_eq!(stats.fec_recovered, 1);
        assert_eq!(stats.packets_lost, 1);
        assert_eq!(stats.plc_frames, 0);
    }

    #[test]
    fn single_packet_loss_uses_fec_then_decodes_next_packet() {
        let mut jb = AdaptiveJitterBuffer::new();
        jb.push_at(0, 0, 0, frame(0), 1000);
        jb.push_at(1, 20, 0, frame(1), 1020);
        // seq 2 is lost
        jb.push_at(3, 60, 0, frame(3), 1060);
        jb.push_at(4, 80, 0, frame(4), 1080);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(1)));
        assert_eq!(jb.pop(), JitterPop::DecodeFec(frame(3)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(3)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(4)));

        let stats = jb.stats();
        assert_eq!(stats.fec_recovered, 1);
        assert_eq!(stats.packets_lost, 1);
        assert_eq!(stats.plc_frames, 0);
    }

    #[test]
    fn burst_loss_caps_plc_at_five_then_enters_silence_and_prebuffers() {
        let mut jb = AdaptiveJitterBuffer::new();
        jb.push_at(0, 0, 0, frame(0), 1000);
        jb.push_at(1, 20, 0, frame(1), 1020);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(1)));

        for _ in 0..MAX_CONSECUTIVE_PLC_FRAMES {
            assert_eq!(jb.pop(), JitterPop::Plc);
        }
        // Sixth missing pop transitions to Silence and re-enters prebuffering.
        assert_eq!(jb.pop(), JitterPop::Silence);
        assert_eq!(jb.pop(), JitterPop::Silence);

        let stats = jb.stats();
        assert_eq!(stats.plc_frames, u64::from(MAX_CONSECUTIVE_PLC_FRAMES));
        assert_eq!(stats.packets_lost, u64::from(MAX_CONSECUTIVE_PLC_FRAMES));

        // Resuming stream must prebuffer again (1 frame stays Silence, 2nd resumes).
        jb.push_at(20, 400, 0, frame(20), 2000);
        assert_eq!(jb.pop(), JitterPop::Silence);
        jb.push_at(21, 420, 0, frame(21), 2020);
        assert_eq!(jb.pop(), JitterPop::Decode(frame(20)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(21)));
    }

    #[test]
    fn end_of_turn_handles_empty_and_non_empty_payloads() {
        let mut jb = AdaptiveJitterBuffer::new();

        // Non-empty EOT payload: decode audio first, emit EndOfTurn on next pop.
        jb.push_at(0, 0, 0, frame(0), 1000);
        jb.push_at(1, 20, AUDIO_FLAG_END_OF_TURN, frame(1), 1020);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(1)));
        assert_eq!(jb.pop(), JitterPop::EndOfTurn);
        assert_eq!(jb.pop(), JitterPop::Silence);

        // Next turn with empty EOT payload: emit EndOfTurn immediately on that packet.
        jb.push_at(2, 1000, 0, frame(2), 5000);
        jb.push_at(3, 1020, AUDIO_FLAG_END_OF_TURN, Vec::new(), 5020);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(2)));
        assert_eq!(jb.pop(), JitterPop::EndOfTurn);
        assert_eq!(jb.pop(), JitterPop::Silence);
    }

    #[test]
    fn short_utterance_releases_immediately_on_end_of_turn() {
        let mut jb = AdaptiveJitterBuffer::new();

        // Single non-empty packet (< 2-frame prebuffer) with END_OF_TURN must not stall.
        jb.push_at(0, 0, AUDIO_FLAG_END_OF_TURN, frame(7), 1000);
        assert_eq!(jb.pop(), JitterPop::Decode(frame(7)));
        assert_eq!(jb.pop(), JitterPop::EndOfTurn);
        assert_eq!(jb.pop(), JitterPop::Silence);

        // Single empty END_OF_TURN marker also releases immediately.
        jb.push_at(1, 20, AUDIO_FLAG_END_OF_TURN, Vec::new(), 1100);
        assert_eq!(jb.pop(), JitterPop::EndOfTurn);
        assert_eq!(jb.pop(), JitterPop::Silence);
    }

    #[test]
    fn drops_duplicate_and_late_packets() {
        let mut jb = AdaptiveJitterBuffer::new();
        jb.push_at(0, 0, 0, frame(0), 1000);
        jb.push_at(1, 20, 0, frame(1), 1020);
        // Duplicate while queued.
        jb.push_at(1, 20, 0, frame(99), 1025);
        assert_eq!(jb.stats().buffered_frames, 2);
        assert_eq!(jb.stats().packets_dropped_late, 1);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));

        // Late packet after seq 0 was already played.
        jb.push_at(0, 0, 0, frame(88), 1040);
        assert_eq!(jb.stats().packets_dropped_late, 2);

        assert_eq!(jb.pop(), JitterPop::Decode(frame(1)));
        assert_eq!(jb.stats().packets_received, 4);
    }

    #[test]
    fn enforces_max_buffered_packets_overflow_bound() {
        let mut jb = AdaptiveJitterBuffer::new();
        for seq in 0..40u32 {
            jb.push_at(
                seq,
                seq * FRAME_DURATION_MS,
                0,
                frame(seq as u8),
                1000 + u64::from(seq * FRAME_DURATION_MS),
            );
        }

        let stats = jb.stats();
        assert_eq!(stats.buffered_frames, MAX_BUFFERED_PACKETS);
        assert_eq!(stats.packets_received, 40);
        assert_eq!(stats.packets_dropped_overflow, 8);

        // Oldest 8 packets (0..8) were evicted; freshest 32 (8..40) play in order.
        for seq in 8..40u32 {
            assert_eq!(jb.pop(), JitterPop::Decode(frame(seq as u8)));
        }
        assert_eq!(jb.stats().buffered_frames, 0);

        // Active playout overflow advances next_seq past evicted frames without spurious PLC.
        jb.reset();
        jb.push_at(0, 0, 0, frame(0), 1000);
        jb.push_at(1, 20, 0, frame(1), 1020);
        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));

        for seq in 2..36u32 {
            jb.push_at(
                seq,
                seq * FRAME_DURATION_MS,
                0,
                frame(seq as u8),
                1000 + u64::from(seq * FRAME_DURATION_MS),
            );
        }
        assert_eq!(jb.stats().buffered_frames, MAX_BUFFERED_PACKETS);
        assert_eq!(jb.stats().packets_dropped_overflow, 3);
        assert_eq!(jb.pop(), JitterPop::Decode(frame(4)));
        assert_eq!(jb.stats().plc_frames, 0);
    }

    #[test]
    fn ewma_jitter_adapts_target_delay_within_bounds() {
        let mut jb = AdaptiveJitterBuffer::new();
        assert_eq!(jb.stats().target_delay_ms, MIN_TARGET_DELAY_MS);

        // Inject severe periodic arrival stalls to drive jitter and target delay up to the cap.
        let mut arrival_ms = 1000u64;
        let mut saw_intermediate = false;
        for seq in 0..80u32 {
            if seq > 0 && seq.is_multiple_of(4) {
                arrival_ms += 300;
            }
            jb.push_at(
                seq,
                seq * FRAME_DURATION_MS,
                0,
                frame(seq as u8),
                arrival_ms,
            );
            let target = jb.stats().target_delay_ms;
            assert!((MIN_TARGET_DELAY_MS..=MAX_TARGET_DELAY_MS).contains(&target));
            assert!(target.is_multiple_of(FRAME_DURATION_MS));
            if target != MIN_TARGET_DELAY_MS && target != MAX_TARGET_DELAY_MS {
                saw_intermediate = true;
            }
        }

        let peak_stats = jb.stats();
        assert!(saw_intermediate);
        assert!(peak_stats.jitter_ms > 20.0);
        assert_eq!(peak_stats.target_delay_ms, MAX_TARGET_DELAY_MS);

        // Feed steady 20 ms arrivals so jitter decays back down to MIN_TARGET_DELAY_MS.
        for seq in 80..220u32 {
            arrival_ms += u64::from(FRAME_DURATION_MS);
            jb.push_at(
                seq,
                seq * FRAME_DURATION_MS,
                0,
                frame(seq as u8),
                arrival_ms,
            );
        }

        let settled = jb.stats();
        assert!(settled.jitter_ms < 2.0);
        assert_eq!(settled.target_delay_ms, MIN_TARGET_DELAY_MS);
    }

    #[test]
    fn reset_clears_state_stats_and_allows_seq_zero() {
        let mut jb = AdaptiveJitterBuffer::new();
        jb.push(0, 0, 0, frame(0));
        jb.push(1, 20, 0, frame(1));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(0)));

        jb.reset();
        let stats = jb.stats();
        assert_eq!(stats.buffered_frames, 0);
        assert_eq!(stats.packets_received, 0);
        assert_eq!(stats.packets_lost, 0);
        assert_eq!(stats.packets_dropped_late, 0);
        assert_eq!(stats.packets_dropped_overflow, 0);
        assert_eq!(stats.plc_frames, 0);
        assert_eq!(stats.fec_recovered, 0);
        assert!(stats.jitter_ms.abs() < f64::EPSILON);
        assert_eq!(stats.target_delay_ms, MIN_TARGET_DELAY_MS);
        assert_eq!(jb.pop(), JitterPop::Silence);

        // Fresh sequence starting at 0 is accepted after reset.
        jb.push_at(0, 0, 0, frame(10), 2000);
        jb.push_at(1, 20, 0, frame(11), 2020);
        assert_eq!(jb.pop(), JitterPop::Decode(frame(10)));
        assert_eq!(jb.pop(), JitterPop::Decode(frame(11)));
    }
}
