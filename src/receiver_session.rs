//! 接收端会话状态机（对应 Android `core/ReceiverSession.kt`，纯逻辑、无平台依赖）。
//!
//! - HELLO 握手（每 300ms 重试）→ HELLO_ACK（v2 20B：协商帧时长/码率/传输策略与组播地址）；
//! - PING/PONG 时钟同步（未就绪 50ms、就绪后 1s，5s 未就绪重连）；
//! - 协议 v2 组播控制：收到 MCAST_PROBE 单播回 MCAST_ACK（同 probeSeq 去重）；SET_TRANSPORT 按 epoch 切换；
//! - 每 1s 上报 STATS v2；2.5s 无源包/无音频帧进入重连（组播策略下不按音频超时重连）；
//! - 仅接受来自源 IP 的包（忽略端口），严格校验 sessionId/peerId/dstId。

use std::collections::VecDeque;
use std::net::SocketAddr;

use crate::clock_sync::ClockSync;
use crate::jitter::{Frame, JitterBuffer};
use crate::protocol::*;
use crate::quality::{TransportMode, TransportPolicy};
use crate::stats::{ReceiverStats, StatsWindow};
use crate::timeline::DECODE_LEAD_US;

pub const HELLO_RETRY_US: i64 = 300_000;
pub const PING_INTERVAL_US: i64 = 1_000_000;
pub const FAST_PING_INTERVAL_US: i64 = 50_000;
pub const CLOCK_READY_TIMEOUT_US: i64 = 5_000_000;
pub const STATS_INTERVAL_US: i64 = 1_000_000;
pub const SOURCE_TIMEOUT_US: i64 = 2_500_000;
pub const UNDERRUN_SUPPRESS_US: i64 = 120_000;
pub const PING_VALID_US: i64 = 5_000_000;
const INITIAL_DELAY_MS: i32 = 160;
const MIN_DELAY_MS: i32 = 150;
const MAX_DELAY_MS: i32 = 3000;
const DEFAULT_FRAME_DURATION_MS: u8 = 20;
const DEFAULT_BITRATE_KBPS: u16 = 256;

/// 会话状态：连接中 → 已连接 → 重连中（重连成功后回到已连接）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReceiverState {
    Connecting,
    Connected,
    Reconnecting,
}

impl ReceiverState {
    pub fn display_name(self) -> &'static str {
        match self {
            ReceiverState::Connecting => "连接中",
            ReceiverState::Connected => "已连接 · 同步中",
            ReceiverState::Reconnecting => "重连中",
        }
    }
}

/// 接收端状态快照，供 UI 与状态发布读取。
#[derive(Clone, Debug)]
pub struct ReceiverSnapshot {
    pub state: ReceiverState,
    pub session_id: u64,
    pub my_peer_id: u16,
    pub delay_ms: i32,
    pub delay_epoch: u32,
    pub clock_ready: bool,
    pub rtt_ms: i64,
    pub jitter_ms: i64,
    pub max_transit_ms: i64,
    pub buffered_frames: usize,
    pub received_frames: u64,
    pub played_frames: u64,
    pub late_frames: i64,
    pub loss_frames: i64,
    pub underruns: i64,
    pub last_suggested_delay_ms: i32,
    pub is_adpcm: bool,
    pub reconnect_count: u32,
    pub session_generation: u32,
    pub frame_duration_ms: u8,
    pub bitrate_kbps: u16,
    pub is_pcm: bool,
    pub transport_policy: TransportPolicy,
    pub transport_mode: TransportMode,
    pub multicast_group: u32,
    pub multicast_port: u16,
    pub transport_epoch: u32,
}

struct PingEntry {
    t1: i64,
    sent_us: i64,
}

type SendFn = Box<dyn Fn(&[u8], SocketAddr) + Send>;
type MulticastControlFn = Box<dyn Fn(bool, u32, u16) + Send>;

pub struct ReceiverSession {
    pub device_id: [u8; 16],
    source_addr: SocketAddr,
    local_port: u16,
    send: SendFn,
    preferred_delay_ms: u16,
    on_multicast_control: MulticastControlFn,

    clock_sync: ClockSync,
    stats: ReceiverStats,
    jitter: JitterBuffer,
    pending_pings: VecDeque<PingEntry>,

