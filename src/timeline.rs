//! 播放时间轴、漂移校正调度与流式重采样（对应 Android `sync/PlaybackTimeline.kt`、
//! `sync/PlaybackScheduler.kt` 与 `sync/Resampler.kt`）。

/// 提前解码量：在理想播放时刻前 30ms 取出并解码。
pub const DECODE_LEAD_US: i64 = 30_000;
/// 迟到容差：超过理想播放时刻 80ms 的帧直接丢弃，不补播。
pub const MAX_LATE_US: i64 = 80_000;

/// 帧本地理想播放时刻 = (captureTsUs - offsetUs) + D - 输出延迟补偿。
#[inline]
pub fn ideal_play_us(capture_ts_us: i64, offset_us: i64, delay_us: i64, sink_latency_us: i64) -> i64 {
    capture_ts_us - offset_us + delay_us - sink_latency_us
}

#[inline]
pub fn decode_trigger_us(ideal_play_us: i64, decode_lead_us: i64) -> i64 {
    ideal_play_us - decode_lead_us
}

#[inline]
pub fn is_late(now_us: i64, ideal_play_us: i64, max_late_us: i64) -> bool {
    now_us > ideal_play_us + max_late_us
}

/// 漂移校正速率计算 + 调度误差统计（纯逻辑；由单线程播放循环使用）。
///
/// rate > 1 输出更多采样（播放变慢），rate < 1 输出更少（播放变快）。
/// 误差 = contentLagUs - targetLagUs（正值 = 提交落后于理想时刻 → 需要加快 → rate < 1）。
/// 死区 30ms 内直接回到 rate=1.0；死区外线性映射到 ±0.1%，并做一阶低通（新值权重 0.25）。
pub struct PlaybackScheduler {
    dead_zone_us: i64,
    full_scale_us: i64,
    max_rate_adjust: f32,
    smoothing: f32,
    pub current_rate: f32,
    pub last_error_us: i64,
    smoothed_base_rate: f32,
    drift_bias: f32,
    accumulated_abs_error_us: i64,
    error_count: u64,
}

impl Default for PlaybackScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackScheduler {
    const DRIFT_STEP: f32 = 0.0002;

    pub fn new() -> Self {
        Self {
            dead_zone_us: 30_000,
            full_scale_us: 150_000,
            max_rate_adjust: 0.001,
            smoothing: 0.25,
            current_rate: 1.0,
            last_error_us: 0,
            smoothed_base_rate: 1.0,
            drift_bias: 0.0,
            accumulated_abs_error_us: 0,
            error_count: 0,
        }
    }

    pub fn compute_rate(&mut self, content_lag_us: i64, target_lag_us: i64) -> f32 {
        let error = content_lag_us - target_lag_us;
        self.last_error_us = error;
        let lo = 1.0 - self.max_rate_adjust;
        let hi = 1.0 + self.max_rate_adjust;
        if error.abs() <= self.dead_zone_us {
            self.smoothed_base_rate = 1.0;
            self.current_rate = (1.0 + self.drift_bias).clamp(lo, hi);
            return self.current_rate;
        }
        let beyond = error.abs() - self.dead_zone_us;
        let magnitude = (((self.dead_zone_us + beyond) as f64) / (self.full_scale_us.max(1) as f64))
            .clamp(0.0, 1.0);
        let sign = if error > 0 { 1.0 } else { -1.0 };
        let raw = (1.0 - sign * magnitude * self.max_rate_adjust as f64) as f32;
        self.smoothed_base_rate = (self.smoothed_base_rate * (1.0 - self.smoothing)
            + raw * self.smoothing)
            .clamp(lo, hi);
        self.current_rate = (self.smoothed_base_rate + self.drift_bias).clamp(lo, hi);
        self.current_rate
    }

    /// 播放欠载：内容缓冲不足，略微放慢播放（rate 上调）以积累缓冲。
    pub fn report_sink_underrun(&mut self) {
        self.drift_bias = (self.drift_bias + Self::DRIFT_STEP).min(self.max_rate_adjust);
        let lo = 1.0 - self.max_rate_adjust;
        let hi = 1.0 + self.max_rate_adjust;
        self.current_rate = (self.smoothed_base_rate + self.drift_bias).clamp(lo, hi);
    }

    /// 播放队列积压：消费偏慢，略微加快播放（rate 下调）以释放队列。
    pub fn report_sink_backpressure(&mut self) {
        self.drift_bias = (self.drift_bias - Self::DRIFT_STEP).max(-self.max_rate_adjust);
        let lo = 1.0 - self.max_rate_adjust;
        let hi = 1.0 + self.max_rate_adjust;
        self.current_rate = (self.smoothed_base_rate + self.drift_bias).clamp(lo, hi);
    }

