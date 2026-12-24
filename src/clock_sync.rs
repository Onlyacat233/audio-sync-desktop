//! 时钟同步：基于 NTP 式四时间戳样本估计源时钟与本地时钟的偏移（对应 Android `sync/ClockSync.kt`）。
//!
//! 约定 offset = 源时钟 - 本地时钟：PING 发出 t1；源收到 t2、回复 t3；本地收到 t4。
//!   RTT    = (t4 - t1) - (t3 - t2)
//!   offset = ((t2 - t1) + (t3 - t4)) / 2

use std::collections::VecDeque;

pub const MIN_SAMPLES: usize = 2;
/// 常规可接受的最大 RTT（us）。
pub const MAX_RTT_US: i64 = 200_000;
/// 启动粗同步阶段放宽后的 RTT 上限（us）。
pub const RELAXED_MAX_RTT_US: i64 = 1_000_000;
/// 未就绪时连续 RTT 超限达到此次数后启用放宽上限。
pub const RELAX_AFTER_REJECTS: u32 = 2;
/// 异常跳变判定阈值（us）。
pub const JUMP_REJECT_US: i64 = 150_000;

/// 单次时钟同步计算结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// 本次样本的原始 offset（源 - 本地，us）。
    pub offset_us: i64,
    /// 本次往返 RTT（us）。
    pub rtt_us: i64,
    /// 平滑后的当前 offset 估计（us）。
    pub smoothed_offset_us: i64,
}