    state: ReceiverState,
    session_id: u64,
    my_peer_id: u16,
    delay_ms: i32,
    delay_epoch: u32,
    is_adpcm: bool,
    audio_format: u8,
    frame_duration_ms: u8,
    bitrate_kbps: u16,
    is_pcm: bool,
    transport_policy: TransportPolicy,
    transport_mode: TransportMode,
    transport_epoch: u32,
    multicast_group: u32,
    multicast_port: u16,

    last_probe_seq_acked: i64,
    last_source_packet_us: i64,
    last_audio_frame_us: i64,
    last_hello_sent_us: i64,
    last_ping_sent_us: i64,
    last_stats_sent_us: i64,
    connected_at_us: i64,
    last_sink_latency_us: i64,
    received_frames: u64,
    played_frames: u64,
    reconnect_count: u32,
    session_generation: u32,
    fast_align: bool,
    last_suggested_delay_ms: i32,
    last_window_jitter_ms: i32,
    last_window_max_transit_ms: i32,
    synced_jitter_late_drops: u64,
    underrun_suppress_until_us: i64,
    dropped_packets: u64,
}

impl ReceiverSession {
    pub fn new<F, M>(
        device_id: [u8; 16],
        source_addr: SocketAddr,
        local_port: u16,
        preferred_delay_ms: u16,
        send: F,
        on_multicast_control: M,
    ) -> Self
    where
        F: Fn(&[u8], SocketAddr) + Send + 'static,
        M: Fn(bool, u32, u16) + Send + 'static,
    {
        Self {
            device_id,
            source_addr,
            local_port,
            send: Box::new(send),
            preferred_delay_ms,
            on_multicast_control: Box::new(on_multicast_control),
            clock_sync: ClockSync::new(),
            stats: ReceiverStats::new(),
            jitter: JitterBuffer::new(),
            pending_pings: VecDeque::new(),
            state: ReceiverState::Connecting,
            session_id: 0,
            my_peer_id: INVALID_PEER_ID,
            delay_ms: INITIAL_DELAY_MS,
            delay_epoch: 0,
            is_adpcm: false,
            audio_format: HelloAckPayload::FORMAT_OPUS,
            frame_duration_ms: DEFAULT_FRAME_DURATION_MS,
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            is_pcm: false,
            transport_policy: TransportPolicy::Auto,
            transport_mode: TransportMode::Unicast,
            transport_epoch: 0,
            multicast_group: 0,
            multicast_port: 0,
            last_probe_seq_acked: -1,
            last_source_packet_us: 0,
            last_audio_frame_us: 0,
            last_hello_sent_us: 0,
            last_ping_sent_us: 0,
            last_stats_sent_us: 0,
            connected_at_us: 0,
            last_sink_latency_us: 0,
            received_frames: 0,
            played_frames: 0,
            reconnect_count: 0,
            session_generation: 0,
            fast_align: false,
            last_suggested_delay_ms: 0,
            last_window_jitter_ms: 0,
            last_window_max_transit_ms: 0,
            synced_jitter_late_drops: 0,
            underrun_suppress_until_us: i64::MIN / 2,
            dropped_packets: 0,
        }
    }

    /// 当前丢弃的非法包计数（诊断用）。
    pub fn dropped_packets(&self) -> u64 {
        self.dropped_packets
    }

    /// 启动/重置会话：清空全部状态并立即发送 HELLO。
    pub fn start(&mut self, now: i64) {
        self.state = ReceiverState::Connecting;
        self.session_id = 0;
        self.my_peer_id = INVALID_PEER_ID;
        self.delay_ms = INITIAL_DELAY_MS;
        self.delay_epoch = 0;
        self.reset_negotiated();
        self.clock_sync.reset();
        self.jitter.clear();
        self.jitter.reset_stats();
        self.stats.reset();
        self.pending_pings.clear();
        self.synced_jitter_late_drops = 0;
        self.received_frames = 0;
        self.played_frames = 0;
        self.reconnect_count = 0;
        self.session_generation = 0;
        self.fast_align = false;
        self.last_suggested_delay_ms = 0;
        self.last_window_jitter_ms = 0;
        self.last_window_max_transit_ms = 0;
        self.underrun_suppress_until_us = i64::MIN / 2;
        self.dropped_packets = 0;
        self.last_source_packet_us = 0;
        self.last_audio_frame_us = 0;
        self.last_hello_sent_us = 0;
        self.last_ping_sent_us = 0;
        self.last_stats_sent_us = 0;
        self.connected_at_us = 0;
        self.last_sink_latency_us = 0;
        self.send_hello(now);
    }

