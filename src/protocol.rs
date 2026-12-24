//! 协议 v2 编解码（与 Android 端 1.1.x 的 `core/Protocol.kt` 保持一致）。
//!
//! 所有整数均为小端序；固定包头 32 字节：
//! magic(4) + version(1) + type(1) + flags(2) + sessionId(8) + peerId(2) + dstId(2) + seq(4) + timestampUs(8)。

/// 协议魔数 "MSNC"。
pub const MAGIC: u32 = 0x4D53_4E43;
/// 协议版本号（v2，对应 Android 1.1.x）；不一致的包一律丢弃。
pub const VERSION: u8 = 2;
/// 固定包头长度（字节）。
pub const HEADER_SIZE: usize = 32;
/// 单个 UDP 包允许的最大字节数。
pub const MAX_PACKET_BYTES: usize = 1500;
/// 音频/控制 UDP 端口。
pub const AUDIO_PORT: u16 = 57421;
/// 自动发现（BEACON/PROBE）UDP 端口。
pub const DISCOVERY_PORT: u16 = 57430;
/// 广播目标 peerId。
pub const BROADCAST_ID: u16 = 0xFFFF;
/// 源端固定 peerId。
pub const SOURCE_PEER_ID: u16 = 0;
/// 尚未分配 / 无效 peerId。
pub const INVALID_PEER_ID: u16 = 0xFFFF;
/// 可分配 peerId 上界（1..=65534）。
pub const MAX_PEER_ID: u16 = 65534;
/// AUDIO 包头 flags：负载为 ADPCM 帧。
pub const FLAG_ADPCM: u16 = 1;
/// AUDIO 包头 flags：负载为无损 PCM 帧。
pub const FLAG_PCM: u16 = 2;

/// 协议包类型及线上编码。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PacketType {
    Audio,
    Hello,
    HelloAck,
    Ping,
    Pong,
    Stats,
    SetDelay,
    Beacon,
    Probe,
    McastProbe,
    McastAck,
    SetTransport,
}

impl PacketType {
    pub fn code(self) -> u8 {
        match self {
            PacketType::Audio => 1,
            PacketType::Hello => 2,
            PacketType::HelloAck => 3,
            PacketType::Ping => 4,
            PacketType::Pong => 5,
            PacketType::Stats => 6,
            PacketType::SetDelay => 7,
            PacketType::Beacon => 8,
            PacketType::Probe => 9,
            PacketType::McastProbe => 10,
            PacketType::McastAck => 11,
            PacketType::SetTransport => 12,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => PacketType::Audio,
            2 => PacketType::Hello,
            3 => PacketType::HelloAck,
            4 => PacketType::Ping,
            5 => PacketType::Pong,
            6 => PacketType::Stats,
            7 => PacketType::SetDelay,
            8 => PacketType::Beacon,
            9 => PacketType::Probe,
            10 => PacketType::McastProbe,
            11 => PacketType::McastAck,
            12 => PacketType::SetTransport,
            _ => return None,
        })
    }
}

/// 统一包结构：固定 32 字节头 + 负载。时间字段均为各自时钟的微秒时间戳。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub ptype: PacketType,
    pub flags: u16,
    pub session_id: u64,
    pub peer_id: u16,
    pub dst_id: u16,
    pub seq: u32,
    pub timestamp_us: i64,
    pub payload: Vec<u8>,
}

