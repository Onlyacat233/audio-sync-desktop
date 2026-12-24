//! 接收端统计、丢包缺口检测与源端自适应延迟控制器
//! （对应 Android `core/SequenceGapDetector.kt`、`sync/ReceiverStats.kt`、`sync/AdaptiveDelay.kt`）。

/// 音频帧序号缺口检测（只按高水位推进，乱序/重复旧序号不误判丢包）。
pub struct SequenceGapDetector {
    last_seq: i64,
}

impl Default for SequenceGapDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl SequenceGapDetector {
    /// 单次序号跳变最多按 200 帧计丢失，避免异常大序号导致统计溢出。
    pub const MAX_GAP_FRAMES: i64 = 200;

    pub fn new() -> Self {
        Self { last_seq: -1 }
    }

    pub fn on_seq(&mut self, seq: i64) -> i64 {
        if seq < 0 {
            return 0;
        }
        let prev = self.last_seq;
        if prev < 0 {
            self.last_seq = seq;
            return 0;
        }
        if seq <= prev {
            return 0;
        }
        self.last_seq = seq;
        (seq - prev - 1).min(Self::MAX_GAP_FRAMES)
    }

    pub fn reset(&mut self) {
        self.last_seq = -1;
    }
}

/// 建议延迟相关的阈值（与 AdaptiveDelayController 一致）。
pub const MIN_DELAY_MS: i32 = 150;
pub const INITIAL_DELAY_MS: i32 = 160;
pub const MAX_DELAY_MS: i32 = 3000;
pub const RISE_STEP_MS: i32 = 40;
pub const FALL_STEP_MS: i32 = 20;
pub const LOSS_TRIGGER_MS: i32 = 20;
/// 单窗口聚合丢包达到该帧数才视为丢包异常。
pub const LOSS_RISE_THRESHOLD_FRAMES: i32 = 3;

/// 一个统计窗口（1 秒）的结算结果，用于构造 STATS 包与 UI 展示。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsWindow {
    pub max_transit_ms: i32,
    pub jitter_ms: i32,
    pub late_frames: i32,
    pub loss_frames: i32,
    pub underruns: i32,
    pub buffered_frames: i32,
    pub suggested_delay_ms: i32,
    pub rtt_ms: i32,
    pub multicast_rx_frames: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CumulativeStats {
    pub loss_frames: i64,
    pub late_frames: i64,
    pub underruns: i64,
}

/// 接收端统计：维护 1 秒窗口增量（用于上报 STATS）与累计值（用于 UI）。
pub struct ReceiverStats {
    min_delay_ms: i32,
    max_delay_ms: i32,
    gap_detector: SequenceGapDetector,
    win_max_transit_ms: i32,
    win_min_transit_ms: i32,
    win_has_transit: bool,
    win_late: i32,
    win_loss: i32,
    win_underruns: i32,
    win_multicast_frames: i32,
    buffered_frames: i32,
    last_rtt_ms: i32,
    cum_loss: i64,
    cum_late: i64,
    cum_underruns: i64,
}

impl Default for ReceiverStats {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceiverStats {
    pub fn new() -> Self {
        Self {
            min_delay_ms: MIN_DELAY_MS,
            max_delay_ms: MAX_DELAY_MS,
            gap_detector: SequenceGapDetector::new(),
            win_max_transit_ms: 0,
            win_min_transit_ms: i32::MAX,
            win_has_transit: false,
            win_late: 0,
            win_loss: 0,
            win_underruns: 0,
            win_multicast_frames: 0,
            buffered_frames: 0,
            last_rtt_ms: 0,
            cum_loss: 0,
            cum_late: 0,
            cum_underruns: 0,
        }
    }

    /// 记录音频 seq，按高水位检测缺口；返回新增缺失帧数并计入窗口/累计。
    pub fn on_audio_seq(&mut self, seq: i64) -> i64 {
        let gap = self.gap_detector.on_seq(seq);
        if gap <= 0 {
            return 0;
        }
        let g = gap.min(i32::MAX as i64) as i32;
        self.win_loss = self.win_loss.saturating_add(g);
        self.cum_loss = self.cum_loss.saturating_add(gap);
        gap
    }

    /// 记录一帧到达时的传输时延（毫秒）。
    pub fn on_audio_arrived(&mut self, transit_ms: i64) {
        let t = transit_ms.clamp(0, 0xFFFF) as i32;
        self.win_has_transit = true;
        if t > self.win_max_transit_ms {
            self.win_max_transit_ms = t;
        }
        if t < self.win_min_transit_ms {
            self.win_min_transit_ms = t;
        }
    }