    /// 入口：校验源 IP 后解码分发。HELLO_ACK 始终处理；其余包要求已连接且 sessionId/peerId 匹配。
    pub fn on_packet(&mut self, data: &[u8], from: SocketAddr, now: i64) {
        if from.ip() != self.source_addr.ip() {
            self.dropped_packets += 1;
            return;
        }
        let Some(pkt) = Packet::decode(data) else {
            self.dropped_packets += 1;
            return;
        };
        if pkt.ptype == PacketType::HelloAck {
            self.handle_hello_ack(&pkt, now);
            return;
        }
        if self.state != ReceiverState::Connected
            || self.session_id == 0
            || pkt.session_id != self.session_id
            || pkt.peer_id != SOURCE_PEER_ID
        {
            self.dropped_packets += 1;
            return;
        }
        match pkt.ptype {
            PacketType::Audio => self.handle_audio(&pkt, now),
            PacketType::Pong => self.handle_pong(&pkt, now),
            PacketType::SetDelay => self.handle_set_delay(&pkt, now),
            PacketType::McastProbe => self.handle_mcast_probe(&pkt, now),
            PacketType::SetTransport => self.handle_set_transport(&pkt, now),
            _ => self.dropped_packets += 1,
        }
    }

    fn handle_hello_ack(&mut self, pkt: &Packet, now: i64) {
        if pkt.session_id == 0 || pkt.peer_id != SOURCE_PEER_ID || pkt.dst_id == 0 {
            self.dropped_packets += 1;
            return;
        }
        let Some(ack) = HelloAckPayload::decode(&pkt.payload) else {
            self.dropped_packets += 1;
            return;
        };
        if pkt.dst_id != ack.assigned_peer_id
            || ack.assigned_peer_id == 0
            || ack.assigned_peer_id > MAX_PEER_ID
        {
            self.dropped_packets += 1;
            return;
        }
        let is_new_session = pkt.session_id != self.session_id
            || self.state != ReceiverState::Connected
            || self.my_peer_id == INVALID_PEER_ID
            || ack.assigned_peer_id != self.my_peer_id;
        if is_new_session {
            self.session_id = pkt.session_id;
            self.my_peer_id = ack.assigned_peer_id;
            self.state = ReceiverState::Connected;
            self.clock_sync.reset();
            self.jitter.clear();
            self.jitter.reset_stats();
            self.synced_jitter_late_drops = 0;
            self.stats.reset();
            self.pending_pings.clear();
            self.received_frames = 0;
            self.played_frames = 0;
            self.last_suggested_delay_ms = 0;
            self.last_window_jitter_ms = 0;
            self.last_window_max_transit_ms = 0;
            self.fast_align = true;
            self.delay_ms = INITIAL_DELAY_MS;
            self.delay_epoch = 0;
            self.underrun_suppress_until_us = i64::MIN / 2;
            // 应用 HELLO_ACK v2 协商结果
            self.audio_format = ack.audio_format;
            self.frame_duration_ms = if ack.frame_duration_ms == 5 { 5 } else { 20 };
            self.bitrate_kbps = ack.bitrate_kbps;
            self.is_pcm = ack.audio_format == HelloAckPayload::FORMAT_PCM;
            self.is_adpcm = false;
            self.transport_policy =
                TransportPolicy::from_ordinal(ack.transport_policy).unwrap_or(TransportPolicy::Auto);
            self.transport_mode =
                TransportMode::from_ordinal(ack.transport_mode).unwrap_or(TransportMode::Unicast);
            self.transport_epoch = 0;
            self.last_probe_seq_acked = -1;
            self.multicast_group = ack.multicast_group;
            self.multicast_port = ack.multicast_port;
            self.jitter.configure(
                max_frames_for(self.frame_duration_ms),
                max_seq_jump_for(self.frame_duration_ms),
            );
            self.session_generation = self.session_generation.wrapping_add(1);
            self.last_source_packet_us = now;
            self.last_audio_frame_us = now;
            self.last_hello_sent_us = now;
            self.last_ping_sent_us = 0;
            self.last_stats_sent_us = now;
            self.connected_at_us = now;
            self.apply_delay(now, ack.delay_ms, ack.delay_epoch);
            self.send_ping(now);
            // 仅 UNICAST 策略不加入组播组；AUTO/MULTICAST 加入以接收探测/组播音频
            (self.on_multicast_control)(
                self.transport_policy != TransportPolicy::Unicast,
                self.multicast_group,
                self.multicast_port,
            );
        } else {
            self.last_source_packet_us = now;
            self.apply_delay(now, ack.delay_ms, ack.delay_epoch);
        }
    }