impl Packet {
    /// 构造一个 flags=0 的控制包。
    pub fn control(
        ptype: PacketType,
        session_id: u64,
        peer_id: u16,
        dst_id: u16,
        seq: u32,
        timestamp_us: i64,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            ptype,
            flags: 0,
            session_id,
            peer_id,
            dst_id,
            seq,
            timestamp_us,
            payload,
        }
    }

    /// 按小端序编码为 包头 + 负载。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_SIZE + self.payload.len());
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.push(VERSION);
        out.push(self.ptype.code());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.session_id.to_le_bytes());
        out.extend_from_slice(&self.peer_id.to_le_bytes());
        out.extend_from_slice(&self.dst_id.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(self.timestamp_us as u64).to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// 严格解码：长度不足/超限、magic/version/type 不匹配一律返回 None，绝不 panic。
    pub fn decode(data: &[u8]) -> Option<Packet> {
        if data.len() < HEADER_SIZE || data.len() > MAX_PACKET_BYTES {
            return None;
        }
        if u32::from_le_bytes([data[0], data[1], data[2], data[3]]) != MAGIC {
            return None;
        }
        if data[4] != VERSION {
            return None;
        }
        let ptype = PacketType::from_code(data[5])?;
        let flags = u16::from_le_bytes([data[6], data[7]]);
        let session_id = u64::from_le_bytes(data[8..16].try_into().ok()?);
        let peer_id = u16::from_le_bytes([data[16], data[17]]);
        let dst_id = u16::from_le_bytes([data[18], data[19]]);
        let seq = u32::from_le_bytes([data[20], data[21], data[22], data[23]]);
        let ts = u64::from_le_bytes(data[24..32].try_into().ok()?);
        Some(Packet {
            ptype,
            flags,
            session_id,
            peer_id,
            dst_id,
            seq,
            timestamp_us: ts as i64,
            payload: data[HEADER_SIZE..].to_vec(),
        })
    }
}

// ---------- 负载编解码（全部严格校验精确长度） ----------

/// HELLO 负载（20 字节）：deviceId[16] + localPort(u16) + preferredDelayMs(u16)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloPayload {
    pub device_id: [u8; 16],
    pub local_port: u16,
    pub preferred_delay_ms: u16,
}

impl HelloPayload {
    pub const SIZE: usize = 20;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.extend_from_slice(&self.device_id);
        out.extend_from_slice(&self.local_port.to_le_bytes());
        out.extend_from_slice(&self.preferred_delay_ms.to_le_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        let mut device_id = [0u8; 16];
        device_id.copy_from_slice(&data[0..16]);
        let local_port = u16::from_le_bytes([data[16], data[17]]);
        let preferred_delay_ms = u16::from_le_bytes([data[18], data[19]]);
        Some(Self {
            device_id,
            local_port,
            preferred_delay_ms,
        })
    }
}

/// HELLO_ACK 负载（20 字节）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloAckPayload {
    pub assigned_peer_id: u16,
    pub delay_ms: u16,
    pub delay_epoch: u32,
    pub audio_format: u8,
    pub frame_duration_ms: u8,
    pub bitrate_kbps: u16,
    pub transport_policy: u8,
    pub transport_mode: u8,
    /// IPv4 主机序 u32（如 239.255.1.100 = 0xEFFF0164）；线路上按 a.b.c.d 字节顺序写入。
    pub multicast_group: u32,
    pub multicast_port: u16,
}

impl HelloAckPayload {
    pub const SIZE: usize = 20;
    pub const FORMAT_OPUS: u8 = 0;
    pub const FORMAT_ADPCM: u8 = 1;
    pub const FORMAT_PCM: u8 = 2;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.extend_from_slice(&self.assigned_peer_id.to_le_bytes());
        out.extend_from_slice(&self.delay_ms.to_le_bytes());
        out.extend_from_slice(&self.delay_epoch.to_le_bytes());
        out.push(self.audio_format);
        out.push(self.frame_duration_ms);
        out.extend_from_slice(&self.bitrate_kbps.to_le_bytes());
        out.push(self.transport_policy);
        out.push(self.transport_mode);
        // IPv4 a.b.c.d 按字节顺序写入：即 u32 的大端字节
        out.extend_from_slice(&self.multicast_group.to_be_bytes());
        out.extend_from_slice(&self.multicast_port.to_le_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        let assigned_peer_id = u16::from_le_bytes([data[0], data[1]]);
        let delay_ms = u16::from_le_bytes([data[2], data[3]]);
        let delay_epoch = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let audio_format = data[8];
        let frame_duration_ms = data[9];
        let bitrate_kbps = u16::from_le_bytes([data[10], data[11]]);
        let transport_policy = data[12];
        let transport_mode = data[13];
        let multicast_group = u32::from_be_bytes([data[14], data[15], data[16], data[17]]);
        let multicast_port = u16::from_le_bytes([data[18], data[19]]);
        // 策略/模式取值非法时整包解码失败
        if transport_policy > 2 || transport_mode > 1 {
            return None;
        }
        Some(Self {
            assigned_peer_id,
            delay_ms,
            delay_epoch,
            audio_format,
            frame_duration_ms,
            bitrate_kbps,
            transport_policy,
            transport_mode,
            multicast_group,
            multicast_port,
        })
    }
}

