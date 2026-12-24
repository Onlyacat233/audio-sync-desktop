//! 协议 v2 会话级互操作测试（确定性仿真时间，不依赖真实网络/声卡/手机）：
//! 发送端 SourceSession 与接收端 ReceiverSession 直接对接，覆盖握手、时钟同步、音频收发与统计回传；
//! 以及 AUTO 组播探测 → 切组播 → 组播不可达后回退单播的完整状态机。
//! 另含发送端停止/重启的真实网络与端口回归测试。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use audio_sync_desktop::protocol::*;
use audio_sync_desktop::quality::{AudioQuality, TransportMode, TransportPolicy};
use audio_sync_desktop::receiver_session::{ReceiverSession, ReceiverState};
use audio_sync_desktop::source_session::SourceSession;

const SOURCE_ADDR: &str = "192.168.1.10:57421";
const RECEIVER_ADDR: &str = "192.168.1.20:57421";

type Inbox = Arc<Mutex<Vec<Vec<u8>>>>;
type McControls = Arc<Mutex<Vec<(bool, u32, u16)>>>;

fn drain_to(inbox: &Inbox, mut f: impl FnMut(&[u8])) {
    let packets: Vec<Vec<u8>> = {
        let mut g = inbox.lock().unwrap();
        g.drain(..).collect()
    };
    for p in packets {
        f(&p);
    }
}

/// 构造一对通过收件箱对接的发送/接收会话。
/// 返回的 `mc_gate` 为组播可达开关：为 true 时源端组播包（探测/组播音频）能到达接收端，
/// 为 false 时模拟组播不可达（探测与组播音频均丢失）。
fn make_pair(
    quality: AudioQuality,
    policy: TransportPolicy,
) -> (SourceSession, ReceiverSession, Inbox, Inbox, McControls, Arc<AtomicBool>) {
    let to_receiver: Inbox = Arc::new(Mutex::new(Vec::new()));
    let to_source: Inbox = Arc::new(Mutex::new(Vec::new()));
    let mc_control: McControls = Arc::new(Mutex::new(Vec::new()));
    let mc_gate = Arc::new(AtomicBool::new(false));

    let tr = Arc::clone(&to_receiver);
    let tr_mc = Arc::clone(&to_receiver);
    let gate = Arc::clone(&mc_gate);
    let session_id: u64 = 0x1122_3344_5566_7788;
    let source = SourceSession::new(
        session_id,
        "PC-Test",
        quality,
        policy,
        move |data: &[u8], _target: SocketAddr| {
            tr.lock().unwrap().push(data.to_vec());
        },
        move |data: &[u8]| {
            // 模拟组播：门控打开时组播探测/组播音频到达接收端
            if gate.load(Ordering::SeqCst) {
                tr_mc.lock().unwrap().push(data.to_vec());
            }
        },
    );
    let ts2 = Arc::clone(&to_source);
    let mc = Arc::clone(&mc_control);
    let receiver = ReceiverSession::new(
        [0xABu8; 16],
        SOURCE_ADDR.parse().unwrap(),
        57421,
        0,
        move |data: &[u8], _target: SocketAddr| {
            ts2.lock().unwrap().push(data.to_vec());
        },
        move |join: bool, group: u32, port: u16| {
            mc.lock().unwrap().push((join, group, port));
        },
    );
    (source, receiver, to_receiver, to_source, mc_control, mc_gate)
}