pub struct ClockSync {
    window_size: usize,
    max_rtt_us: i64,
    relaxed_max_rtt_us: i64,
    offsets: VecDeque<i64>,
    rtts: VecDeque<i64>,
    current_offset_us: i64,
    last_median_us: i64,
    has_estimate: bool,
    ready: bool,
    rejected: u64,
    rtt_rejects: u32,
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSync {
    pub fn new() -> Self {
        Self {
            window_size: 7,
            max_rtt_us: MAX_RTT_US,
            relaxed_max_rtt_us: RELAXED_MAX_RTT_US,
            offsets: VecDeque::new(),
            rtts: VecDeque::new(),
            current_offset_us: 0,
            last_median_us: 0,
            has_estimate: false,
            ready: false,
            rejected: 0,
            rtt_rejects: 0,
        }
    }

    /// 加入一次四时间戳样本（t1 本地发出、t2 源收到、t3 源回复、t4 本地收到）；不合格返回 None。
    pub fn add_sample(&mut self, t1: i64, t2: i64, t3: i64, t4: i64) -> Option<Sample> {
        let rtt = (t4 - t1) - (t3 - t2);
        if rtt < 0 {
            return None;
        }
        if rtt > self.max_rtt_us {
            let can_relax =
                !self.ready && self.rtt_rejects >= RELAX_AFTER_REJECTS && rtt <= self.relaxed_max_rtt_us;
            if !can_relax {
                if !self.ready {
                    self.rtt_rejects += 1;
                }
                return None;
            }
        }
        // 有效样本打断连续超限计数
        self.rtt_rejects = 0;

        let offset = ((t2 - t1) + (t3 - t4)) / 2;

        // 先在不修改窗口的前提下计算候选中位数（拒绝异常样本时不破坏窗口）
        let mut candidate: Vec<i64> = self.offsets.iter().copied().collect();
        candidate.push(offset);
        while candidate.len() > self.window_size {
            candidate.remove(0);
        }
        let candidate_median = median(&candidate);

        // 就绪后拒绝与当前估计及上一个中位数都大幅偏离的跳变样本
        if self.ready {
            let jump_current = (candidate_median - self.current_offset_us).abs();
            let jump_last = (candidate_median - self.last_median_us).abs();
            if jump_current > JUMP_REJECT_US && jump_last > JUMP_REJECT_US {
                self.rejected += 1;
                return None;
            }
        }

        self.offsets.push_back(offset);
        self.rtts.push_back(rtt);
        while self.offsets.len() > self.window_size {
            self.offsets.pop_front();
            self.rtts.pop_front();
        }

        if !self.has_estimate {
            self.current_offset_us = candidate_median;
            self.has_estimate = true;
        } else {
            // 一阶平滑：新中位数权重 1/4
            self.current_offset_us = (self.current_offset_us * 3 + candidate_median) / 4;
        }
        self.last_median_us = candidate_median;
        if self.offsets.len() >= MIN_SAMPLES {
            self.ready = true;
        }
        Some(Sample {
            offset_us: offset,
            rtt_us: rtt,
            smoothed_offset_us: self.current_offset_us,
        })
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn offset_us(&self) -> i64 {
        self.current_offset_us
    }

    /// 最近窗口内 RTT 中位数（us）。
    pub fn rtt_us(&self) -> i64 {
        let v: Vec<i64> = self.rtts.iter().copied().collect();
        median(&v)
    }

    pub fn sample_count(&self) -> usize {
        self.offsets.len()
    }

    pub fn rejected_count(&self) -> u64 {
        self.rejected
    }

    pub fn reset(&mut self) {
        self.offsets.clear();
        self.rtts.clear();
        self.current_offset_us = 0;
        self.last_median_us = 0;
        self.has_estimate = false;
        self.ready = false;
        self.rejected = 0;
        self.rtt_rejects = 0;
    }
}

/// 计算集合中位数（偶数个取中间两值均值）；空集合返回 0。
pub fn median(values: &[i64]) -> i64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        let a = sorted[n / 2 - 1];
        let b = sorted[n / 2];
        a + (b - a) / 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_offset_and_ready_after_two_samples() {
        let mut cs = ClockSync::new();
        assert!(!cs.is_ready());
        // 本地时钟 0 基准，源时钟领先 5000ms；RTT=40ms 对称
        let s = cs
            .add_sample(1_000_000, 6_020_000, 6_020_000, 1_040_000)
            .unwrap();
        assert_eq!(s.rtt_us, 40_000);
        assert_eq!(s.offset_us, 5_000_000);
        assert!(!cs.is_ready());
        cs.add_sample(1_100_000, 6_120_000, 6_120_000, 1_140_000);
        assert!(cs.is_ready());
        assert_eq!(cs.offset_us(), 5_000_000);
        assert_eq!(cs.rtt_us(), 40_000);
    }

    #[test]
    fn rejects_negative_and_large_rtt() {
        let mut cs = ClockSync::new();
        // 源端处理耗时大于往返耗时导致 rtt 变负 → 拒绝
        assert!(cs.add_sample(100, 200, 400, 150).is_none());
        // 常规超限拒绝
        assert!(cs.add_sample(0, 500_000, 500_000, 300_000).is_none());
        // 连续 2 次超限且未就绪：第 3 次放宽到 1s
        assert!(cs.add_sample(0, 500_000, 500_000, 300_000).is_none());
        let s = cs.add_sample(0, 500_000, 500_000, 300_000);
        assert!(s.is_some());
    }

    #[test]
    fn rejects_jump_after_ready() {
        let mut cs = ClockSync::new();
        cs.add_sample(0, 1_000_000, 1_000_000, 0);
        cs.add_sample(10_000, 1_010_000, 1_010_000, 10_000);
        assert!(cs.is_ready());
        // 窗口 7 个样本取中位数：单次跳变样本不会改变中位数（先被接受但估计不变）
        let r = cs.add_sample(20_000, 2_020_000, 2_020_000, 20_000);
        assert!(r.is_some());
        assert_eq!(cs.offset_us(), 1_000_000);
        // 再来一个跳变样本：窗口内 2 个旧值 + 2 个跳变值 → 候选中位数跳到约 1.5s，
        // 与当前估计及上中位数的偏差均 >150ms → 拒绝
        let r = cs.add_sample(30_000, 2_030_000, 2_030_000, 30_000);
        assert!(r.is_none());
        assert_eq!(cs.rejected_count(), 1);
        assert_eq!(cs.offset_us(), 1_000_000);
    }
}
