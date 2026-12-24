//! 纯 Rust Opus 编解码封装（opus-pure，无 C 依赖）：固定 48kHz 立体声 16bit、20ms 帧。

pub const OPUS_SAMPLE_RATE: i32 = 48_000;
pub const OPUS_CHANNELS: usize = 2;
/// 20ms @ 48kHz 每声道采样数。
pub const OPUS_FRAME_SAMPLES: usize = 960;
/// 单帧最大字节数（协议单包上限 1500 内）。
const MAX_OPUS_PACKET: usize = 1500;

/// Opus 解码器：输入原始 Opus 包（Android 端 MediaCodec 输出），输出 i16 交错 PCM。
pub struct OpusDecoder {
    inner: opus_pure::OpusDecoder,
    out: Vec<i16>,
}

impl OpusDecoder {
    pub fn new() -> Result<Self, String> {
        let inner = opus_pure::OpusDecoder::new(OPUS_SAMPLE_RATE, OPUS_CHANNELS)
            .map_err(|e| format!("Opus 解码器初始化失败：{e:?}"))?;
        Ok(Self {
            inner,
            out: vec![0i16; OPUS_FRAME_SAMPLES * OPUS_CHANNELS],
        })
    }

    /// 解码一个 20ms Opus 包，返回 i16 交错 PCM（长度 = 解码出的每声道采样数 × 声道数）。
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, String> {
        let n = self
            .inner
            .decode_s16(packet, OPUS_FRAME_SAMPLES, &mut self.out)
            .map_err(|e| format!("Opus 解码失败：{e:?}"))?;
        Ok(self.out[..n * OPUS_CHANNELS].to_vec())
    }
}

/// Opus 编码器：输入 20ms 48kHz 立体声 i16 PCM，输出 Opus 包。
pub struct OpusEncoder {
    inner: opus_pure::OpusEncoder,
    bitrate_bps: i32,
    out: Vec<u8>,
}

impl OpusEncoder {
    pub fn new(bitrate_bps: i32) -> Result<Self, String> {
        let mut inner = opus_pure::OpusEncoder::new(
            OPUS_SAMPLE_RATE,
            OPUS_CHANNELS,
            opus_pure::Application::Audio,
        )
        .map_err(|e| format!("Opus 编码器初始化失败：{e:?}"))?;
        inner.bitrate_bps = bitrate_bps;
        inner.complexity = 10;
        Ok(Self {
            inner,
            bitrate_bps,
            out: vec![0u8; MAX_OPUS_PACKET],
        })
    }

    /// 编码一帧 20ms PCM（必须为 960 采样/声道 × 2 声道 = 1920 个 i16）。
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, String> {
        if pcm.len() < OPUS_FRAME_SAMPLES * OPUS_CHANNELS {
            return Err("Opus 编码输入不足 20ms".to_string());
        }
        let n = self
            .inner
            .encode_s16(pcm, OPUS_FRAME_SAMPLES, &mut self.out)
            .map_err(|e| format!("Opus 编码失败：{e:?}"))?;
        Ok(self.out[..n].to_vec())
    }

    pub fn bitrate_bps(&self) -> i32 {
        self.bitrate_bps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_stereo(samples_per_channel: usize, freq: f32) -> Vec<i16> {
        let mut v = Vec::with_capacity(samples_per_channel * 2);
        for i in 0..samples_per_channel {
            let t = i as f32 / OPUS_SAMPLE_RATE as f32;
            let s = ((t * freq * std::f32::consts::TAU).sin() * 0.5 * 32767.0) as i16;
            v.push(s);
            v.push(s);
        }
        v
    }

    #[test]
    fn opus_roundtrip_20ms_frames() {
        let mut enc = OpusEncoder::new(256_000).unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let pcm = sine_stereo(OPUS_FRAME_SAMPLES, 440.0);
        let packet = enc.encode(&pcm).unwrap();
        assert!(!packet.is_empty());
        assert!(packet.len() <= MAX_OPUS_PACKET);
        let out = dec.decode(&packet).unwrap();
        assert_eq!(out.len(), OPUS_FRAME_SAMPLES * 2);
        // 解码输出应有明显能量（非静音）
        let rms: f64 = (out.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / out.len() as f64).sqrt();
        assert!(rms > 3000.0, "rms too low: {rms}");
    }

    #[test]
    fn opus_bitrates_high_and_low() {
        for br in [384_000, 256_000, 128_000] {
            let mut enc = OpusEncoder::new(br).unwrap();
            let pcm = sine_stereo(OPUS_FRAME_SAMPLES, 1000.0);
            let packet = enc.encode(&pcm).unwrap();
            assert!(!packet.is_empty(), "bitrate {br} produced empty packet");
        }
    }

    #[test]
    fn opus_decoder_rejects_garbage_without_panic() {
        let mut dec = OpusDecoder::new().unwrap();
        // 随机垃圾包应返回 Err 或可解码结果，但绝不 panic
        let _ = dec.decode(&[0xFF, 0x03]);
        let _ = dec.decode(&[]);
    }
}