#[test]
fn unicast_handshake_clock_sync_audio_and_stats() {
    let source_addr: SocketAddr = SOURCE_ADDR.parse().unwrap();
    let receiver_addr: SocketAddr = RECEIVER_ADDR.parse().unwrap();
    let (mut source, mut receiver, to_receiver, to_source, _mc, _gate) =
        make_pair(AudioQuality::Standard, TransportPolicy::Unicast);

    receiver.start(0);
    let mut seq: u32 = 0;
    let mut injected: u32 = 0;
    let mut polled: Vec<u32> = Vec::new();
    let mut ready_at: Option<i64> = None;

    for step in 0..=300i64 {
        // 10ms 步进，共 3.0 秒仿真时间
        let now = step * 10_000;
        // 1) 投递双方已发出的包（from 用对端真实地址）
        drain_to(&to_receiver, |d| receiver.on_packet(d, source_addr, now));
        drain_to(&to_source, |d| source.on_packet(d, receiver_addr, now));
        // 2) 驱动双方 tick，再次投递 tick 产生的包
        receiver.on_tick(now);
        source.on_tick(now);
        drain_to(&to_receiver, |d| receiver.on_packet(d, source_addr, now));
        drain_to(&to_source, |d| source.on_packet(d, receiver_addr, now));
        if receiver.can_play() && ready_at.is_none() {
            ready_at = Some(now);
        }
        // 3) 0.2s 起每 20ms 注入一帧音频（携带 2ms 到达延迟）
        if receiver.can_play() && (200_000..1_500_000).contains(&now) && now % 20_000 == 0 {
            let payload: Vec<u8> = (0..64).map(|i| (i as u8).wrapping_add(seq as u8)).collect();
            let pkt = source.build_audio_packet(seq, now, 0, &payload);
            receiver.on_packet(&pkt, source_addr, now + 2_000);
            seq += 1;
            injected += 1;
        }
        // 4) 每步尝试取出到期帧
        while let Some(f) = receiver.poll_due_frame(now, 0) {
            polled.push(f.seq);
        }
    }

    // 握手与时钟同步：100ms 内应完成（第 2 个 PING 样本）
    let ready = ready_at.expect("接收端未能在 3 秒内完成握手与时钟同步");
    assert!(ready <= 100_000, "时钟同步过慢：{ready}us");

    // 音频帧全部按序取出
    assert_eq!(injected, 65, "注入帧数（0.2s..1.5s 每 20ms 一帧）");
    assert_eq!(polled.len() as u32, injected, "到期帧应全部取出");
    for (i, s) in polled.iter().enumerate() {
        assert_eq!(*s, i as u32, "帧顺序应与 seq 一致");
    }

    let rsnap = receiver.snapshot();
    assert_eq!(rsnap.state, ReceiverState::Connected);
    assert_eq!(rsnap.reconnect_count, 0);
    assert_eq!(rsnap.received_frames, injected as u64);
    assert_eq!(rsnap.loss_frames, 0);
    assert_eq!(rsnap.late_frames, 0);
    assert_eq!(rsnap.delay_ms, 160, "初始延迟 160ms");
    assert!(rsnap.clock_ready);
    assert_eq!(rsnap.frame_duration_ms, 20);
    assert_eq!(rsnap.bitrate_kbps, 256);
    assert_eq!(rsnap.transport_policy, TransportPolicy::Unicast);
    assert_eq!(rsnap.transport_mode, TransportMode::Unicast);
    assert!(!rsnap.is_pcm);

    let ssnap = source.snapshot(3_000_000);
    assert_eq!(ssnap.receiver_count, 1, "发送端应识别到 1 个接收端");
    assert_eq!(ssnap.peers[0].peer_id, 1);
    assert_eq!(ssnap.peers[0].device_id_hex, "ab".repeat(16));
    assert_eq!(ssnap.delay_ms, 160);
    assert_eq!(ssnap.epoch, 1);
    assert_eq!(ssnap.transport_policy, TransportPolicy::Unicast);
    assert_eq!(ssnap.transport_mode, TransportMode::Unicast);
    // 1s、2s、3s 各上报一次 STATS：最后活跃时间应来到 2s 之后
    assert!(
        ssnap.peers[0].last_seen_us >= 2_000_000,
        "发送端未收到 STATS：last_seen={}",
        ssnap.peers[0].last_seen_us
    );
    assert_eq!(ssnap.rejected_packets, 0, "不应有被拒绝的包");
    assert_eq!(ssnap.expired_peers, 0);
    receiver.stop();
}