/// PONG 负载（30 字节）：echoT1(u64) + t2(u64) + t3(u64) + delayMs(u16) + delayEpoch(u32)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PongPayload {
    pub echo_t1: i64,
    pub t2: i64,
    pub t3: i64,
    pub delay_ms: u16,
    pub delay_epoch: u32,
}

impl PongPayload {
    pub const SIZE: usize = 30;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.extend_from_slice(&(self.echo_t1 as u64).to_le_bytes());
        out.extend_from_slice(&(self.t2 as u64).to_le_bytes());
        out.extend_from_slice(&(self.t3 as u64).to_le_bytes());
        out.extend_from_slice(&self.delay_ms.to_le_bytes());
        out.extend_from_slice(&self.delay_epoch.to_le_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        Some(Self {
            echo_t1: u64::from_le_bytes(data[0..8].try_into().ok()?) as i64,
            t2: u64::from_le_bytes(data[8..16].try_into().ok()?) as i64,
            t3: u64::from_le_bytes(data[16..24].try_into().ok()?) as i64,
            delay_ms: u16::from_le_bytes([data[24], data[25]]),
            delay_epoch: u32::from_le_bytes([data[26], data[27], data[28], data[29]]),
        })
    }
}

/// STATS 负载（18 字节）：9 个 u16 字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct StatsPayload {
    pub max_transit_ms: u16,
    pub jitter_ms: u16,
    pub late_frames: u16,
    pub loss_frames: u16,
    pub underruns: u16,
    pub buffered_frames: u16,
    pub suggested_delay_ms: u16,
    pub rtt_ms: u16,
    pub multicast_rx_frames: u16,
}

impl StatsPayload {
    pub const SIZE: usize = 18;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        for v in [
            self.max_transit_ms,
            self.jitter_ms,
            self.late_frames,
            self.loss_frames,
            self.underruns,
            self.buffered_frames,
            self.suggested_delay_ms,
            self.rtt_ms,
            self.multicast_rx_frames,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        let u = |i: usize| u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]);
        Some(Self {
            max_transit_ms: u(0),
            jitter_ms: u(1),
            late_frames: u(2),
            loss_frames: u(3),
            underruns: u(4),
            buffered_frames: u(5),
            suggested_delay_ms: u(6),
            rtt_ms: u(7),
            multicast_rx_frames: u(8),
        })
    }
}

/// MCAST_PROBE / MCAST_ACK 负载（4 字节）：probeSeq(u32)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McastSeqPayload {
    pub probe_seq: u32,
}

impl McastSeqPayload {
    pub const SIZE: usize = 4;

    pub fn encode(&self) -> Vec<u8> {
        self.probe_seq.to_le_bytes().to_vec()
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        Some(Self {
            probe_seq: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        })
    }
}

/// SET_DELAY 负载（6 字节）：delayMs(u16) + delayEpoch(u32)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetDelayPayload {
    pub delay_ms: u16,
    pub delay_epoch: u32,
}

impl SetDelayPayload {
    pub const SIZE: usize = 6;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.extend_from_slice(&self.delay_ms.to_le_bytes());
        out.extend_from_slice(&self.delay_epoch.to_le_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        Some(Self {
            delay_ms: u16::from_le_bytes([data[0], data[1]]),
            delay_epoch: u32::from_le_bytes([data[2], data[3], data[4], data[5]]),
        })
    }
}

/// SET_TRANSPORT 负载（5 字节）：transportMode(u8) + epoch(u32)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetTransportPayload {
    pub transport_mode: u8,
    pub epoch: u32,
}