    fn handle_audio(&mut self, pkt: &Packet, now: i64) {
        if pkt.dst_id != self.my_peer_id && pkt.dst_id != BROADCAST_ID {
            self.dropped_packets += 1;
            return;
        }
        if pkt.payload.is_empty() {
            self.dropped_packets += 1;
            return;
        }
        let accepted = self.jitter.offer(Frame {
            seq: pkt.seq,
            capture_ts_us: pkt.timestamp_us,
            data: pkt.payload.clone(),
            flags: pkt.flags,
            arrival_us: now,
        });
        if !accepted {
            return;
        }
        self.last_source_packet_us = now;
        self.last_audio_frame_us = now;
        self.is_pcm = (pkt.flags & FLAG_PCM) != 0;
        self.is_adpcm = (pkt.flags & FLAG_ADPCM) != 0;
        if self.transport_mode == TransportMode::Multicast {
            self.stats.on_multicast_frames(1);
        }
        self.stats.on_audio_seq(pkt.seq as i64);
        if self.clock_sync.is_ready() {
            let offset = self.clock_sync.offset_us();
            let transit_ms = (now - (pkt.timestamp_us - offset)) / 1000;
            self.stats.on_audio_arrived(transit_ms);
        }
        self.received_frames += 1;
    }

    fn handle_pong(&mut self, pkt: &Packet, now: i64) {
        if pkt.dst_id != self.my_peer_id {
            self.dropped_packets += 1;
            return;
        }
        let Some(pong) = PongPayload::decode(&pkt.payload) else {
            self.dropped_packets += 1;
            return;
        };
        self.prune_pending_pings(now);
        let idx = self
            .pending_pings
            .iter()
            .position(|p| p.t1 == pong.echo_t1 && (0..=PING_VALID_US).contains(&(now - p.sent_us)));
        let Some(idx) = idx else {
            self.dropped_packets += 1;
            return;
        };
        self.pending_pings.remove(idx);
        self.last_source_packet_us = now;
        self.clock_sync
            .add_sample(pong.echo_t1, pong.t2, pong.t3, now);
        self.apply_delay(now, pong.delay_ms, pong.delay_epoch);
    }

    fn handle_set_delay(&mut self, pkt: &Packet, now: i64) {
        if pkt.dst_id != self.my_peer_id {
            self.dropped_packets += 1;
            return;
        }
        let Some(d) = SetDelayPayload::decode(&pkt.payload) else {
            self.dropped_packets += 1;
            return;
        };
        self.last_source_packet_us = now;
        self.apply_delay(now, d.delay_ms, d.delay_epoch);
    }

    fn handle_mcast_probe(&mut self, pkt: &Packet, now: i64) {
        if self.state != ReceiverState::Connected || pkt.session_id != self.session_id {
            self.dropped_packets += 1;
            return;
        }
        let Some(p) = McastSeqPayload::decode(&pkt.payload) else {
            self.dropped_packets += 1;
            return;
        };
        self.last_source_packet_us = now;
        if p.probe_seq as i64 == self.last_probe_seq_acked {
            return;
        }
        self.last_probe_seq_acked = p.probe_seq as i64;
        let resp = Packet::control(
            PacketType::McastAck,
            self.session_id,
            self.my_peer_id,
            SOURCE_PEER_ID,
            p.probe_seq,
            now,
            McastSeqPayload { probe_seq: p.probe_seq }.encode(),
        );
        (self.send)(&resp.encode(), self.source_addr);
    }