#[test]
fn auto_multicast_probe_switch_then_fallback_to_unicast() {
    let source_addr: SocketAddr = SOURCE_ADDR.parse().unwrap();
    let receiver_addr: SocketAddr = RECEIVER_ADDR.parse().unwrap();
    let (mut source, mut receiver, to_receiver, to_source, mc_control, mc_gate) =
        make_pair(AudioQuality::Standard, TransportPolicy::Auto);
    // 初始组播可达：接收端能收到 MCAST_PROBE 并确认
    mc_gate.store(true, Ordering::SeqCst);

    receiver.start(0);
    let mut seq: u32 = 0;
    let mut switched_to_multicast_at: Option<i64> = None;
    let mut fallback_at: Option<i64> = None;
    let mut unicast_resumed = false;
    // 组播音频注入区间：0.2s..1.2s；之后令组播不可达（探测与音频都收不到），模拟锁屏/路由器停止转发组播
    let audio_until_us: i64 = 1_200_000;

    for step in 0..=600i64 {
        let now = step * 10_000;
        // 1) 投递上一轮发出的包
        drain_to(&to_receiver, |d| receiver.on_packet(d, source_addr, now));
        drain_to(&to_source, |d| source.on_packet(d, receiver_addr, now));
        // 2) 回退单播后：源端立即改走单播发音频（在接收端 tick 前到达，避免单播音频超时重连）
        if source.transport_fallback()
            && receiver.transport_mode() == TransportMode::Unicast
            && !unicast_resumed
        {
            unicast_resumed = true;
            let pkt = source.build_audio_packet(seq, now, 0, &[0x33u8; 64]);
            receiver.on_packet(&pkt, source_addr, now + 2_000);
            seq += 1;
        }
        // 3) 驱动双方 tick 并投递 tick 产生的包
        receiver.on_tick(now);
        source.on_tick(now);
        drain_to(&to_receiver, |d| receiver.on_packet(d, source_addr, now));
        drain_to(&to_source, |d| source.on_packet(d, receiver_addr, now));
        // 4) 组播生效后每 20ms 注入一帧「组播」音频，直到 1.2s
        if source.transport_mode() == TransportMode::Multicast
            && receiver.transport_mode() == TransportMode::Multicast
        {
            if switched_to_multicast_at.is_none() {
                switched_to_multicast_at = Some(now);
            }
            if (200_000..=audio_until_us).contains(&now) && now % 20_000 == 0 {
                let pkt = source.build_audio_packet(seq, now, 0, &[0x55u8; 64]);
                receiver.on_packet(&pkt, source_addr, now + 2_000);
                seq += 1;
            }
        }
        // 5) 1.2s 之后组播不可达（后续 MCAST_PROBE / 组播音频都收不到）
        if now >= audio_until_us {
            mc_gate.store(false, Ordering::SeqCst);
        }
        if source.transport_fallback() && fallback_at.is_none() {
            fallback_at = Some(now);
        }
        // 回退完成（源端已回退、接收端已切回单播并收到离开组播指令）后结束
        if source.transport_fallback()
            && receiver.transport_mode() == TransportMode::Unicast
            && mc_control.lock().unwrap().iter().any(|(j, _, _)| !*j)
        {
            break;
        }
        if now > 5_500_000 {
            break;
        }
    }

    let sw = switched_to_multicast_at.expect("AUTO 模式下未完成组播探测切换");
    assert!(sw <= 200_000, "组播探测应在早期完成，实际 {sw}us");
    let fb = fallback_at.expect("组播停止接收后未回退单播");
    assert!(
        (3_000_000..=4_500_000).contains(&fb),
        "回退应发生在 1.5s 宽限期 + 两个零接收 STATS 窗口之后（约 4s），实际 {fb}us"
    );

    assert_eq!(source.transport_mode(), TransportMode::Unicast);
    assert_eq!(source.transport_policy(), TransportPolicy::Auto);
    assert!(source.transport_fallback());
    assert_eq!(receiver.transport_mode(), TransportMode::Unicast);

    // 验证接收端收到过 join(true) 与 leave(false) 组播控制指令
    let controls = mc_control.lock().unwrap().clone();
    assert!(
        controls.iter().any(|(j, g, p)| *j && *p == 57421 && *g != 0),
        "应加入组播组：{controls:?}"
    );
    // 离开组播组：SET_TRANSPORT(UNICAST) 触发 on_multicast_control(false, 组地址, 端口)（由 UdpPort 执行 leave）
    assert!(
        controls.iter().any(|(j, _, _)| !*j),
        "应离开组播组：{controls:?}"
    );
    // 组播组地址应为 239.255.x.y（高 16 位 0xEFFF）
    if let Some((_, g, _)) = controls.iter().find(|(j, _, _)| *j) {
        assert_eq!(g >> 16, 0xEFFF, "组播组地址应为 239.255.x.y，实际 {g:#x}");
    }
    // 接收端不应因组播停流而反复重连（策略为 AUTO 且处于组播模式时不按音频超时重连）
    let rsnap = receiver.snapshot();
    assert_eq!(rsnap.reconnect_count, 0, "组播回退过程中不应重连");
    assert_eq!(rsnap.state, ReceiverState::Connected);
    receiver.stop();
}

