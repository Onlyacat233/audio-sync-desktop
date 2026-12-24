//! 音频同步桌面端入口：默认启动图形界面；支持 --version / --help / --selftest 自检。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use audio_sync_desktop::capture::CaptureConfig;
use audio_sync_desktop::engine::{Engine, ReceiverOptions, SourceOptions};
use audio_sync_desktop::quality::{AudioQuality, TransportPolicy};
use audio_sync_desktop::receiver_session::ReceiverState;
use audio_sync_desktop::sink::SinkConfig;
use audio_sync_desktop::VERSION;

fn print_help() {
    println!("音频同步 · 桌面端 v{VERSION}（协议 v2，兼容 Android 端 1.1.x）");
    println!();
    println!("用法：audio-sync [选项]");
    println!("  （无选项）        启动图形界面（接收端 / 发送端）");
    println!("  -V, --version     显示版本号");
    println!("  -h, --help        显示本帮助");
    println!("  --selftest [档位] 同机回环自检：内置测试音源 → 发送端 → 本机回环 → 接收端（空输出并录制校验）");
    println!("                    档位：standard（默认同时测 standard+lossless）| lossless | high | low | all");
    println!("  --devices         列出本机音频输出/输入设备与 Windows 回环采集设备（诊断用）");
}

fn print_devices() -> ExitCode {
    println!("音频输出设备（接收端播放可选，要求 48kHz 立体声）：");
    let outs = audio_sync_desktop::sink::list_output_devices();
    if outs.is_empty() {
        println!("  （无）");
    }
    for d in &outs {
        println!("  - {d}");
    }
    #[cfg(windows)]
    {
        println!("Windows 回环采集设备（发送端采集系统声音可选）：");
        let loops = audio_sync_desktop::capture::wasapi::list_loopback_devices();
        if loops.is_empty() {
            println!("  （无，可改用默认输出设备或测试音源）");
        }
        for d in &loops {
            println!("  - {d}");
        }
    }
    println!("音频输入设备（Linux 下可选 Monitor 监听源采集系统声音）：");
    let ins = audio_sync_desktop::sink::list_input_devices();
    if ins.is_empty() {
        println!("  （无）");
    }
    for d in &ins {
        println!("  - {d}");
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("audio-sync {VERSION}（协议 v2，兼容 Android 端 1.1.x）");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--devices") {
        return print_devices();
    }
    if let Some(idx) = args.iter().position(|a| a == "--selftest") {
        let which = args.get(idx + 1).map(|s| s.as_str()).unwrap_or("default");
        return run_selftest_cli(which);
    }
    match audio_sync_desktop::ui::run_gui() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("界面启动失败：{e}");
            ExitCode::FAILURE
        }
    }
}

fn run_selftest_cli(which: &str) -> ExitCode {
    let list: Vec<AudioQuality> = match which {
        "default" => vec![AudioQuality::Standard, AudioQuality::Lossless],
        "standard" => vec![AudioQuality::Standard],
        "lossless" => vec![AudioQuality::Lossless],
        "high" => vec![AudioQuality::High],
        "low" => vec![AudioQuality::Low],
        "all" => AudioQuality::ALL.to_vec(),
        other => {
            eprintln!("未知自检档位：{other}（可用：standard|lossless|high|low|all）");
            return ExitCode::FAILURE;
        }
    };
    let mut failed = 0;
    for q in list {
        match run_selftest_once(q) {
            Ok(line) => println!("[PASS] {line}"),
            Err(e) => {
                failed += 1;
                eprintln!("[FAIL] 档位 {}：{e}", q.display_name());
            }
        }
    }
    if failed == 0 {
        println!("自检全部通过（同机回环，未使用真实手机/声卡）");
        ExitCode::SUCCESS
    } else {
        eprintln!("自检失败 {failed} 项");
        ExitCode::FAILURE
    }
}