    pub fn on_late_frames(&mut self, count: i32) {
        if count <= 0 {
            return;
        }
        self.win_late = self.win_late.saturating_add(count);
        self.cum_late = self.cum_late.saturating_add(count as i64);
    }

    pub fn on_underruns(&mut self, count: i32) {
        if count <= 0 {
            return;
        }
        self.win_underruns = self.win_underruns.saturating_add(count);
        self.cum_underruns = self.cum_underruns.saturating_add(count as i64);
    }

    pub fn set_buffered_frames(&mut self, n: i32) {
        self.buffered_frames = n.max(0);
    }

    pub fn set_rtt_ms(&mut self, ms: i32) {
        self.last_rtt_ms = ms.clamp(0, 0xFFFF);
    }

    pub fn on_multicast_frames(&mut self, count: i32) {
        if count <= 0 {
            return;
        }
        self.win_multicast_frames = self.win_multicast_frames.saturating_add(count);
    }

    /// 结算当前 1 秒窗口并重置窗口增量（累计值保留）。
    pub fn end_window(&mut self, current_delay_ms: i32) -> StatsWindow {
        let max_transit = if self.win_has_transit {
            self.win_max_transit_ms
        } else {
            0
        };
        let jitter = if self.win_has_transit {
            (self.win_max_transit_ms - self.win_min_transit_ms).max(0)
        } else {
            0
        };
        let mut suggested = (max_transit + 90).clamp(self.min_delay_ms, self.max_delay_ms);
        if self.win_late > 0 || self.win_underruns > 0 {
            suggested = suggested.max(current_delay_ms + RISE_STEP_MS);
        } else if self.win_loss >= LOSS_RISE_THRESHOLD_FRAMES {
            suggested = suggested.max(current_delay_ms + LOSS_TRIGGER_MS);
        }
        suggested = suggested.clamp(self.min_delay_ms, self.max_delay_ms);
        let window = StatsWindow {
            max_transit_ms: max_transit,
            jitter_ms: jitter,
            late_frames: self.win_late,
            loss_frames: self.win_loss,
            underruns: self.win_underruns,
            buffered_frames: self.buffered_frames,
            suggested_delay_ms: suggested,
            rtt_ms: self.last_rtt_ms,
            multicast_rx_frames: self.win_multicast_frames,
        };
        self.win_max_transit_ms = 0;
        self.win_min_transit_ms = i32::MAX;
        self.win_has_transit = false;
        self.win_late = 0;
        self.win_loss = 0;
        self.win_underruns = 0;
        self.win_multicast_frames = 0;
        window
    }

    /// 延迟 D 变更后开启新的评估窗口：清空本窗口迟到/丢帧/欠载计数（不清组播窗口计数）。
    pub fn reset_window_counters(&mut self) {
        self.win_late = 0;
        self.win_loss = 0;
        self.win_underruns = 0;
    }

    pub fn cumulative(&self) -> CumulativeStats {
        CumulativeStats {
            loss_frames: self.cum_loss,
            late_frames: self.cum_late,
            underruns: self.cum_underruns,
        }
    }

    pub fn reset(&mut self) {
        self.gap_detector.reset();
        self.win_max_transit_ms = 0;
        self.win_min_transit_ms = i32::MAX;
        self.win_has_transit = false;
        self.win_late = 0;
        self.win_loss = 0;
        self.win_underruns = 0;
        self.win_multicast_frames = 0;
        self.buffered_frames = 0;
        self.last_rtt_ms = 0;
        self.cum_loss = 0;
        self.cum_late = 0;
        self.cum_underruns = 0;
    }
}

/// 源端自适应延迟控制器（对应 Android `sync/AdaptiveDelay.kt`）。
///
/// 初值 160ms，范围 150..3000ms；快升（每次 ≤ +40ms、每秒最多一次）；两段式慢降（首步 9s，之后每 3s −20ms）。
pub struct AdaptiveDelayController {
    pub delay_ms: i32,
    pub epoch: u32,
    last_rise_us: i64,
    stable_since_us: i64,
    continuing_fall: bool,
}

/// 单个接收端上报的自适应延迟报告（来自 STATS 窗口）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiverReport {
    pub suggested_delay_ms: i32,
    pub late_frames: i32,
    pub underruns: i32,
    pub loss_frames: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelayDecision {
    pub changed: bool,
    pub delay_ms: i32,
    pub epoch: u32,
}

impl AdaptiveDelayController {
    pub const SLOW_HOLD_US: i64 = 9_000_000;
    pub const SLOW_HOLD_CONTINUE_US: i64 = 3_000_000;
    pub const RISE_INTERVAL_US: i64 = 1_000_000;
    pub const SLOW_MARGIN_MS: i32 = 60;