#[test]
fn receiver_rejects_spoofed_packets_and_bad_lengths() {
    let source_addr: SocketAddr = SOURCE_ADDR.parse().unwrap();
    let other_addr: SocketAddr = "192.168.1.99:57421".parse().unwrap();
    let (_source, mut receiver, _tr, _ts, _mc, _gate) =
        make_pair(AudioQuality::Standard, TransportPolicy::Unicast);
    receiver.start(0);
    // 非源 IP 的包直接丢弃
    let bogus = Packet::control(PacketType::HelloAck, 1, 0, 1, 0, 0, vec![0u8; 20]).encode();
    receiver.on_packet(&bogus, other_addr, 10_000);
    assert_eq!(receiver.dropped_packets(), 1);
    // 来自源 IP 但负载长度错误的 HELLO_ACK 丢弃
    receiver.on_packet(&bogus, source_addr, 10_000);
    assert_eq!(receiver.dropped_packets(), 2);
    assert_eq!(receiver.snapshot().state, ReceiverState::Connecting);
    // 截断/坏魔数不 panic
    receiver.on_packet(&[0u8; 5], source_addr, 10_000);
    let mut bad = Packet::control(PacketType::Ping, 0, 0, 0, 0, 0, vec![]).encode();
    bad[0] = 0;
    receiver.on_packet(&bad, source_addr, 10_000);
    assert!(receiver.dropped_packets() >= 4);
}

