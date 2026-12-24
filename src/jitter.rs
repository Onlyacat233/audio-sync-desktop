//! 接收端抖动缓冲（对应 Android `sync/JitterBuffer.kt`）。
//!
//! - 按 seq 升序插入（真实播放顺序，UDP 乱序重排），同 seq 重复丢弃；
//! - 拒绝越界或单次跳变超限的 seq；容量 20ms 档 220 帧（5ms 档由会话配置为 800 帧），满则丢最旧；
//! - poll_due 按理想播放时刻（减提前解码量）取出；超过 80ms 迟到容差丢弃并计 late_drops；
//! - discard_expired 在 D 减小/快速对齐时丢弃过期帧（计 expired_drops，不计迟到）。

use crate::timeline::{ideal_play_us, DECODE_LEAD_US, MAX_LATE_US};

/// 合法 seq 上限。
pub const MAX_SEQ: i64 = 0x7FFF_FFFF;
/// 默认单次允许的 seq 跳变上限（500 帧 = 20ms 档 10s）。
pub const MAX_SEQ_JUMP: i64 = 500;

#[derive(Clone, Debug)]
pub struct Frame {
    pub seq: u32,
    pub capture_ts_us: i64,
    pub data: Vec<u8>,
    pub flags: u16,
    pub arrival_us: i64,
}

pub struct JitterBuffer {
    max_frames: usize,
    late_tolerance_us: i64,
    max_seq_jump: i64,
    frames: Vec<Frame>,
    max_removed_seq: i64,
    max_seen_seq: i64,
    pub overflow_drops: u64,
    pub late_drops: u64,
    pub duplicate_drops: u64,
    pub polled_frames: u64,
    pub expired_drops: u64,
    pub invalid_seq_drops: u64,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self {
            max_frames: 220,
            late_tolerance_us: MAX_LATE_US,
            max_seq_jump: MAX_SEQ_JUMP,
            frames: Vec::with_capacity(220),
            max_removed_seq: -1,
            max_seen_seq: -1,
            overflow_drops: 0,
            late_drops: 0,
            duplicate_drops: 0,
            polled_frames: 0,
            expired_drops: 0,
            invalid_seq_drops: 0,
        }
    }

    /// 按帧时长更新配置（新会话/帧时长变化时调用）：清空缓冲并重置序号高水位，不重置统计计数。
    pub fn configure(&mut self, max_frames: usize, max_seq_jump: i64) {
        self.max_frames = max_frames.max(1);
        self.max_seq_jump = max_seq_jump.max(1);
        self.frames.clear();
        self.max_removed_seq = -1;
        self.max_seen_seq = -1;
    }

    /// 入队一帧：拒绝非法/重复/旧序号，按 seq 升序插入，超容量丢最旧。返回是否接受。
    pub fn offer(&mut self, frame: Frame) -> bool {
        let seq = frame.seq as i64;
        if seq > MAX_SEQ {
            self.invalid_seq_drops += 1;
            return false;
        }
        if self.max_seen_seq >= 0 && seq > self.max_seen_seq + self.max_seq_jump {
            self.invalid_seq_drops += 1;
            return false;
        }
        if seq <= self.max_removed_seq {
            self.duplicate_drops += 1;
            return false;
        }
        if self.frames.iter().any(|f| f.seq == frame.seq) {
            self.duplicate_drops += 1;
            return false;
        }
        // 以 seq 为唯一排序键：seq 是发送端按采集顺序递增的真实播放顺序
        let insert_at = self
            .frames
            .iter()
            .position(|f| (f.seq as i64) > seq)
            .unwrap_or(self.frames.len());
        self.frames.insert(insert_at, frame);
        while self.frames.len() > self.max_frames {
            let removed = self.frames.remove(0);
            self.overflow_drops += 1;
            if (removed.seq as i64) > self.max_removed_seq {
                self.max_removed_seq = removed.seq as i64;
            }
        }
        if seq > self.max_seen_seq {
            self.max_seen_seq = seq;
        }
        true
    }

    /// 查看队首帧（不移除）。
    pub fn peek(&self) -> Option<&Frame> {
        self.frames.first()
    }

    /// 取出队首应解码/播放的帧。
    pub fn poll_due(
        &mut self,
        now_us: i64,
        offset_us: i64,
        delay_us: i64,
        sink_output_latency_us: i64,
        lead_us: i64,
    ) -> Option<Frame> {
        while !self.frames.is_empty() {
            let head = &self.frames[0];
            let ideal = ideal_play_us(head.capture_ts_us, offset_us, delay_us, sink_output_latency_us);
            if now_us > ideal + self.late_tolerance_us {
                let head = self.frames.remove(0);
                if (head.seq as i64) > self.max_removed_seq {
                    self.max_removed_seq = head.seq as i64;
                }
                self.late_drops += 1;
                continue;
            }
            if now_us >= ideal - lead_us {
                let head = self.frames.remove(0);
                if (head.seq as i64) > self.max_removed_seq {
                    self.max_removed_seq = head.seq as i64;
                }
                self.polled_frames += 1;
                return Some(head);
            }
            return None;
        }
        None
    }

    /// 丢弃 idealPlay <= nowUs 的过期帧（D 减小或快速对齐时调用），返回丢弃数。
    pub fn discard_expired(
        &mut self,
        now_us: i64,
        offset_us: i64,
        delay_us: i64,
        sink_output_latency_us: i64,
    ) -> usize {
        let mut dropped = 0;
        while !self.frames.is_empty() {
            let ideal = {
                let head = &self.frames[0];
                ideal_play_us(head.capture_ts_us, offset_us, delay_us, sink_output_latency_us)
            };
            if ideal > now_us {
                break;
            }
            let head = self.frames.remove(0);
            if (head.seq as i64) > self.max_removed_seq {
                self.max_removed_seq = head.seq as i64;
            }
            self.expired_drops += 1;
            dropped += 1;
        }
        dropped
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.max_removed_seq = -1;
        self.max_seen_seq = -1;
    }

    pub fn reset_stats(&mut self) {
        self.overflow_drops = 0;
        self.late_drops = 0;
        self.duplicate_drops = 0;
        self.polled_frames = 0;
        self.expired_drops = 0;
        self.invalid_seq_drops = 0;
    }

    pub fn size(&self) -> usize {
        self.frames.len()
    }

    pub fn snapshot_seqs(&self) -> Vec<u32> {
        self.frames.iter().map(|f| f.seq).collect()
    }
}

