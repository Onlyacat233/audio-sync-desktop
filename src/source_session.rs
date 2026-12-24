//! 源端会话状态机（对应 Android `core/SourceSession.kt`，纯逻辑、无平台依赖）。
//!
//! - 动态维护活跃接收端槽位（按 deviceId 复用，peerId 在 1..=65534 分配，3.5s 超时移除）；
//! - 校验 HELLO/PING/STATS/MCAST_ACK，回复 HELLO_ACK/PONG；
//! - 每秒依据新鲜 STATS 报告做会话级自适应延迟决策（快升慢降），变化时逐个单播 SET_DELAY；
//! - 协议 v2 传输状态机：AUTO 首次探测（100ms 探测包 / 800ms 超时）、切入组播、组播异常回退单播，
//!   手动组播初始组播并允许回退，强制单播始终单播。

use std::net::SocketAddr;

use crate::clock_sync::median;
use crate::protocol::*;
use crate::quality::{AudioQuality, TransportMode, TransportPolicy};
use crate::stats::{
    AdaptiveDelayController, ReceiverReport, LOSS_RISE_THRESHOLD_FRAMES, MAX_DELAY_MS, MIN_DELAY_MS,
};
use crate::util::hex;

/// 超过该时间未收到 PING/STATS 即判定接收端离线并移除。
pub const PEER_TIMEOUT_US: i64 = 3_500_000;
/// 自适应延迟评估周期。
pub const EVAL_INTERVAL_US: i64 = 1_000_000;
/// 组播组基址 239.255.0.0。
pub const MCAST_GROUP_BASE: u32 = 0xEFFF_0000;
/// AUTO 首次组播探测间隔（100ms）。
pub const PROBE_INTERVAL_US: i64 = 100_000;
/// AUTO 首次组播探测总超时（800ms）。
pub const PROBE_TIMEOUT_US: i64 = 800_000;
/// 组播模式下的周期探测间隔（1s）。
pub const MULTICAST_PROBE_INTERVAL_US: i64 = 1_000_000;
/// 组播模式下新加入接收端的宽限期（1.5s）。
pub const MCAST_GRACE_US: i64 = 1_500_000;
/// 组播持续丢包回退阈值：单 STATS 窗口丢帧达到 3 帧视为明显丢包。
pub const MCAST_LOSS_FALLBACK_FRAMES: u16 = 3;
/// 组播异常回退所需的连续窗口数。
pub const MCAST_FALLBACK_WINDOWS: u8 = 2;

/// 单个活跃接收端的信息快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: u16,
    pub device_id_hex: String,
    pub address: SocketAddr,
    pub last_seen_us: i64,
    pub preferred_delay_ms: u16,
    pub rtt_ms: u16,
    pub loss_frames: u16,
    pub late_frames: u16,
    pub buffered_frames: u16,
    pub multicast_rx_frames: u16,
    pub mcast_confirmed: bool,
}

/// 源端会话状态快照，供 UI 读取。
#[derive(Clone, Debug)]
pub struct SourceSnapshot {
    pub receiver_count: usize,
    pub delay_ms: i32,
    pub epoch: u32,
    pub peers: Vec<PeerInfo>,
    pub rejected_packets: u64,
    pub expired_peers: u64,
    pub audio_format: u8,
    pub frame_duration_ms: u8,
    pub bitrate_kbps: u16,
    pub transport_policy: TransportPolicy,
    pub transport_mode: TransportMode,
    pub transport_fallback: bool,
    pub multicast_group: u32,
    pub multicast_port: u16,
    pub transport_epoch: u32,
}

struct Slot {
    peer_id: u16,
    device_id_hex: String,
    address: SocketAddr,
    last_seen_us: i64,
    preferred_delay_ms: u16,
    report: Option<Report>,
    joined_at_us: i64,
    rtt_ms: u16,
    loss_frames: u16,
    late_frames: u16,
    buffered_frames: u16,
    multicast_rx_frames: u16,
    mcast_confirmed: bool,
    zero_mcast_windows: u8,
    lossy_mcast_windows: u8,
}

struct Report {
    received_at_us: i64,
    adaptive: ReceiverReport,
}

/// 会话 ID 派生的组播组地址 239.255.X.Y（IPv4 主机序 u32）。
pub fn multicast_group_for_session(session_id: u64) -> u32 {
    let x = 1 + (((session_id >> 8) & 0xFF) as u32 % 254);
    let y = 1 + ((session_id & 0xFF) as u32 % 254);
    MCAST_GROUP_BASE | (x << 8) | y
}