/// 发送端停止后再次启动：UDP 发送端口必须真正释放，重启后仍能在同一端口完成握手。
#[test]
fn source_stop_releases_udp_and_restart_accepts_hello() {
    use std::net::UdpSocket;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use audio_sync_desktop::capture::CaptureConfig;
    use audio_sync_desktop::clock::now_us;
    use audio_sync_desktop::engine::{Engine, SourceOptions};

    // 选一个空闲 UDP 端口，作为发送端会话端口
    let probe_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = probe_sock.local_addr().unwrap().port();
    drop(probe_sock);

    let make_opts = || SourceOptions {
        device_name: "restart-test".to_string(),
        quality: AudioQuality::Standard,
        policy: TransportPolicy::Unicast,
        capture: CaptureConfig::Tone,
        bind_port: port,
        discovery: false,
        local_sync: false,
    };
    let send_hello_and_expect_ack = |target: SocketAddr, sock: &UdpSocket| -> bool {
        let hello = HelloPayload {
            device_id: [0x5Au8; 16],
            local_port: sock.local_addr().unwrap().port(),
            preferred_delay_ms: 0,
        }
        .encode();
        let pkt = Packet::control(
            PacketType::Hello,
            0,
            INVALID_PEER_ID,
            SOURCE_PEER_ID,
            0,
            now_us(),
            hello,
        )
        .encode();
        if sock.send_to(&pkt, target).is_err() {
            return false;
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut buf = [0u8; 2048];
        while Instant::now() < deadline {
            let Ok((n, _from)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if let Some(p) = Packet::decode(&buf[..n]) {
                if p.ptype == PacketType::HelloAck {
                    return true;
                }
            }
        }
        false
    };

    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let target: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let mut engine = Engine::new();
    engine.start_source(make_opts()).expect("首次启动发送端失败");
    let udp1 = Arc::clone(&engine.source.as_ref().unwrap().udp);
    assert_eq!(udp1.local_port, port, "首次启动应绑定到指定端口");
    assert!(send_hello_and_expect_ack(target, &sock), "首次启动应能握手");

    engine.stop_source();
    // 停止后 RunningSource 及其持有的 UdpPort/Session 引用应全部释放（只剩测试持有的 udp1）
    assert_eq!(
        Arc::strong_count(&udp1),
        1,
        "停止发送端后 UdpPort 仍被其它对象持有（引用环导致端口泄漏）"
    );
    drop(udp1);

    engine.start_source(make_opts()).expect("重启发送端失败");
    assert_eq!(
        engine.source.as_ref().unwrap().udp.local_port,
        port,
        "重启后应仍绑定到原端口"
    );
    assert!(
        send_hello_and_expect_ack(target, &sock),
        "重启后应能在原端口完成握手（手机重新连接）"
    );
    engine.stop_source();
}

/// 组播模式下没有序号缺口、但持续出现迟到/欠载（高抖动）时，也应触发源端回退单播。
#[test]
fn multicast_late_and_underrun_fallback_to_unicast() {
    let source_addr: SocketAddr = SOURCE_ADDR.parse().unwrap();
    let receiver_addr: SocketAddr = RECEIVER_ADDR.parse().unwrap();
    let (mut source, mut receiver, to_receiver, to_source, _mc, mc_gate) =
        make_pair(AudioQuality::Standard, TransportPolicy::Auto);
    mc_gate.store(true, Ordering::SeqCst);
    receiver.start(0);
    let mut seq: u32 = 0;
    let mut fallback_at: Option<i64> = None;
    for step in 0..=700i64 {
        let now = step * 10_000;
        drain_to(&to_receiver, |d| receiver.on_packet(d, source_addr, now));
        drain_to(&to_source, |d| source.on_packet(d, receiver_addr, now));
        receiver.on_tick(now);
        source.on_tick(now);
        drain_to(&to_receiver, |d| receiver.on_packet(d, source_addr, now));
        drain_to(&to_source, |d| source.on_packet(d, receiver_addr, now));
        if source.transport_mode() == TransportMode::Multicast
            && receiver.transport_mode() == TransportMode::Multicast
        {
            // 组播音频连续到达（无序号缺口），但模拟高抖动导致的迟到/播放丢弃
            if now % 20_000 == 0 {
                let pkt = source.build_audio_packet(seq, now, 0, &[0x66u8; 64]);
                receiver.on_packet(&pkt, source_addr, now + 2_000);
                seq += 1;
            }
            if now % 300_000 == 0 {
                receiver.note_playback_late_drop(3);
            }
        }
        if source.transport_fallback() {
            fallback_at = Some(now);
            break;
        }
        if now >= 3_500_000 {
            // 到 3.5s 仍未回退时注入一帧单播音频，避免接收端按音频超时进入重连影响观测
            if now == 3_500_000 {
                let pkt = source.build_audio_packet(seq, now, 0, &[0x77u8; 64]);
                receiver.on_packet(&pkt, source_addr, now + 2_000);
                seq += 1;
            }
        }
    }
    let fb = fallback_at.expect("组播持续迟到/欠载时未回退单播");
    assert!(
        fb <= 4_000_000,
        "组播高抖动回退应较快触发（宽限期 + 2 个 STATS 窗口），实际 {fb}us"
    );
    assert_eq!(source.transport_mode(), TransportMode::Unicast);
    assert!(source.transport_fallback());
}