impl SetTransportPayload {
    pub const SIZE: usize = 5;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE);
        out.push(self.transport_mode);
        out.extend_from_slice(&self.epoch.to_le_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != Self::SIZE {
            return None;
        }
        let transport_mode = data[0];
        if transport_mode > 1 {
            return None;
        }
        Some(Self {
            transport_mode,
            epoch: u32::from_le_bytes([data[1], data[2], data[3], data[4]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_roundtrip_and_rejects_bad_input() {
        let p = Packet::control(PacketType::Ping, 42, 7, 0, 3, 123456, vec![]);
        let raw = p.encode();
        assert_eq!(raw.len(), HEADER_SIZE);
        // 与 Android 一致：MAGIC 0x4D534E43 按小端写入，线缆字节序为 43 4E 53 4D
        assert_eq!(&raw[0..4], &[0x43, 0x4E, 0x53, 0x4D]);
        assert_eq!(raw[4], 2);
        assert_eq!(raw[5], 4);
        assert_eq!(Packet::decode(&raw), Some(p.clone()));
        // 长度不足 / 版本错误 / 魔数错误 / 未知类型
        assert!(Packet::decode(&raw[..31]).is_none());
        let mut bad = raw.clone();
        bad[4] = 1;
        assert!(Packet::decode(&bad).is_none());
        let mut bad = raw.clone();
        bad[0] = b'X';
        assert!(Packet::decode(&bad).is_none());
        let mut bad = raw.clone();
        bad[5] = 99;
        assert!(Packet::decode(&bad).is_none());
        // 超过最大包长
        let mut big = raw.clone();
        big.resize(MAX_PACKET_BYTES + 1, 0);
        assert!(Packet::decode(&big).is_none());
    }

    #[test]
    fn hello_ack_encodes_multicast_group_in_network_byte_order() {
        let ack = HelloAckPayload {
            assigned_peer_id: 3,
            delay_ms: 160,
            delay_epoch: 1,
            audio_format: 0,
            frame_duration_ms: 20,
            bitrate_kbps: 256,
            transport_policy: 0,
            transport_mode: 0,
            multicast_group: 0xEFFF_0164,
            multicast_port: 57421,
        };
        let raw = ack.encode();
        assert_eq!(raw.len(), HelloAckPayload::SIZE);
        assert_eq!(&raw[14..18], &[0xEF, 0xFF, 0x01, 0x64]);
        assert_eq!(HelloAckPayload::decode(&raw), Some(ack));
        // 非法 policy / mode 拒绝
        let mut bad = raw.clone();
        bad[12] = 3;
        assert!(HelloAckPayload::decode(&bad).is_none());
        let mut bad = raw.clone();
        bad[13] = 2;
        assert!(HelloAckPayload::decode(&bad).is_none());
        // 长度必须精确
        assert!(HelloAckPayload::decode(&raw[..19]).is_none());
    }

    #[test]
    fn payload_sizes_are_strict() {
        let hello = HelloPayload {
            device_id: [7u8; 16],
            local_port: 57421,
            preferred_delay_ms: 0,
        };
        let raw = hello.encode();
        assert_eq!(raw.len(), 20);
        assert_eq!(HelloPayload::decode(&raw), Some(hello.clone()));
        assert!(HelloPayload::decode(&raw[..19]).is_none());
        assert!(HelloPayload::decode(&[raw.as_slice(), &[0]].concat()).is_none());

        let pong = PongPayload {
            echo_t1: 111,
            t2: 222,
            t3: 333,
            delay_ms: 200,
            delay_epoch: 5,
        };
        assert_eq!(PongPayload::decode(&pong.encode()), Some(pong));
        assert!(PongPayload::decode(&[0u8; 29]).is_none());

        let stats = StatsPayload {
            max_transit_ms: 1,
            jitter_ms: 2,
            late_frames: 3,
            loss_frames: 4,
            underruns: 5,
            buffered_frames: 6,
            suggested_delay_ms: 7,
            rtt_ms: 8,
            multicast_rx_frames: 9,
        };
        assert_eq!(StatsPayload::decode(&stats.encode()), Some(stats));
        assert!(StatsPayload::decode(&[0u8; 17]).is_none());

        let st = SetTransportPayload {
            transport_mode: 1,
            epoch: 0x0102_0304,
        };
        assert_eq!(st.encode(), vec![1, 4, 3, 2, 1]);
        assert_eq!(SetTransportPayload::decode(&st.encode()), Some(st));
        assert!(SetTransportPayload::decode(&[2, 0, 0, 0, 0]).is_none());

        let sd = SetDelayPayload {
            delay_ms: 300,
            delay_epoch: 9,
        };
        assert_eq!(SetDelayPayload::decode(&sd.encode()), Some(sd));
        let m = McastSeqPayload { probe_seq: 77 };
        assert_eq!(McastSeqPayload::decode(&m.encode()), Some(m));
    }
}