/// 读取解包用的默认提前量（便于测试直接引用）。
pub const DEFAULT_LEAD_US: i64 = DECODE_LEAD_US;

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seq: u32, ts: i64) -> Frame {
        Frame {
            seq,
            capture_ts_us: ts,
            data: vec![0u8; 8],
            flags: 0,
            arrival_us: 0,
        }
    }

    #[test]
    fn sorts_by_seq_and_dedupes() {
        let mut jb = JitterBuffer::new();
        assert!(jb.offer(frame(2, 40_000)));
        assert!(jb.offer(frame(0, 0)));
        assert!(jb.offer(frame(1, 20_000)));
        assert_eq!(jb.snapshot_seqs(), vec![0, 1, 2]);
        // 同 seq 重复丢弃
        assert!(!jb.offer(frame(1, 20_000)));
        assert_eq!(jb.duplicate_drops, 1);
        // delay=160ms 时：now=160ms 恰好到达 seq0 的理想播放时刻（lead=0）
        let f = jb.poll_due(160_000, 0, 160_000, 0, 0).unwrap();
        assert_eq!(f.seq, 0);
        // 已移除的旧序号拒绝
        assert!(!jb.offer(frame(0, 0)));
        assert_eq!(jb.duplicate_drops, 2);
    }

    #[test]
    fn rejects_large_seq_jump_and_overflows_oldest() {
        let mut jb = JitterBuffer::new();
        jb.configure(3, 5);
        assert!(jb.offer(frame(0, 0)));
        // 跳变 6 > 5 拒绝
        assert!(!jb.offer(frame(6, 0)));
        assert_eq!(jb.invalid_seq_drops, 1);
        assert!(jb.offer(frame(1, 0)));
        assert!(jb.offer(frame(2, 0)));
        assert!(jb.offer(frame(3, 0)));
        assert_eq!(jb.size(), 3);
        assert_eq!(jb.overflow_drops, 1);
        assert_eq!(jb.snapshot_seqs(), vec![1, 2, 3]);
        // 已因溢出移除的 seq 0 回灌被拒
        assert!(!jb.offer(frame(0, 0)));
    }

    #[test]
    fn poll_due_late_drop_and_lead() {
        let mut jb = JitterBuffer::new();
        // ideal = captureTs + delay(160ms) - sink(0)；now=100ms 时距 decode trigger(130ms) 未到
        jb.offer(frame(0, 0));
        assert!(jb.poll_due(100_000, 0, 160_000, 0, DECODE_LEAD_US).is_none());
        // now=130ms 恰好到达触发时刻
        let f = jb.poll_due(130_000, 0, 160_000, 0, DECODE_LEAD_US).unwrap();
        assert_eq!(f.seq, 0);
        // 迟到超过 80ms：ideal=160ms，now=240_001us 丢弃计 late
        jb.offer(frame(1, 0));
        assert!(jb.poll_due(240_001, 0, 160_000, 0, DECODE_LEAD_US).is_none());
        assert_eq!(jb.late_drops, 1);
    }

    #[test]
    fn discard_expired_only_counts_expired() {
        let mut jb = JitterBuffer::new();
        jb.offer(frame(0, 0));
        jb.offer(frame(1, 100_000));
        // delay=50ms: frame0 ideal=50ms, frame1 ideal=150ms；now=120ms → 只丢 frame0
        assert_eq!(jb.discard_expired(120_000, 0, 50_000, 0), 1);
        assert_eq!(jb.expired_drops, 1);
        assert_eq!(jb.late_drops, 0);
        assert_eq!(jb.snapshot_seqs(), vec![1]);
    }
}