    fn handle_set_transport(&mut self, pkt: &Packet, now: i64) {
        if self.state != ReceiverState::Connected || pkt.dst_id != self.my_peer_id {
            self.dropped_packets += 1;
            return;
        }
        let Some(st) = SetTransportPayload::decode(&pkt.payload) else {
            self.dropped_packets += 1;
            return;
        };
        if st.epoch < self.transport_epoch {
            return;
        }
        self.transport_epoch = st.epoch;
        self.transport_mode =
            TransportMode::from_ordinal(st.transport_mode).unwrap_or(TransportMode::Unicast);
        self.last_source_packet_us = now;
        (self.on_multicast_control)(
            self.transport_mode == TransportMode::Multicast,
            self.multicast_group,
            self.multicast_port,
        );
    }

    fn reset_negotiated(&mut self) {
        self.audio_format = HelloAckPayload::FORMAT_OPUS;
        self.frame_duration_ms = DEFAULT_FRAME_DURATION_MS;
        self.bitrate_kbps = DEFAULT_BITRATE_KBPS;
        self.is_pcm = false;
        self.is_adpcm = false;
        self.transport_policy = TransportPolicy::Auto;
        self.transport_mode = TransportMode::Unicast;
        self.transport_epoch = 0;
        self.multicast_group = 0;
        self.multicast_port = 0;
        self.last_probe_seq_acked = -1;
    }

    /// 应用会话级延迟：忽略旧 epoch；D 变化后重置窗口事件计数；D 减小时丢弃过期帧，D 增大时抑制欠载统计。
    fn apply_delay(&mut self, now: i64, new_delay_ms: u16, new_epoch: u32) {
        if new_epoch < self.delay_epoch {
            return;
        }
        let clamped = (new_delay_ms as i32).clamp(MIN_DELAY_MS, MAX_DELAY_MS);
        let epoch_advanced = new_epoch > self.delay_epoch;
        if !epoch_advanced && clamped == self.delay_ms {
            return;
        }
        let old_delay = self.delay_ms;
        self.delay_ms = clamped;
        self.delay_epoch = new_epoch;
        self.stats.reset_window_counters();
        if clamped < old_delay {
            if self.clock_sync.is_ready() {
                self.jitter.discard_expired(
                    now,
                    self.clock_sync.offset_us(),
                    self.delay_ms as i64 * 1000,
                    self.last_sink_latency_us,
                );
                self.sync_late();
            }
        } else if clamped > old_delay {
            self.underrun_suppress_until_us = now + UNDERRUN_SUPPRESS_US;
        }
    }

    /// 周期任务：连接阶段按 300ms 重发 HELLO；已连接阶段处理超时、PING 与 STATS。
    pub fn on_tick(&mut self, now: i64) {
        match self.state {
            ReceiverState::Connecting | ReceiverState::Reconnecting => {
                if now - self.last_hello_sent_us >= HELLO_RETRY_US {
                    self.send_hello(now);
                }
            }
            ReceiverState::Connected => {
                // 组播策略（策略非 UNICAST 且当前模式为 MULTICAST）下不按音频超时重连，
                // 避免反复重握手重置源端宽限期与回退窗口计数；控制面超时仍触发重连。
                let multicast_policy = self.transport_policy != TransportPolicy::Unicast
                    && self.transport_mode == TransportMode::Multicast;
                let audio_timed_out =
                    !multicast_policy && now - self.last_audio_frame_us > SOURCE_TIMEOUT_US;
                if now - self.last_source_packet_us > SOURCE_TIMEOUT_US || audio_timed_out {
                    self.enter_reconnect(now);
                    return;
                }
                let clock_ready = self.clock_sync.is_ready();
                if !clock_ready && now - self.connected_at_us > CLOCK_READY_TIMEOUT_US {
                    self.enter_reconnect(now);
                    return;
                }
                let ping_interval = if clock_ready {
                    PING_INTERVAL_US
                } else {
                    FAST_PING_INTERVAL_US
                };
                if now - self.last_ping_sent_us >= ping_interval {
                    self.send_ping(now);
                }
                if now - self.last_stats_sent_us >= STATS_INTERVAL_US {
                    self.send_stats(now);
                }
            }
        }
    }