/// 把 IPv4 主机序 u32 组地址转为四字节（a.b.c.d）。
pub fn multicast_group_bytes(group: u32) -> [u8; 4] {
    group.to_be_bytes()
}

type SendFn = Box<dyn Fn(&[u8], SocketAddr) + Send>;
type SendMulticastFn = Box<dyn Fn(&[u8]) + Send>;

pub struct SourceSession {
    pub session_id: u64,
    pub device_name: String,
    quality: AudioQuality,
    policy: TransportPolicy,
    send: SendFn,
    send_multicast: SendMulticastFn,

    transport_mode: TransportMode,
    transport_epoch: u32,
    transport_fallback: bool,
    transport_resolved_unicast: bool,
    probing: bool,
    probe_started_us: i64,
    last_probe_sent_us: i64,
    probe_seq: u32,
    multicast_group: u32,
    multicast_port: u16,

    controller: AdaptiveDelayController,
    slots: Vec<Slot>,
    next_peer_id: u16,
    last_eval_us: i64,
    last_delay_change_us: i64,
    rejected_packets: u64,
    expired_peers: u64,
}

impl SourceSession {
    pub fn new<F, M>(
        session_id: u64,
        device_name: &str,
        quality: AudioQuality,
        transport_policy: TransportPolicy,
        send: F,
        send_multicast: M,
    ) -> Self
    where
        F: Fn(&[u8], SocketAddr) + Send + 'static,
        M: Fn(&[u8]) + Send + 'static,
    {
        let policy = transport_policy;
        Self {
            session_id,
            device_name: device_name.to_string(),
            quality,
            policy,
            send: Box::new(send),
            send_multicast: Box::new(send_multicast),
            transport_mode: if policy == TransportPolicy::Multicast {
                TransportMode::Multicast
            } else {
                TransportMode::Unicast
            },
            transport_epoch: 0,
            transport_fallback: false,
            transport_resolved_unicast: false,
            probing: false,
            probe_started_us: 0,
            last_probe_sent_us: i64::MIN / 2,
            probe_seq: 0,
            multicast_group: multicast_group_for_session(session_id),
            multicast_port: AUDIO_PORT,
            controller: AdaptiveDelayController::new(160, 1),
            slots: Vec::new(),
            next_peer_id: 1,
            last_eval_us: i64::MIN / 2,
            last_delay_change_us: i64::MIN / 2,
            rejected_packets: 0,
            expired_peers: 0,
        }
    }

    fn same_address(a: SocketAddr, b: SocketAddr) -> bool {
        a.ip() == b.ip()
    }

    /// 入口：解码并分发 HELLO / PING / STATS / MCAST_ACK，其他类型或非法包计数丢弃。
    pub fn on_packet(&mut self, data: &[u8], from: SocketAddr, now: i64) {
        let Some(pkt) = Packet::decode(data) else {
            self.rejected_packets += 1;
            return;
        };
        match pkt.ptype {
            PacketType::Hello => self.handle_hello(&pkt, from, now),
            PacketType::Ping => self.handle_ping(&pkt, from, now),
            PacketType::Stats => self.handle_stats(&pkt, from, now),
            PacketType::McastAck => self.handle_mcast_ack(&pkt, from, now),
            _ => self.rejected_packets += 1,
        }
    }

