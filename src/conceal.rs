//! PCM 丢包隐蔽：用最近有效帧逐级衰减复制（×1/4、×1/16，之后静音），最多 8 帧。
//! 对应 Android 端 `playback/PcmConceal.kt`（以 i16 采样为单位处理）。

/// 单次连续丢包最多隐蔽的帧数（5ms × 8 = 40ms；20ms × 8 = 160ms）。
pub const MAX_CONCEAL_FRAMES: usize = 8;

/// 生成一个隐蔽帧（长度 = `frame_samples` 个 i16 采样）。
/// - gap_index 1 → ×1/4（算术右移 2 位）
/// - gap_index 2 → ×1/16（算术右移 4 位）
/// - gap_index 3..=8 或越界 → 全静音
pub fn conceal(last_frame: &[i16], frame_samples: usize, gap_index: usize) -> Vec<i16> {
    let mut out = vec![0i16; frame_samples];
    if !(1..=MAX_CONCEAL_FRAMES).contains(&gap_index) || gap_index >= 3 {
        return out;
    }
    let shift = if gap_index == 1 { 2 } else { 4 };
    let n = frame_samples.min(last_frame.len());
    for i in 0..n {
        // 算术右移实现衰减（负数向负无穷取整），与 Android 单元测试断言语义一致
        out[i] = ((last_frame[i] as i32) >> shift) as i16;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decay_levels_and_silence() {
        let last = vec![4000i16, -4000, 16, -16];
        assert_eq!(conceal(&last, 4, 1), vec![1000, -1000, 4, -4]);
        assert_eq!(conceal(&last, 4, 2), vec![250, -250, 1, -1]);
        assert_eq!(conceal(&last, 4, 3), vec![0, 0, 0, 0]);
        assert_eq!(conceal(&last, 4, 8), vec![0, 0, 0, 0]);
        assert_eq!(conceal(&last, 4, 0), vec![0, 0, 0, 0]);
        assert_eq!(conceal(&last, 4, 9), vec![0, 0, 0, 0]);
        // 输入不足时缺失补 0
        assert_eq!(conceal(&last[..2], 4, 1), vec![1000, -1000, 0, 0]);
    }
}