    fn enter_reconnect(&mut self, now: i64) {
        self.state = ReceiverState::Reconnecting;
        self.session_id = 0;
        self.my_peer_id = INVALID_PEER_ID;
        self.delay_ms = INITIAL_DELAY_MS;
        self.delay_epoch = 0;
        self.reset_negotiated();
        self.clock_sync.reset();
        self.jitter.clear();
        self.jitter.reset_stats();
        self.stats.reset();
        self.pending_pings.clear();
        self.synced_jitter_late_drops = 0;
        self.received_frames = 0;
        self.played_frames = 0;
        self.last_suggested_delay_ms = 0;
        self.last_window_jitter_ms = 0;
        self.last_window_max_transit_ms = 0;
        self.fast_align = false;
        self.underrun_suppress_until_us = i64::MIN / 2;
        self.last_source_packet_us = 0;
        self.last_audio_frame_us = 0;
        self.last_ping_sent_us = 0;
        self.last_stats_sent_us = 0;
        self.connected_at_us = 0;
        self.last_sink_latency_us = 0;
        self.reconnect_count += 1;
        (self.on_multicast_control)(false, 0, 0);
        self.send_hello(now);
    }

    fn send_hello(&mut self, now: i64) {
        let payload = HelloPayload {
            device_id: self.device_id,
            local_port: self.local_port,
            preferred_delay_ms: self.preferred_delay_ms,
        }
        .encode();
        let msg = Packet::control(PacketType::Hello, 0, INVALID_PEER_ID, SOURCE_PEER_ID, 0, now, payload);
        self.last_hello_sent_us = now;
        (self.send)(&msg.encode(), self.source_addr);
    }

    fn send_ping(&mut self, now: i64) {
        self.prune_pending_pings(now);
        self.pending_pings.push_back(PingEntry {
            t1: now,
            sent_us: now,
        });
        let msg = Packet::control(PacketType::Ping, self.session_id, self.my_peer_id, SOURCE_PEER_ID, 0, now, vec![]);
        self.last_ping_sent_us = now;
        (self.send)(&msg.encode(), self.source_addr);
    }

    fn send_stats(&mut self, now: i64) {
        self.sync_late();
        self.stats.set_buffered_frames(self.jitter.size() as i32);
        self.stats
            .set_rtt_ms((self.clock_sync.rtt_us() / 1000).clamp(0, 65535) as i32);
        let w = self.stats.end_window(self.delay_ms);
        self.last_window_max_transit_ms = w.max_transit_ms;
        self.last_window_jitter_ms = w.jitter_ms;
        self.last_suggested_delay_ms = w.suggested_delay_ms;
        // 组播下连续迟到/欠载同样破坏听感（无损 PCM 尤为明显，表现为持续卡顿与杂音），
        // 但协议里源端的「组播异常回退单播」只看上报的 loss_frames，因此组播模式下把
        // 迟到与欠载计入上报的 loss_frames，促使源端按既有回退逻辑切回单播；单播模式保持原语义。
        let reported_loss = if self.transport_mode == TransportMode::Multicast {
            w.loss_frames
                .saturating_add(w.late_frames)
                .saturating_add(w.underruns)
        } else {
            w.loss_frames
        };
        let payload = StatsPayload {
            max_transit_ms: w.max_transit_ms.clamp(0, 0xFFFF) as u16,
            jitter_ms: w.jitter_ms.clamp(0, 0xFFFF) as u16,
            late_frames: w.late_frames.clamp(0, 0xFFFF) as u16,
            loss_frames: reported_loss.clamp(0, 0xFFFF) as u16,
            underruns: w.underruns.clamp(0, 0xFFFF) as u16,
            buffered_frames: w.buffered_frames.clamp(0, 0xFFFF) as u16,
            suggested_delay_ms: w.suggested_delay_ms.clamp(0, 0xFFFF) as u16,
            rtt_ms: w.rtt_ms.clamp(0, 0xFFFF) as u16,
            multicast_rx_frames: w.multicast_rx_frames.clamp(0, 0xFFFF) as u16,
        }
        .encode();
        let msg = Packet::control(PacketType::Stats, self.session_id, self.my_peer_id, SOURCE_PEER_ID, 0, now, payload);
        self.last_stats_sent_us = now;
        (self.send)(&msg.encode(), self.source_addr);
    }

