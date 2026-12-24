//! 音质档位与传输策略/模式（与 Android 端 `core/AudioQuality.kt` 一致）。

/// 音质档位：发送端选择，会话级统一；ADPCM 仅作编码失败兜底，不在档位中。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioQuality {
    /// 无损：PCM 48kHz/16bit 直通，5ms/帧，约 1536kbps。
    Lossless,
    /// 高：Opus 384kbps，20ms/帧。
    High,
    /// 标准：Opus 256kbps，20ms/帧（默认）。
    Standard,
    /// 省流：Opus 128kbps，20ms/帧。
    Low,
}

impl AudioQuality {
    pub const DEFAULT: AudioQuality = AudioQuality::Standard;
    pub const ALL: [AudioQuality; 4] = [
        AudioQuality::Lossless,
        AudioQuality::High,
        AudioQuality::Standard,
        AudioQuality::Low,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            AudioQuality::Lossless => "无损",
            AudioQuality::High => "高",
            AudioQuality::Standard => "标准",
            AudioQuality::Low => "省流",
        }
    }

    pub fn frame_duration_ms(self) -> u8 {
        match self {
            AudioQuality::Lossless => 5,
            _ => 20,
        }
    }

    pub fn bitrate_kbps(self) -> u16 {
        match self {
            AudioQuality::Lossless => 1536,
            AudioQuality::High => 384,
            AudioQuality::Standard => 256,
            AudioQuality::Low => 128,
        }
    }

    pub fn is_pcm(self) -> bool {
        matches!(self, AudioQuality::Lossless)
    }

    pub fn opus_bitrate_bps(self) -> Option<i32> {
        match self {
            AudioQuality::Lossless => None,
            AudioQuality::High => Some(384_000),
            AudioQuality::Standard => Some(256_000),
            AudioQuality::Low => Some(128_000),
        }
    }
}

/// 音频传输策略：自动（优先组播，异常回退单播）/ 强制组播 / 强制单播。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TransportPolicy {
    Auto,
    Multicast,
    Unicast,
}

impl TransportPolicy {
    pub const DEFAULT: TransportPolicy = TransportPolicy::Auto;
    pub const ALL: [TransportPolicy; 3] = [
        TransportPolicy::Auto,
        TransportPolicy::Multicast,
        TransportPolicy::Unicast,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            TransportPolicy::Auto => "自动",
            TransportPolicy::Multicast => "组播",
            TransportPolicy::Unicast => "单播",
        }
    }

    /// 协议 ordinal：0=自动，1=组播，2=单播。
    pub fn ordinal(self) -> u8 {
        match self {
            TransportPolicy::Auto => 0,
            TransportPolicy::Multicast => 1,
            TransportPolicy::Unicast => 2,
        }
    }

    pub fn from_ordinal(v: u8) -> Option<Self> {
        match v {
            0 => Some(TransportPolicy::Auto),
            1 => Some(TransportPolicy::Multicast),
            2 => Some(TransportPolicy::Unicast),
            _ => None,
        }
    }
}

impl Default for TransportPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// 当前会话实际生效的音频传输方式。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TransportMode {
    Unicast,
    Multicast,
}

impl TransportMode {
    /// 协议 ordinal：0=单播，1=组播。
    pub fn ordinal(self) -> u8 {
        match self {
            TransportMode::Unicast => 0,
            TransportMode::Multicast => 1,
        }
    }

    pub fn from_ordinal(v: u8) -> Option<Self> {
        match v {
            0 => Some(TransportMode::Unicast),
            1 => Some(TransportMode::Multicast),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            TransportMode::Unicast => "单播",
            TransportMode::Multicast => "组播",
        }
    }
}
