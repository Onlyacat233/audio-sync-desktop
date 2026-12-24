//! 4:1 IMA ADPCM 编解码（协议兜底编码，flags bit0=1；对应 Android `codec/PcmCodec.kt`）。
//!
//! 每个 ADPCM 帧带 3 字节状态头（predictor LE16 + index u8），丢帧/重连/中途加入后可独立重同步。

const HEADER_BYTES: usize = 3;
/// 4bit 码字上限。
const MAX_INDEX: usize = 88;

/// IMA ADPCM 步长表（89 项，索引 0..=88）。
pub const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60,
    66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371,
    408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878,
    2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845,
    8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086,
    29794, 32767,
];

/// 4bit 码字对应的步长索引增量表（按码字低 4bit 查表）。
pub const STEP_INDEX: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// IMA ADPCM 编码器；每帧写 3 字节状态头，跨帧连续编码以保持音质。
#[derive(Default)]
pub struct AdpcmEncoder {
    predictor: i32,
    index: i32,
}

impl AdpcmEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.predictor = 0;
        self.index = 0;
    }

    /// 将 PCM（i16 交错采样）编码为带 3 字节状态头的 ADPCM 帧；空输入返回 None。
    pub fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>> {
        if pcm.is_empty() {
            return None;
        }
        let nibble_bytes = (pcm.len() + 1) / 2;
        let mut out = vec![0u8; HEADER_BYTES + nibble_bytes];
        // 帧头记录本帧起始的 predictor/index，使解码端可从任意帧独立重同步
        out[0] = (self.predictor & 0xFF) as u8;
        out[1] = ((self.predictor >> 8) & 0xFF) as u8;
        out[2] = self.index as u8;

        for (sample_idx, &sample) in pcm.iter().enumerate() {
            let diff = (sample as i32 - self.predictor).clamp(-32768, 32767);

            // 穷举 16 个候选码字，选取使重建值最接近原始采样（误差最小）的编码
            let mut best_code = 0;
            let mut best_err = i32::MAX;
            for c in 0..16i32 {
                let eff_idx = (self.index + (c >> 2)).clamp(0, MAX_INDEX as i32) as usize;
                let eff_step = STEP_TABLE[eff_idx];
                let mut mag = if c & 1 != 0 { eff_step } else { eff_step >> 1 };
                if c & 4 != 0 {
                    mag *= 2;
                }
                if c & 8 != 0 {
                    mag *= 4;
                }
                let recon = if c & 2 != 0 { -mag } else { mag };
                let err = (recon - diff).abs();
                if err < best_err {
                    best_err = err;
                    best_code = c;
                }
            }

            let code = best_code;
            let eff_idx = (self.index + (code >> 2)).clamp(0, MAX_INDEX as i32) as usize;
            let eff_step = STEP_TABLE[eff_idx];
            let mut recon = if code & 1 != 0 { eff_step } else { eff_step >> 1 };
            if code & 4 != 0 {
                recon *= 2;
            }
            if code & 8 != 0 {
                recon *= 4;
            }
            self.predictor =
                (self.predictor + if code & 2 != 0 { -recon } else { recon }).clamp(-32768, 32767);
            self.index = (self.index + STEP_INDEX[(code & 0x0F) as usize]).clamp(0, MAX_INDEX as i32);

            // 每字节打包两个码字：偶数采样放低半字节，奇数采样放高半字节
            let nibble = (code & 0x0F) as u8;
            let byte_pos = HEADER_BYTES + (sample_idx >> 1);
            if sample_idx & 1 == 0 {
                out[byte_pos] = nibble;
            } else {
                out[byte_pos] = (out[byte_pos] & 0x0F) | (nibble << 4);
            }
        }
        Some(out)
    }
}

/// IMA ADPCM 解码器；每帧从 3 字节状态头恢复 predictor/index，帧间无隐式状态。
#[derive(Default)]
pub struct AdpcmDecoder;

impl AdpcmDecoder {
    pub fn new() -> Self {
        Self
    }

    pub fn reset(&mut self) {}