    fn prune_pending_pings(&mut self, now: i64) {
        while let Some(first) = self.pending_pings.front() {
            if now - first.sent_us > PING_VALID_US {
                self.pending_pings.pop_front();
            } else {
                break;
            }
        }
    }

    fn sync_late(&mut self) {
        let current = self.jitter.late_drops;
        if current > self.synced_jitter_late_drops {
            let delta = (current - self.synced_jitter_late_drops).min(i32::MAX as u64) as i32;
            self.stats.on_late_frames(delta);
            self.synced_jitter_late_drops = current;
        }
    }

    /// 取出到解码时刻的帧（扣除解码提前量）；时钟未就绪或未连接返回 None。
    pub fn poll_due_frame(&mut self, now: i64, sink_output_latency_us: i64) -> Option<Frame> {
        if !self.can_play() {
            return None;
        }
        let offset = self.clock_sync.offset_us();
        let delay = self.delay_ms as i64 * 1000;
        let frame = self
            .jitter
            .poll_due(now, offset, delay, sink_output_latency_us, DECODE_LEAD_US);
        self.sync_late();
        frame
    }

    /// 查看抖动缓冲队首帧（不移除）。
    pub fn peek_frame(&self) -> Option<&Frame> {
        self.jitter.peek()
    }

    /// 丢弃已过期缓冲帧，返回丢弃数；时钟未就绪时不处理。
    pub fn discard_expired(&mut self, now: i64, sink_output_latency_us: i64) -> usize {
        if !self.clock_sync.is_ready() {
            return 0;
        }
        let dropped = self.jitter.discard_expired(
            now,
            self.clock_sync.offset_us(),
            self.delay_ms as i64 * 1000,
            sink_output_latency_us,
        );
        self.sync_late();
        dropped
    }

    /// 时钟就绪后消费一次快速对齐标志；未就绪时保留标志等待下次 tick。
    pub fn consume_fast_align(&mut self) -> bool {
        if !self.fast_align || !self.clock_sync.is_ready() {
            return false;
        }
        self.fast_align = false;
        true
    }

    pub fn can_play(&self) -> bool {
        self.state == ReceiverState::Connected && self.clock_sync.is_ready()
    }

    pub fn offset_us(&self) -> i64 {
        self.clock_sync.offset_us()
    }

    pub fn delay_us(&self) -> i64 {
        self.delay_ms as i64 * 1000
    }

    pub fn delay_ms(&self) -> i32 {
        self.delay_ms
    }

    pub fn frame_duration_ms(&self) -> u8 {
        self.frame_duration_ms
    }

    pub fn frame_duration_us(&self) -> i64 {
        self.frame_duration_ms as i64 * 1000
    }

    pub fn transport_mode(&self) -> TransportMode {
        self.transport_mode
    }