    pub fn new(initial_delay_ms: i32, initial_epoch: u32) -> Self {
        Self {
            delay_ms: initial_delay_ms.clamp(MIN_DELAY_MS, MAX_DELAY_MS),
            epoch: initial_epoch,
            last_rise_us: i64::MIN / 2,
            stable_since_us: -1,
            continuing_fall: false,
        }
    }

    pub fn delay_us(&self) -> i64 {
        self.delay_ms as i64 * 1000
    }

    pub fn update(&mut self, now_us: i64, reports: &[ReceiverReport]) -> DelayDecision {
        if reports.is_empty() {
            self.stable_since_us = -1;
            self.continuing_fall = false;
            return DelayDecision {
                changed: false,
                delay_ms: self.delay_ms,
                epoch: self.epoch,
            };
        }
        let mut max_suggested = 0;
        let mut any_late_or_underrun = false;
        let mut total_loss = 0;
        for r in reports {
            if r.suggested_delay_ms > max_suggested {
                max_suggested = r.suggested_delay_ms;
            }
            if r.late_frames > 0 || r.underruns > 0 {
                any_late_or_underrun = true;
            }
            total_loss += r.loss_frames.max(0);
        }
        let loss_burst = total_loss >= LOSS_RISE_THRESHOLD_FRAMES;

        let mut needed = max_suggested;
        if any_late_or_underrun {
            needed = needed.max(self.delay_ms + RISE_STEP_MS);
        } else if loss_burst {
            needed = needed.max(self.delay_ms + LOSS_TRIGGER_MS);
        }

        if needed > self.delay_ms {
            if now_us - self.last_rise_us >= Self::RISE_INTERVAL_US {
                let new_delay = MAX_DELAY_MS.min(needed.min(self.delay_ms + RISE_STEP_MS));
                if new_delay > self.delay_ms {
                    self.delay_ms = new_delay;
                    self.epoch += 1;
                    self.last_rise_us = now_us;
                    self.stable_since_us = -1;
                    self.continuing_fall = false;
                    return DelayDecision {
                        changed: true,
                        delay_ms: self.delay_ms,
                        epoch: self.epoch,
                    };
                }
            }
            // 被每秒一次抬升限流：保持当前 D，且不允许慢降
            self.stable_since_us = -1;
            self.continuing_fall = false;
            return DelayDecision {
                changed: false,
                delay_ms: self.delay_ms,
                epoch: self.epoch,
            };
        }

        let threshold = MIN_DELAY_MS.max(self.delay_ms - Self::SLOW_MARGIN_MS);
        let all_low = reports.iter().all(|r| r.suggested_delay_ms <= threshold);
        let all_clean = reports.iter().all(|r| r.late_frames <= 0 && r.underruns <= 0) && !loss_burst;
        if all_low && all_clean {
            if self.stable_since_us < 0 {
                self.stable_since_us = now_us;
            }
            let hold_us = if self.continuing_fall {
                Self::SLOW_HOLD_CONTINUE_US
            } else {
                Self::SLOW_HOLD_US
            };
            if now_us - self.stable_since_us >= hold_us {
                let new_delay = MIN_DELAY_MS.max(self.delay_ms - FALL_STEP_MS);
                if new_delay != self.delay_ms {
                    self.delay_ms = new_delay;
                    self.epoch += 1;
                    self.stable_since_us = now_us;
                    self.continuing_fall = true;
                    return DelayDecision {
                        changed: true,
                        delay_ms: self.delay_ms,
                        epoch: self.epoch,
                    };
                }
                // 已到下限：本轮无法再降，重新按 9s 门槛计时
                self.stable_since_us = now_us;
                self.continuing_fall = false;
            }
            return DelayDecision {
                changed: false,
                delay_ms: self.delay_ms,
                epoch: self.epoch,
            };
        }

        self.stable_since_us = -1;
        self.continuing_fall = false;
        DelayDecision {
            changed: false,
            delay_ms: self.delay_ms,
            epoch: self.epoch,
        }
    }