    fn handle_hello(&mut self, pkt: &Packet, from: SocketAddr, now: i64) {
        if pkt.session_id != 0 || pkt.peer_id != INVALID_PEER_ID || pkt.dst_id != 0 {
            self.rejected_packets += 1;
            return;
        }
        let Some(hello) = HelloPayload::decode(&pkt.payload) else {
            self.rejected_packets += 1;
            return;
        };
        let device_id_hex = hex(&hello.device_id);
        let port = if hello.local_port != 0 {
            hello.local_port
        } else {
            from.port()
        };
        let addr = SocketAddr::new(from.ip(), port);

        let existing_idx = self.slots.iter().position(|s| s.device_id_hex == device_id_hex);
        let slot_peer_id: u16;
        if let Some(idx) = existing_idx {
            let same_ip = Self::same_address(self.slots[idx].address, from);
            if !same_ip && now - self.slots[idx].last_seen_us <= PEER_TIMEOUT_US {
                // 活跃槽位不允许来自其他源 IP 的 HELLO 顶替
                self.rejected_packets += 1;
                return;
            }
            let slot = &mut self.slots[idx];
            if !same_ip {
                slot.report = None;
            }
            slot.address = addr;
            slot.last_seen_us = now;
            slot.preferred_delay_ms = hello.preferred_delay_ms;
            // 重新握手视为新连接：重置组播确认与宽限期计时
            slot.joined_at_us = now;
            slot.mcast_confirmed = false;
            slot.zero_mcast_windows = 0;
            slot.lossy_mcast_windows = 0;
            slot_peer_id = slot.peer_id;
        } else {
            let Some(peer_id) = self.allocate_peer_id() else {
                self.rejected_packets += 1;
                return;
            };
            self.slots.push(Slot {
                peer_id,
                device_id_hex,
                address: addr,
                last_seen_us: now,
                preferred_delay_ms: hello.preferred_delay_ms,
                report: None,
                joined_at_us: now,
                rtt_ms: 0,
                loss_frames: 0,
                late_frames: 0,
                buffered_frames: 0,
                multicast_rx_frames: 0,
                mcast_confirmed: false,
                zero_mcast_windows: 0,
                lossy_mcast_windows: 0,
            });
            slot_peer_id = peer_id;
        }

        let ack = HelloAckPayload {
            assigned_peer_id: slot_peer_id,
            delay_ms: self.controller.delay_ms as u16,
            delay_epoch: self.controller.epoch,
            audio_format: if self.quality.is_pcm() {
                HelloAckPayload::FORMAT_PCM
            } else {
                HelloAckPayload::FORMAT_OPUS
            },
            frame_duration_ms: self.quality.frame_duration_ms(),
            bitrate_kbps: self.quality.bitrate_kbps(),
            transport_policy: self.policy.ordinal(),
            transport_mode: self.transport_mode.ordinal(),
            multicast_group: if self.policy == TransportPolicy::Unicast {
                0
            } else {
                self.multicast_group
            },
            multicast_port: if self.policy == TransportPolicy::Unicast {
                0
            } else {
                self.multicast_port
            },
        };
        let resp = Packet::control(
            PacketType::HelloAck,
            self.session_id,
            SOURCE_PEER_ID,
            slot_peer_id,
            0,
            now,
            ack.encode(),
        );
        (self.send)(&resp.encode(), addr);

        // AUTO 初始单播阶段：首个接收端加入后开始组播探测；探测中新设备加入则重置探测计时
        if self.policy == TransportPolicy::Auto
            && !self.transport_resolved_unicast
            && self.transport_mode == TransportMode::Unicast
        {
            if !self.probing {
                self.start_probing(now);
            } else {
                self.probe_started_us = now;
            }
        } else if self.policy == TransportPolicy::Auto
            && !self.transport_resolved_unicast
            && self.transport_mode == TransportMode::Multicast
        {
            // 组播阶段新接收端加入：立即补发一次探测包
            self.last_probe_sent_us = i64::MIN / 2;
        }
    }