    /// 当前编解码格式名称（PCM/ADPCM/Opus，按最近音频帧 flags，未收到帧时按 ACK 格式）。
    pub fn codec_name(&self) -> &'static str {
        if self.is_pcm {
            "PCM"
        } else if self.is_adpcm {
            "ADPCM"
        } else {
            "Opus"
        }
    }

    /// 记录一次欠载（D 刚抬升的抑制期内忽略）。
    pub fn note_underrun(&mut self, now: i64) {
        if now >= self.underrun_suppress_until_us {
            self.stats.on_underruns(1);
        }
    }

    /// 播放器真正提交/播放一帧后调用。
    pub fn note_frame_played(&mut self, count: u32) {
        if count > 0 {
            self.played_frames += count as u64;
        }
    }

    /// 播放管线迟到丢弃，计入 STATS 迟到帧。
    pub fn note_playback_late_drop(&mut self, count: i32) {
        if count > 0 {
            self.stats.on_late_frames(count);
        }
    }

    /// 播放管线溢出丢弃，计入 STATS 迟到帧。
    pub fn note_playback_overflow_drop(&mut self, count: i32) {
        if count > 0 {
            self.stats.on_late_frames(count);
        }
    }

    pub fn jitter_overflow_drops(&self) -> u64 {
        self.jitter.overflow_drops
    }

    /// 更新播放器输出延迟估计（us）。
    pub fn note_sink_latency_us(&mut self, latency_us: i64) {
        self.last_sink_latency_us = latency_us.max(0);
    }

    /// 最近一个统计窗口的结果（诊断用）。
    pub fn last_window(&self) -> StatsWindow {
        StatsWindow {
            max_transit_ms: self.last_window_max_transit_ms,
            jitter_ms: self.last_window_jitter_ms,
            late_frames: 0,
            loss_frames: 0,
            underruns: 0,
            buffered_frames: self.jitter.size() as i32,
            suggested_delay_ms: self.last_suggested_delay_ms,
            rtt_ms: (self.clock_sync.rtt_us() / 1000) as i32,
            multicast_rx_frames: 0,
        }
    }

    pub fn snapshot(&mut self) -> ReceiverSnapshot {
        self.sync_late();
        let cum = self.stats.cumulative();
        ReceiverSnapshot {
            state: self.state,
            session_id: self.session_id,
            my_peer_id: self.my_peer_id,
            delay_ms: self.delay_ms,
            delay_epoch: self.delay_epoch,
            clock_ready: self.clock_sync.is_ready(),
            rtt_ms: self.clock_sync.rtt_us() / 1000,
            jitter_ms: self.last_window_jitter_ms as i64,
            max_transit_ms: self.last_window_max_transit_ms as i64,
            buffered_frames: self.jitter.size(),
            received_frames: self.received_frames,
            played_frames: self.played_frames,
            late_frames: cum.late_frames,
            loss_frames: cum.loss_frames,
            underruns: cum.underruns,
            last_suggested_delay_ms: self.last_suggested_delay_ms,
            is_adpcm: self.is_adpcm,
            reconnect_count: self.reconnect_count,
            session_generation: self.session_generation,
            frame_duration_ms: self.frame_duration_ms,
            bitrate_kbps: self.bitrate_kbps,
            is_pcm: self.is_pcm,
            transport_policy: self.transport_policy,
            transport_mode: self.transport_mode,
            multicast_group: self.multicast_group,
            multicast_port: self.multicast_port,
            transport_epoch: self.transport_epoch,
        }
    }

    /// 停止会话并清理全部运行状态。
    pub fn stop(&mut self) {
        self.state = ReceiverState::Connecting;
        self.session_id = 0;
        self.my_peer_id = INVALID_PEER_ID;
        self.delay_ms = INITIAL_DELAY_MS;
        self.delay_epoch = 0;
        self.reset_negotiated();
        self.clock_sync.reset();
        self.jitter.clear();
        self.jitter.reset_stats();
        self.stats.reset();
        self.pending_pings.clear();
        self.synced_jitter_late_drops = 0;
        self.received_frames = 0;
        self.played_frames = 0;
        self.fast_align = false;
        self.last_suggested_delay_ms = 0;
        self.last_window_jitter_ms = 0;
        self.last_window_max_transit_ms = 0;
        self.underrun_suppress_until_us = i64::MIN / 2;
        self.last_source_packet_us = 0;
        self.last_audio_frame_us = 0;
        self.last_hello_sent_us = 0;
        self.last_ping_sent_us = 0;
        self.last_stats_sent_us = 0;
        self.connected_at_us = 0;
        self.last_sink_latency_us = 0;
        (self.on_multicast_control)(false, 0, 0);
    }
}

/// 按帧时长（ms）计算抖动缓冲容量：max(220, ceil(4000 / ms))，5ms→800、20ms→220。
pub fn max_frames_for(ms: u8) -> usize {
    let m = ms.max(1) as f64;
    (4000.0 / m).ceil().max(220.0) as usize
}

/// 按帧时长（ms）计算单次序号跳变上限：max(500, 10_000 / ms)，5ms→2000、20ms→500。
pub fn max_seq_jump_for(ms: u8) -> i64 {
    (10_000 / ms.max(1) as i64).max(500)
}