/// 同机回环自检：发送端（测试音源、单播、临时端口、关闭发现）→ 127.0.0.1 → 接收端（空输出 + 录制）。
fn run_selftest_once(q: AudioQuality) -> Result<String, String> {
    let recorder = Arc::new(Mutex::new(Vec::<i16>::new()));
    let mut engine = Engine::new();
    engine.multi_session = true;
    engine.start_source(SourceOptions {
        device_name: "selftest".to_string(),
        quality: q,
        policy: TransportPolicy::Unicast,
        capture: CaptureConfig::Tone,
        bind_port: 0,
        discovery: false,
        local_sync: false,
    })?;
    let src_port = engine
        .source
        .as_ref()
        .ok_or("发送端未启动")?
        .udp
        .local_port;
    engine.start_receiver(ReceiverOptions {
        source_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), src_port),
        sink: SinkConfig::Null {
            recorder: Some(Arc::clone(&recorder)),
        },
        bind_port: 0,
        preferred_delay_ms: 0,
    })?;

    let t0 = Instant::now();
    let mut max_underruns: i64 = 0;
    let mut max_late: i64 = 0;
    let mut max_loss: i64 = 0;
    while t0.elapsed() < Duration::from_millis(4200) {
        thread::sleep(Duration::from_millis(150));
        if t0.elapsed() >= Duration::from_millis(1500) {
            if let Some(r) = engine.receiver.as_ref() {
                let st = r.status();
                max_underruns = max_underruns.max(st.underruns);
                max_late = max_late.max(st.late_frames);
                max_loss = max_loss.max(st.loss_frames);
            }
        }
    }
    let rstatus = engine.receiver.as_ref().ok_or("接收端未启动")?.status();
    let sstatus = engine.source.as_ref().ok_or("发送端未启动")?.status();
    engine.stop_all();

    let recorded = recorder.lock().map(|g| g.clone()).unwrap_or_default();
    let (rms, freq) = analyze_pcm(&recorded);
    let played = rstatus.played_frames;
    let min_played: u64 = if q.is_pcm() { 300 } else { 100 };

    let summary = format!(
        "档位={} 状态={} 编码={}·{}kbps·{}ms 已发送={} 已接收={} 已播放={} 迟到={} 丢包={} 欠载={} 重连={} 延迟D={}ms RTT={}ms 同步误差={}ms 接收端数={} | 录制样本={} RMS={:.0} 约={:.0}Hz",
        q.display_name(),
        rstatus.state.display_name(),
        rstatus.codec_name,
        rstatus.bitrate_kbps,
        rstatus.frame_duration_ms,
        sstatus.sent_frames,
        rstatus.received_frames,
        played,
        rstatus.late_frames,
        rstatus.loss_frames,
        rstatus.underruns,
        rstatus.reconnect_count,
        rstatus.delay_ms,
        rstatus.rtt_ms,
        rstatus.sync_error_ms,
        sstatus.receiver_count,
        recorded.len() / 2,
        rms,
        freq
    );

    let mut errs: Vec<String> = Vec::new();
    if rstatus.state != ReceiverState::Connected {
        errs.push(format!("接收端状态不是已连接：{}", rstatus.state.display_name()));
    }
    if sstatus.receiver_count != 1 {
        errs.push(format!("发送端识别接收端数={}（期望 1）", sstatus.receiver_count));
    }
    if played < min_played {
        errs.push(format!("已播放帧 {played} < {min_played}"));
    }
    if max_underruns > 3 {
        errs.push(format!("欠载过多：{max_underruns}"));
    }
    if max_loss > 0 || max_late > 5 {
        errs.push(format!("丢包/迟到异常：loss={max_loss} late={max_late}"));
    }
    if rms < 2500.0 {
        errs.push(format!("录制音频能量过低：RMS={rms:.0}"));
    }
    if !(350.0..=760.0).contains(&freq) {
        errs.push(format!("录制音频频率异常：约 {freq:.0}Hz（期望 440/660Hz 测试音）"));
    }
    if rstatus.codec_name != expected_codec(q) {
        errs.push(format!("编码={}（期望 {}）", rstatus.codec_name, expected_codec(q)));
    }
    if errs.is_empty() {
        Ok(summary)
    } else {
        Err(format!("{}｜{}", errs.join("；"), summary))
    }
}

fn expected_codec(q: AudioQuality) -> &'static str {
    if q.is_pcm() {
        "PCM"
    } else {
        "Opus"
    }
}

/// 简单分析录制 PCM（立体声交错）：跳过启动段后取 1.5 秒，返回（左声道 RMS，过零率估算频率 Hz）。
fn analyze_pcm(samples: &[i16]) -> (f64, f64) {
    let skip = 48_000 * 2 * 6 / 10; // 0.6s
    let take = 48_000 * 2 * 15 / 10; // 1.5s
    if samples.len() <= skip + 2000 {
        return (0.0, 0.0);
    }
    let seg = &samples[skip..samples.len().min(skip + take)];
    let mut sum = 0.0f64;
    let mut count = 0.0f64;
    for c in seg.chunks_exact(2) {
        let v = c[0] as f64;
        sum += v * v;
        count += 1.0;
    }
    let rms = (sum / count.max(1.0)).sqrt();

    let mut crossings = 0u32;
    let mut prev: i16 = 0;
    let mut started = false;
    let mut used = 0u32;
    for c in seg.chunks_exact(2) {
        let v = c[0];
        if v == 0 {
            continue;
        }
        used += 1;
        if started && ((prev > 0 && v < 0) || (prev < 0 && v > 0)) {
            crossings += 1;
        }
        prev = v;
        started = true;
    }
    let dur = used as f64 / 48_000.0;
    let freq = crossings as f64 / 2.0 / dur.max(1e-6);
    (rms, freq)
}