    /// 从帧头恢复 predictor/index 并将 ADPCM 负载解码为 i16 PCM；数据不足一帧返回 None。
    pub fn decode(&mut self, data: &[u8]) -> Option<Vec<i16>> {
        if data.len() <= HEADER_BYTES {
            return None;
        }
        let raw_predictor = (data[0] as u16) | ((data[1] as u16) << 8);
        let mut predictor = raw_predictor as i16 as i32;
        let mut index = (data[2] as i32).clamp(0, MAX_INDEX as i32);
        let payload_bytes = data.len() - HEADER_BYTES;
        let mut out: Vec<i16> = Vec::with_capacity(payload_bytes * 2);
        for &b in &data[HEADER_BYTES..] {
            for half in 0..2 {
                let code = if half == 0 { (b & 0x0F) as i32 } else { ((b >> 4) & 0x0F) as i32 };
                let eff_index = (index + (code >> 2)).clamp(0, MAX_INDEX as i32) as usize;
                let eff_step = STEP_TABLE[eff_index];
                // 与编码端一致的重建公式：按码字放大步长并叠加符号，结果夹紧到 16bit 有符号范围
                let mut recon = if code & 1 != 0 { eff_step } else { eff_step >> 1 };
                if code & 4 != 0 {
                    recon *= 2;
                }
                if code & 8 != 0 {
                    recon *= 4;
                }
                predictor += if code & 2 != 0 { -recon } else { recon };
                predictor = predictor.clamp(-32768, 32767);
                index = (index + STEP_INDEX[(code & 0x0F) as usize]).clamp(0, MAX_INDEX as i32);
                out.push(predictor as i16);
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(len: usize, freq: f32, amp: f32) -> Vec<i16> {
        (0..len)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                ((t * freq * std::f32::consts::TAU).sin() * amp * 32767.0)
                    .clamp(-32768.0, 32767.0) as i16
            })
            .collect()
    }

    #[test]
    fn roundtrip_preserves_waveform_shape() {
        let input = sine(1920, 440.0, 0.5); // 20ms 单声道 48k
        let mut enc = AdpcmEncoder::new();
        let mut dec = AdpcmDecoder::new();
        let a = enc.encode(&input).unwrap();
        let b = enc.encode(&input[..960]).unwrap();
        // 20ms = 960 采样 → 480 nibble 字节 + 3 字节头 = 483（单声道）
        assert_eq!(a.len(), 3 + 960);
        assert_eq!(b.len(), 3 + 480);
        let out = dec.decode(&a).unwrap();
        assert_eq!(out.len(), 1920);
        // 误差应在合理范围内（ADPCM 4:1 压缩，SNR 不错）
        let mut sig = 0f64;
        let mut err = 0f64;
        for (x, y) in input.iter().zip(out.iter()) {
            sig += (*x as f64) * (*x as f64);
            let d = *x as f64 - *y as f64;
            err += d * d;
        }
        let snr_db = 10.0 * (sig / err.max(1.0)).log10();
        assert!(snr_db > 25.0, "SNR too low: {snr_db}");
    }

    #[test]
    fn stereo_frame_size_matches_protocol() {
        // 20ms 立体声 48k：1920 采样/声道 × 2 = 3840 采样 → 1920 nibble 字节 + 3 字节头 = 1923
        let input = sine(3840, 440.0, 0.5);
        let mut enc = AdpcmEncoder::new();
        let out = enc.encode(&input).unwrap();
        assert_eq!(out.len(), 1923);
        let mut dec = AdpcmDecoder::new();
        assert_eq!(dec.decode(&out).unwrap().len(), 3840);
        assert!(dec.decode(&[0u8; 3]).is_none());
    }

    #[test]
    fn frame_header_allows_independent_resync() {
        let input = sine(960, 1000.0, 0.8);
        let mut enc = AdpcmEncoder::new();
        let first = enc.encode(&input).unwrap();
        let second = enc.encode(&input).unwrap();
        let mut dec = AdpcmDecoder::new();
        // 跳过 first 直接解 second 也能得到完整长度
        let out = dec.decode(&second).unwrap();
        // 输入 960 采样（单声道），解码同样得到 960 个采样
        assert_eq!(out.len(), 960);
        assert_ne!(first, second); // 状态头不同（跨帧 predictor 连续）
    }
}