    fn handle_ping(&mut self, pkt: &Packet, from: SocketAddr, now: i64) {
        if pkt.session_id != self.session_id || pkt.dst_id != SOURCE_PEER_ID {
            self.rejected_packets += 1;
            return;
        }
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.peer_id == pkt.peer_id && Self::same_address(s.address, from))
        else {
            self.rejected_packets += 1;
            return;
        };
        slot.last_seen_us = now;
        let addr = slot.address;
        let peer_id = slot.peer_id;
        let t1 = pkt.timestamp_us;
        let t2 = now;
        let t3 = now;
        let pong = PongPayload {
            echo_t1: t1,
            t2,
            t3,
            delay_ms: self.controller.delay_ms as u16,
            delay_epoch: self.controller.epoch,
        };
        let resp = Packet::control(
            PacketType::Pong,
            self.session_id,
            SOURCE_PEER_ID,
            peer_id,
            0,
            t3,
            pong.encode(),
        );
        (self.send)(&resp.encode(), addr);
    }

    fn handle_stats(&mut self, pkt: &Packet, from: SocketAddr, now: i64) {
        if pkt.session_id != self.session_id || pkt.dst_id != SOURCE_PEER_ID {
            self.rejected_packets += 1;
            return;
        }
        let Some(stats) = StatsPayload::decode(&pkt.payload) else {
            self.rejected_packets += 1;
            return;
        };
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.peer_id == pkt.peer_id && Self::same_address(s.address, from))
        else {
            self.rejected_packets += 1;
            return;
        };
        slot.last_seen_us = now;
        slot.rtt_ms = stats.rtt_ms;
        slot.loss_frames = stats.loss_frames;
        slot.late_frames = stats.late_frames;
        slot.buffered_frames = stats.buffered_frames;
        slot.multicast_rx_frames = stats.multicast_rx_frames;
        slot.report = Some(Report {
            received_at_us: now,
            adaptive: ReceiverReport {
                suggested_delay_ms: stats.suggested_delay_ms as i32,
                late_frames: stats.late_frames as i32,
                underruns: stats.underruns as i32,
                loss_frames: stats.loss_frames as i32,
            },
        });
        if self.transport_mode == TransportMode::Multicast {
            let past_grace = now - slot.joined_at_us >= MCAST_GRACE_US;
            if stats.multicast_rx_frames > 0 {
                slot.zero_mcast_windows = 0;
                slot.mcast_confirmed = true;
                if past_grace && stats.loss_frames >= MCAST_LOSS_FALLBACK_FRAMES {
                    slot.lossy_mcast_windows += 1;
                    if slot.lossy_mcast_windows >= MCAST_FALLBACK_WINDOWS {
                        self.fallback_to_unicast(now);
                    }
                } else {
                    slot.lossy_mcast_windows = 0;
                }
            } else if past_grace {
                slot.lossy_mcast_windows = 0;
                slot.zero_mcast_windows += 1;
                if slot.zero_mcast_windows >= MCAST_FALLBACK_WINDOWS {
                    self.fallback_to_unicast(now);
                }
            }
        }
    }

    fn handle_mcast_ack(&mut self, pkt: &Packet, from: SocketAddr, now: i64) {
        if pkt.session_id != self.session_id || pkt.dst_id != SOURCE_PEER_ID {
            self.rejected_packets += 1;
            return;
        }
        if McastSeqPayload::decode(&pkt.payload).is_none() {
            self.rejected_packets += 1;
            return;
        }
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.peer_id == pkt.peer_id && Self::same_address(s.address, from))
        else {
            self.rejected_packets += 1;
            return;
        };
        slot.last_seen_us = now;
        if self.policy == TransportPolicy::Unicast {
            return;
        }
        slot.mcast_confirmed = true;
        slot.zero_mcast_windows = 0;
        let all_confirmed =
            !self.slots.is_empty() && self.slots.iter().all(|s| s.mcast_confirmed);
        if self.probing
            && all_confirmed
            && self.transport_mode == TransportMode::Unicast
        {
            self.enter_multicast(now);
        }
    }

    fn start_probing(&mut self, now: i64) {
        self.probing = true;
        self.probe_started_us = now;
        self.last_probe_sent_us = i64::MIN / 2;
        for s in self.slots.iter_mut() {
            s.mcast_confirmed = false;
            s.zero_mcast_windows = 0;
            s.lossy_mcast_windows = 0;
        }
    }

    fn send_probe(&mut self, now: i64) {
        self.probe_seq = self.probe_seq.wrapping_add(1);
        let seq = self.probe_seq;
        let pkt = Packet::control(
            PacketType::McastProbe,
            self.session_id,
            SOURCE_PEER_ID,
            BROADCAST_ID,
            seq,
            now,
            McastSeqPayload { probe_seq: seq }.encode(),
        );
        self.last_probe_sent_us = now;
        (self.send_multicast)(&pkt.encode());
    }

    fn broadcast_set_transport(&self, now: i64) {
        let payload =
            SetTransportPayload { transport_mode: self.transport_mode.ordinal(), epoch: self.transport_epoch }
                .encode();
        for s in &self.slots {
            let msg = Packet::control(
                PacketType::SetTransport,
                self.session_id,
                SOURCE_PEER_ID,
                s.peer_id,
                0,
                now,
                payload.clone(),
            );
            (self.send)(&msg.encode(), s.address);
        }
    }

    fn enter_multicast(&mut self, now: i64) {
        self.transport_mode = TransportMode::Multicast;
        self.probing = false;
        self.transport_epoch = self.transport_epoch.wrapping_add(1);
        self.broadcast_set_transport(now);
        self.last_probe_sent_us = i64::MIN / 2;
    }

    fn resolve_unicast(&mut self, now: i64) {
        self.probing = false;
        self.transport_resolved_unicast = true;
        self.transport_epoch = self.transport_epoch.wrapping_add(1);
        self.transport_mode = TransportMode::Unicast;
        self.broadcast_set_transport(now);
    }

    fn fallback_to_unicast(&mut self, now: i64) {
        if self.transport_mode != TransportMode::Multicast {
            return;
        }
        self.transport_mode = TransportMode::Unicast;
        self.transport_resolved_unicast = true;
        self.transport_fallback = true;
        self.probing = false;
        self.transport_epoch = self.transport_epoch.wrapping_add(1);
        self.broadcast_set_transport(now);
    }

    /// 周期任务：移除超时接收端，评估自适应延迟（变化时单播 SET_DELAY），推进传输状态机。
    pub fn on_tick(&mut self, now: i64) {
        // 移除超时槽位并统计过期数量
        let before = self.slots.len();
        self.slots.retain(|s| now - s.last_seen_us <= PEER_TIMEOUT_US);
        self.expired_peers += (before - self.slots.len()) as u64;

        // 自适应延迟评估（每 EVAL_INTERVAL_US 一次）
        if now - self.last_eval_us >= EVAL_INTERVAL_US {
            self.last_eval_us = now;
            if self.slots.is_empty() {
                self.controller.update(now, &[]);
            } else {
                let current_delay = self.controller.delay_ms;
                let active_len = self.slots.len();
                let mut fresh_report_count = 0usize;
                let mut fresh_reports: Vec<ReceiverReport> = Vec::new();
                for s in &self.slots {
                    if let Some(r) = &s.report {
                        if r.received_at_us > self.last_delay_change_us {
                            fresh_report_count += 1;
                            fresh_reports.push(r.adaptive);
                        }
                    }
                }
                let urgent = fresh_reports.iter().any(|r| {
                    r.late_frames > 0
                        || r.underruns > 0
                        || r.loss_frames >= LOSS_RISE_THRESHOLD_FRAMES
                        || r.suggested_delay_ms > current_delay
                });
                let to_use: Vec<ReceiverReport> = if urgent {
                    fresh_reports
                } else if fresh_report_count == active_len {
                    fresh_reports
                } else {
                    Vec::new()
                };
                let decision = self.controller.update(now, &to_use);
                if decision.changed {
                    let payload = SetDelayPayload {
                        delay_ms: decision.delay_ms as u16,
                        delay_epoch: decision.epoch,
                    }
                    .encode();
                    for s in &self.slots {
                        let msg = Packet::control(
                            PacketType::SetDelay,
                            self.session_id,
                            SOURCE_PEER_ID,
                            s.peer_id,
                            0,
                            now,
                            payload.clone(),
                        );
                        (self.send)(&msg.encode(), s.address);
                    }
                    self.last_delay_change_us = now;
                    for s in self.slots.iter_mut() {
                        s.report = None;
                    }
                }
            }
        }

        // 传输模式状态机：仅 AUTO 在 onTick 中探测/切入组播
        if self.policy == TransportPolicy::Auto {
            let active_count = self
                .slots
                .iter()
                .filter(|s| now - s.last_seen_us <= PEER_TIMEOUT_US)
                .count();
            if self.probing {
                if active_count == 0 {
                    self.probing = false;
                    self.probe_started_us = 0;
                    self.last_probe_sent_us = i64::MIN / 2;
                } else {
                    if now - self.last_probe_sent_us >= PROBE_INTERVAL_US {
                        self.send_probe(now);
                    }
                    let all_confirmed = self
                        .slots
                        .iter()
                        .filter(|s| now - s.last_seen_us <= PEER_TIMEOUT_US)
                        .all(|s| s.mcast_confirmed);
                    if all_confirmed {
                        self.enter_multicast(now);
                    } else if now - self.probe_started_us >= PROBE_TIMEOUT_US {
                        self.resolve_unicast(now);
                    }
                }
            } else if self.transport_mode == TransportMode::Multicast {
                if active_count > 0 && now - self.last_probe_sent_us >= MULTICAST_PROBE_INTERVAL_US {
                    self.send_probe(now);
                }
            } else if !self.transport_resolved_unicast && active_count > 0 {
                self.start_probing(now);
                self.send_probe(now);
            }
        }
    }

    /// 当前活跃接收端地址列表，供源端 UDP 扇出逐个单播。
    pub fn active_targets(&self, now: i64) -> Vec<SocketAddr> {
        self.slots
            .iter()
            .filter(|s| now - s.last_seen_us <= PEER_TIMEOUT_US)
            .map(|s| s.address)
            .collect()
    }

    /// 构造音频包（dstId 为广播标记 0xFFFF）。
    pub fn build_audio_packet(&self, seq: u32, capture_ts_us: i64, flags: u16, payload: &[u8]) -> Vec<u8> {
        Packet {
            ptype: PacketType::Audio,
            flags,
            session_id: self.session_id,
            peer_id: SOURCE_PEER_ID,
            dst_id: BROADCAST_ID,
            seq,
            timestamp_us: capture_ts_us,
            payload: payload.to_vec(),
        }
        .encode()
    }

    pub fn current_delay_ms(&self) -> i32 {
        self.controller.delay_ms
    }

    pub fn current_delay_us(&self) -> i64 {
        self.controller.delay_ms as i64 * 1000
    }

    pub fn current_epoch(&self) -> u32 {
        self.controller.epoch
    }

    pub fn transport_mode(&self) -> TransportMode {
        self.transport_mode
    }

    pub fn transport_policy(&self) -> TransportPolicy {
        self.policy
    }

    pub fn transport_fallback(&self) -> bool {
        self.transport_fallback
    }

    pub fn multicast_group_id(&self) -> u32 {
        self.multicast_group
    }

    pub fn multicast_port(&self) -> u16 {
        self.multicast_port
    }

    /// 生成当前状态快照（只包含未超时的活跃接收端）。
    pub fn snapshot(&self, now: i64) -> SourceSnapshot {
        let mut active: Vec<&Slot> = self
            .slots
            .iter()
            .filter(|s| now - s.last_seen_us <= PEER_TIMEOUT_US)
            .collect();
        active.sort_by_key(|s| s.peer_id);
        SourceSnapshot {
            receiver_count: active.len(),
            delay_ms: self.controller.delay_ms,
            epoch: self.controller.epoch,
            peers: active
                .iter()
                .map(|s| PeerInfo {
                    peer_id: s.peer_id,
                    device_id_hex: s.device_id_hex.clone(),
                    address: s.address,
                    last_seen_us: s.last_seen_us,
                    preferred_delay_ms: s.preferred_delay_ms,
                    rtt_ms: s.rtt_ms,
                    loss_frames: s.loss_frames,
                    late_frames: s.late_frames,
                    buffered_frames: s.buffered_frames,
                    multicast_rx_frames: s.multicast_rx_frames,
                    mcast_confirmed: s.mcast_confirmed,
                })
                .collect(),
            rejected_packets: self.rejected_packets,
            expired_peers: self.expired_peers,
            audio_format: if self.quality.is_pcm() {
                HelloAckPayload::FORMAT_PCM
            } else {
                HelloAckPayload::FORMAT_OPUS
            },
            frame_duration_ms: self.quality.frame_duration_ms(),
            bitrate_kbps: self.quality.bitrate_kbps(),
            transport_policy: self.policy,
            transport_mode: self.transport_mode,
            transport_fallback: self.transport_fallback,
            multicast_group: self.multicast_group,
            multicast_port: self.multicast_port,
            transport_epoch: self.transport_epoch,
        }
    }

    /// 在 1..=65534 协议空间内分配空闲 peerId；耗尽返回 None。
    fn allocate_peer_id(&mut self) -> Option<u16> {
        for _ in 0..MAX_PEER_ID {
            let candidate = self.next_peer_id;
            self.next_peer_id = if candidate >= MAX_PEER_ID { 1 } else { candidate + 1 };
            if !self.slots.iter().any(|s| s.peer_id == candidate) {
                return Some(candidate);
            }
        }
        None
    }
}

/// 计算集合中位数（保留导出以便测试与工具使用）。
pub fn median_i64(values: &[i64]) -> i64 {
    median(values)
}

/// 延迟上下限常量导出（供 UI / 测试引用）。
pub const DELAY_MIN_MS: i32 = MIN_DELAY_MS;
pub const DELAY_MAX_MS: i32 = MAX_DELAY_MS;