    pub fn on_submitted(&mut self, schedule_error_us: i64) {
        self.accumulated_abs_error_us += schedule_error_us.abs();
        self.error_count += 1;
    }

    pub fn average_abs_error_us(&self) -> i64 {
        if self.error_count == 0 {
            0
        } else {
            self.accumulated_abs_error_us / self.error_count as i64
        }
    }

    pub fn reset(&mut self) {
        self.current_rate = 1.0;
        self.last_error_us = 0;
        self.smoothed_base_rate = 1.0;
        self.drift_bias = 0.0;
        self.accumulated_abs_error_us = 0;
        self.error_count = 0;
    }
}

/// 有状态流式线性重采样器（按声道独立插值、跨帧保持相位连续）。
/// rate > 1 → 输出更多采样（播放变慢）；rate < 1 → 输出更少（播放变快）；1.0 原样透传并重置相位。
pub struct StreamResampler {
    ch: usize,
    pos: f64,
}

impl StreamResampler {
    pub fn new(channels: usize) -> Self {
        Self {
            ch: channels.max(1),
            pos: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.pos = 0.0;
    }

    pub fn process(&mut self, input: &[i16], rate: f32) -> Vec<i16> {
        let ch = self.ch;
        let in_frames = input.len() / ch;
        if in_frames == 0 {
            return input.to_vec();
        }
        if (rate - 1.0).abs() < 1e-7 {
            self.pos = 0.0;
            return input.to_vec();
        }
        let step = 1.0 / rate as f64;
        let max_out = (in_frames as f64 * rate as f64).ceil() as usize + 2;
        let mut out: Vec<i16> = Vec::with_capacity(max_out * ch);
        let mut p = if self.pos < in_frames as f64 { self.pos } else { 0.0 };
        let limit = in_frames as f64;
        while p < limit && out.len() / ch < max_out {
            let i0 = (p.floor() as usize).min(in_frames - 1);
            let i1 = (i0 + 1).min(in_frames - 1);
            let frac = (p - i0 as f64) as f32;
            for c in 0..ch {
                let a = input[i0 * ch + c] as i32;
                let b = input[i1 * ch + c] as i32;
                // 与 Android 端一致：a + (b - a) * frac 后截断为整数
                let v = (a as f32 + (b - a) as f32 * frac) as i32;
                out.push(v as i16);
            }
            p += step;
        }
        self.pos = p - limit;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_formula() {
        assert_eq!(ideal_play_us(1_000_000, 500_000, 160_000, 20_000), 640_000);
        assert_eq!(decode_trigger_us(640_000, DECODE_LEAD_US), 610_000);
        assert!(!is_late(710_000, 640_000, MAX_LATE_US));
        assert!(is_late(720_001, 640_000, MAX_LATE_US));
    }

    #[test]
    fn scheduler_deadzone_and_limits() {
        let mut s = PlaybackScheduler::new();
        assert_eq!(s.compute_rate(160_000 + 10_000, 160_000), 1.0);
        let r = s.compute_rate(160_000 + 60_000, 160_000);
        assert!(r < 1.0 && r >= 0.999);
        let r = s.compute_rate(160_000 - 60_000, 160_000);
        assert!(r > 1.0 && r <= 1.001);
        let r = s.compute_rate(160_000 + 10_000_000, 160_000);
        assert!(r >= 0.999);
        // 持续欠载使速率修正向 +0.1% 上限累积（受平滑基率影响，不超过上限）
        for _ in 0..100 {
            s.report_sink_underrun();
        }
        assert!(s.current_rate > 1.0005 && s.current_rate <= 1.001);
    }

    #[test]
    fn resampler_passthrough_and_rate() {
        let mut rs = StreamResampler::new(2);
        let pcm = vec![100i16, -100, 200, -200];
        assert_eq!(rs.process(&pcm, 1.0), pcm);
        // rate=1.01 输出应比输入多
        let out = rs.process(&pcm, 1.01);
        assert!(out.len() >= 4);
        assert!(out.len() % 2 == 0);
        // rate 0.5 → 输出约一半采样（2 个采样帧输入 → 约 1 个输出帧，留边界余量）
        let mut rs2 = StreamResampler::new(2);
        let out2 = rs2.process(&pcm, 0.5);
        assert!(out2.len() <= 4 && out2.len() % 2 == 0);
    }
}