    pub fn reset(&mut self, initial_delay_ms: i32, initial_epoch: u32) {
        self.delay_ms = initial_delay_ms.clamp(MIN_DELAY_MS, MAX_DELAY_MS);
        self.epoch = initial_epoch;
        self.last_rise_us = i64::MIN / 2;
        self.stable_since_us = -1;
        self.continuing_fall = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_detector_tracks_high_water_mark() {
        let mut g = SequenceGapDetector::new();
        assert_eq!(g.on_seq(0), 0);
        assert_eq!(g.on_seq(1), 0);
        assert_eq!(g.on_seq(4), 2);
        // 乱序旧帧不重复计缺口
        assert_eq!(g.on_seq(2), 0);
        assert_eq!(g.on_seq(5), 0);
        // 单次跳变截断为 200
        assert_eq!(g.on_seq(1000), 200);
    }

    #[test]
    fn receiver_stats_window_suggestion() {
        let mut s = ReceiverStats::new();
        s.on_audio_seq(0);
        s.on_audio_seq(1);
        s.on_audio_arrived(30);
        s.on_audio_arrived(55);
        s.set_rtt_ms(12);
        s.on_multicast_frames(4);
        let w = s.end_window(160);
        assert_eq!(w.max_transit_ms, 55);
        assert_eq!(w.jitter_ms, 25);
        // max(55+90=145,150)=150
        assert_eq!(w.suggested_delay_ms, 150);
        assert_eq!(w.rtt_ms, 12);
        assert_eq!(w.multicast_rx_frames, 4);
        // 窗口已清空，但 rtt 保持
        let w2 = s.end_window(160);
        assert_eq!(w2.max_transit_ms, 0);
        assert_eq!(w2.rtt_ms, 12);
        assert_eq!(w2.suggested_delay_ms, 150);
    }

    #[test]
    fn receiver_stats_raises_on_late_and_burst_loss() {
        let mut s = ReceiverStats::new();
        s.on_late_frames(1);
        assert_eq!(s.end_window(200).suggested_delay_ms, 240);
        // 3 帧成批丢包 → +20
        s.on_audio_seq(0);
        s.on_audio_seq(4);
        assert_eq!(s.end_window(200).suggested_delay_ms, 220);
        // 孤立 1 帧丢包不抬升
        s.on_audio_seq(6);
        assert_eq!(s.end_window(200).suggested_delay_ms, 150);
        // 累计值保留
        let c = s.cumulative();
        assert_eq!(c.loss_frames, 4);
        assert_eq!(c.late_frames, 1);
    }

    #[test]
    fn adaptive_delay_fast_rise_throttled_and_slow_fall() {
        let mut c = AdaptiveDelayController::new(160, 1);
        let dirty = [ReceiverReport {
            suggested_delay_ms: 500,
            late_frames: 1,
            underruns: 0,
            loss_frames: 0,
        }];
        // 第一次快升 +40
        let d = c.update(1_000_000, &dirty);
        assert!(d.changed);
        assert_eq!(d.delay_ms, 200);
        assert_eq!(d.epoch, 2);
        // 1s 内再次要求抬升被限流
        let d = c.update(1_500_000, &dirty);
        assert!(!d.changed);
        assert_eq!(d.delay_ms, 200);
        let d = c.update(2_000_000, &dirty);
        assert!(d.changed);
        assert_eq!(d.delay_ms, 240);

        // 干净低报告：连续 9s 后首降 20，之后每 3s 再降
        let clean = [ReceiverReport {
            suggested_delay_ms: 150,
            late_frames: 0,
            underruns: 0,
            loss_frames: 0,
        }];
        let t0 = 10_000_000;
        assert!(!c.update(t0, &clean).changed);
        assert!(!c.update(t0 + 8_999_999, &clean).changed);
        let d = c.update(t0 + 9_000_000, &clean);
        assert!(d.changed);
        assert_eq!(d.delay_ms, 220);
        assert!(!c.update(t0 + 11_999_999, &clean).changed);
        let d = c.update(t0 + 12_000_000, &clean);
        assert!(d.changed);
        assert_eq!(d.delay_ms, 200);
    }

    #[test]
    fn adaptive_delay_loss_needs_burst_of_three() {
        let mut c = AdaptiveDelayController::new(160, 1);
        let isolated = [ReceiverReport {
            suggested_delay_ms: 150,
            late_frames: 0,
            underruns: 0,
            loss_frames: 1,
        }];
        assert!(!c.update(1_000_000, &isolated).changed);
        let burst = [ReceiverReport {
            suggested_delay_ms: 150,
            late_frames: 0,
            underruns: 0,
            loss_frames: 3,
        }];
        let d = c.update(2_000_000, &burst);
        assert!(d.changed);
        assert_eq!(d.delay_ms, 180);
    }
}
