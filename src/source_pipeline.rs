//! 源端音频管线（对应 Android `source/SourcePipeline.kt`）：
//! 采集帧 → 有界队列（PCM 子帧 80 / 其他 16）→ 编码线程（1ms/2ms 循环）→ AUDIO 包 fanout。
//!
//! - 无损档：RawPcm 直通，20ms 采集帧拆 4 个 5ms/960B 子帧，按 5ms 间隔均匀喂入（积压 ≥12 追赶至 ≤4）；
//! - 其他档：优先 Opus（20ms 帧，按档位码率），初始化/运行异常回退 ADPCM 384kbps 兜底；
//! - 输出帧序号由管线递增（每会话从 0），flags bit1 标记 PCM、bit0 标记 ADPCM。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::adpcm::AdpcmEncoder;
use crate::capture::CapturedFrame;
use crate::clock::now_us;
use crate::opus_codec::OpusEncoder;
use crate::protocol::{FLAG_ADPCM, FLAG_PCM};
use crate::quality::AudioQuality;
use crate::source_session::SourceSession;
use crate::udp::UdpPort;

const MAX_CAPTURE_QUEUE: usize = 16;
const PCM_CAPTURE_QUEUE: usize = 80;
/// PCM 子帧时间戳步进（us）。
const PCM_SUBFRAME_US: i64 = 5_000;
/// PCM 5ms 子帧 i16 采样数：48000 × 0.005 × 2 声道 = 480（960 字节）。
const PCM_SUBFRAME_SAMPLES: usize = 480;
/// 单次采集帧最多对应一个 20ms 周期（1920 i16）。
const CAPTURE_FRAME_SAMPLES: usize = 1920;
const PCM_PACING_CATCHUP_QUEUE: usize = 12;
const PCM_PACING_RESUME_QUEUE: usize = 4;
const ADPCM_BITRATE_KBPS: u32 = 384;

/// 管线对外发布的统计与当前编码信息。
pub struct PipelineStats {
    pub codec_name: Mutex<String>,
    pub bitrate_kbps: AtomicU32,
    pub is_adpcm: AtomicBool,
    pub is_pcm: AtomicBool,
    pub frame_duration_ms: AtomicU32,
    pub encoded_frames: AtomicU64,
    pub encoded_dropped: AtomicU64,
    pub capture_dropped: AtomicU64,
    pub backlog_dropped: AtomicU64,
    pub fallback_count: AtomicU64,
    pub codec_rebuilds: AtomicU64,
}

impl PipelineStats {
    fn new(codec_name: &str, bitrate_kbps: u32, is_adpcm: bool, is_pcm: bool, frame_ms: u32) -> Self {
        Self {
            codec_name: Mutex::new(codec_name.to_string()),
            bitrate_kbps: AtomicU32::new(bitrate_kbps),
            is_adpcm: AtomicBool::new(is_adpcm),
            is_pcm: AtomicBool::new(is_pcm),
            frame_duration_ms: AtomicU32::new(frame_ms),
            encoded_frames: AtomicU64::new(0),
            encoded_dropped: AtomicU64::new(0),
            capture_dropped: AtomicU64::new(0),
            backlog_dropped: AtomicU64::new(0),
            fallback_count: AtomicU64::new(0),
            codec_rebuilds: AtomicU64::new(0),
        }
    }

    pub fn codec_name(&self) -> String {
        self.codec_name.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

#[derive(Clone)]
struct QueueItem {
    data: Vec<i16>,
    capture_ts_us: i64,
}

struct QueueState {
    queue: VecDeque<QueueItem>,
    current: Option<QueueItem>,
    last_pcm_feed_us: i64,
    pcm_catch_up: bool,
}

struct Shared {
    running: AtomicBool,
    queue: Mutex<QueueState>,
    cv: Condvar,
    stats: Arc<PipelineStats>,
    quality: AudioQuality,
    session: Arc<Mutex<SourceSession>>,
    udp: Arc<UdpPort>,
}

/// 可克隆的采集帧入口（交给采集源回调使用）。
#[derive(Clone)]
pub struct SourcePipelineSender {
    shared: Arc<Shared>,
}

impl SourcePipelineSender {
    /// 采集线程投递一帧：PCM 档拆 4 个 5ms 子帧入队，非 PCM 档整帧入队；队满丢最旧并计数。
    pub fn on_captured_frame(&self, frame: &CapturedFrame) {
        if !self.shared.running.load(Ordering::SeqCst) {
            return;
        }
        let data = &frame.data;
        if data.is_empty() {
            return;
        }
        let stats = &self.shared.stats;
        let mut q = self.shared.queue.lock().unwrap();
        if self.shared.quality.is_pcm() {
            let max_bytes_items = CAPTURE_FRAME_SAMPLES.min(data.len());
            let count = max_bytes_items / PCM_SUBFRAME_SAMPLES;
            if count == 0 {
                return;
            }
            for i in 0..count {
                if q.queue.len() >= PCM_CAPTURE_QUEUE {
                    q.queue.pop_front();
                    stats.capture_dropped.fetch_add(1, Ordering::Relaxed);
                }
                let start = i * PCM_SUBFRAME_SAMPLES;
                q.queue.push_back(QueueItem {
                    data: data[start..start + PCM_SUBFRAME_SAMPLES].to_vec(),
                    capture_ts_us: frame.capture_ts_us + i as i64 * PCM_SUBFRAME_US,
                });
            }
        } else {
            if q.queue.len() >= MAX_CAPTURE_QUEUE {
                q.queue.pop_front();
                stats.capture_dropped.fetch_add(1, Ordering::Relaxed);
            }
            q.queue.push_back(QueueItem {
                data: data.to_vec(),
                capture_ts_us: frame.capture_ts_us,
            });
        }
        self.shared.cv.notify_all();
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        Arc::clone(&self.shared.stats)
    }
}

enum Encoder {
    Opus(OpusEncoder),
    Adpcm(AdpcmEncoder),
    Pcm,
}

/// 源端管线句柄：持有编码线程，stop() 结束并清理。
pub struct SourcePipelineHandle {
    shared: Arc<Shared>,
    pub sender: SourcePipelineSender,
    thread: Option<JoinHandle<()>>,
    stats: Arc<PipelineStats>,
}

impl SourcePipelineHandle {
    pub fn stats(&self) -> Arc<PipelineStats> {
        Arc::clone(&self.stats)
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    /// 停止编码线程、清空采集队列并释放当前编码器。
    pub fn stop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        self.shared.cv.notify_all();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        if let Ok(mut q) = self.shared.queue.lock() {
            q.queue.clear();
            q.current = None;
            q.last_pcm_feed_us = i64::MIN;
            q.pcm_catch_up = false;
        }
    }
}

impl Drop for SourcePipelineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn create_encoder(quality: AudioQuality, stats: &PipelineStats) -> Encoder {
    if quality.is_pcm() {
        *stats.codec_name.lock().unwrap() = "PCM".to_string();
        stats.bitrate_kbps.store(quality.bitrate_kbps() as u32, Ordering::Relaxed);
        stats.is_pcm.store(true, Ordering::Relaxed);
        stats.is_adpcm.store(false, Ordering::Relaxed);
        stats.frame_duration_ms.store(5, Ordering::Relaxed);
        return Encoder::Pcm;
    }
    let requested = quality.opus_bitrate_bps().unwrap_or(256_000);
    match OpusEncoder::new(requested) {
        Ok(enc) => {
            *stats.codec_name.lock().unwrap() = "Opus".to_string();
            stats.bitrate_kbps.store((enc.bitrate_bps() / 1000) as u32, Ordering::Relaxed);
            stats.is_pcm.store(false, Ordering::Relaxed);
            stats.is_adpcm.store(false, Ordering::Relaxed);
            stats.frame_duration_ms.store(20, Ordering::Relaxed);
            Encoder::Opus(enc)
        }
        Err(_) => {
            // Opus 初始化失败：回退 ADPCM 兜底
            stats.fallback_count.fetch_add(1, Ordering::Relaxed);
            stats.codec_rebuilds.fetch_add(1, Ordering::Relaxed);
            *stats.codec_name.lock().unwrap() = "ADPCM".to_string();
            stats.bitrate_kbps.store(ADPCM_BITRATE_KBPS, Ordering::Relaxed);
            stats.is_pcm.store(false, Ordering::Relaxed);
            stats.is_adpcm.store(true, Ordering::Relaxed);
            stats.frame_duration_ms.store(20, Ordering::Relaxed);
            Encoder::Adpcm(AdpcmEncoder::new())
        }
    }
}

/// 启动源端音频管线：创建初始编码器并启动编码线程。
pub fn start_source_pipeline(
    session: Arc<Mutex<SourceSession>>,
    udp: Arc<UdpPort>,
    quality: AudioQuality,
) -> SourcePipelineHandle {
    let stats = Arc::new(PipelineStats::new(
        if quality.is_pcm() { "PCM" } else { "Opus" },
        quality.bitrate_kbps() as u32,
        false,
        quality.is_pcm(),
        quality.frame_duration_ms() as u32,
    ));
    let shared = Arc::new(Shared {
        running: AtomicBool::new(true),
        queue: Mutex::new(QueueState {
            queue: VecDeque::with_capacity(PCM_CAPTURE_QUEUE),
            current: None,
            last_pcm_feed_us: i64::MIN,
            pcm_catch_up: false,
        }),
        cv: Condvar::new(),
        stats: Arc::clone(&stats),
        quality,
        session,
        udp,
    });
    let sender = SourcePipelineSender {
        shared: Arc::clone(&shared),
    };
    let thread_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("source-pipeline".into())
        .spawn(move || encoding_loop(thread_shared))
        .ok();
    SourcePipelineHandle {
        shared,
        sender,
        thread,
        stats,
    }
}

fn encoding_loop(shared: Arc<Shared>) {
    // 编码器仅在本线程内使用
    let mut encoder = create_encoder(shared.quality, &shared.stats);
    let mut seq: u32 = 0;
    let mut rebuild_attempted = false;

    while shared.running.load(Ordering::SeqCst) {
        // 取当前待编码帧
        let current: Option<QueueItem> = if shared.quality.is_pcm() {
            let now = now_us();
            let mut q = shared.queue.lock().unwrap();
            if q.current.is_none() {
                let backlog = q.queue.len();
                if backlog >= PCM_PACING_CATCHUP_QUEUE {
                    q.pcm_catch_up = true;
                }
                let allowed = if q.pcm_catch_up {
                    if backlog <= PCM_PACING_RESUME_QUEUE {
                        q.pcm_catch_up = false;
                    }
                    backlog > 0
                } else {
                    backlog > 0
                        && (q.last_pcm_feed_us == i64::MIN || now - q.last_pcm_feed_us >= PCM_SUBFRAME_US)
                };
                if allowed {
                    q.current = q.queue.pop_front();
                    if q.current.is_some() {
                        q.last_pcm_feed_us = now;
                    }
                }
            }
            q.current.take()
        } else {
            let mut q = shared.queue.lock().unwrap();
            if q.current.is_none() {
                q.current = q.queue.pop_front();
            }
            q.current.take()
        };

        if let Some(item) = current {
            // 编码一帧并生成 AUDIO 包
            let encoded: Option<(Vec<u8>, u16)> = match &mut encoder {
                Encoder::Pcm => {
                    // 960 字节 = 480 i16 小端
                    let mut bytes = Vec::with_capacity(item.data.len() * 2);
                    for &s in &item.data {
                        bytes.extend_from_slice(&s.to_le_bytes());
                    }
                    Some((bytes, FLAG_PCM))
                }
                Encoder::Opus(enc) => match enc.encode(&item.data) {
                    Ok(pkt) => Some((pkt, 0)),
                    Err(_) => {
                        // 运行异常：Opus 先重建一次，再失败切 ADPCM 兜底
                        let switched = handle_broken(&mut encoder, &shared.stats, &mut rebuild_attempted);
                        match &mut encoder {
                            Encoder::Opus(enc2) if switched == 1 => enc2.encode(&item.data).ok().map(|p| (p, 0)),
                            Encoder::Adpcm(a) => a.encode(&item.data).map(|b| (b, FLAG_ADPCM)),
                            _ => None,
                        }
                    }
                },
                Encoder::Adpcm(enc) => enc.encode(&item.data).map(|b| (b, FLAG_ADPCM)),
            };
            if let Some((payload, flags)) = encoded {
                let packet = shared
                    .session
                    .lock()
                    .map(|s| s.build_audio_packet(seq, item.capture_ts_us, flags, &payload))
                    .unwrap_or_default();
                if !packet.is_empty() {
                    seq = seq.wrapping_add(1);
                    if shared.udp.enqueue_fanout(&packet) {
                        shared.stats.encoded_frames.fetch_add(1, Ordering::Relaxed);
                    } else {
                        shared.stats.encoded_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        let sleep_ms = if shared.quality.is_pcm() { 1 } else { 2 };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
}

/// 处理编码器异常：Opus 首次异常重建一次（返回 1），仍失败或 ADPCM 异常切/重建 ADPCM（返回 0）。
fn handle_broken(encoder: &mut Encoder, stats: &PipelineStats, rebuild_attempted: &mut bool) -> u8 {
    if let Encoder::Opus(_) = encoder {
        if !*rebuild_attempted {
            *rebuild_attempted = true;
            stats.codec_rebuilds.fetch_add(1, Ordering::Relaxed);
            let br = stats.bitrate_kbps.load(Ordering::Relaxed) as i32 * 1000;
            if let Ok(new_enc) = OpusEncoder::new(if br > 0 { br } else { 256_000 }) {
                *encoder = Encoder::Opus(new_enc);
                return 1;
            }
        }
        // 重建失败或已重建过：切 ADPCM 兜底
        stats.fallback_count.fetch_add(1, Ordering::Relaxed);
    }
    stats.codec_rebuilds.fetch_add(1, Ordering::Relaxed);
    *stats.codec_name.lock().unwrap() = "ADPCM".to_string();
    stats.bitrate_kbps.store(ADPCM_BITRATE_KBPS, Ordering::Relaxed);
    stats.is_pcm.store(false, Ordering::Relaxed);
    stats.is_adpcm.store(true, Ordering::Relaxed);
    stats.frame_duration_ms.store(20, Ordering::Relaxed);
    *encoder = Encoder::Adpcm(AdpcmEncoder::new());
    0
}

/// 编码器当前码率（kbps，供测试/展示）。
#[allow(dead_code)]
pub fn encoder_bitrate_kbps(enc_kind: &str, quality: AudioQuality) -> u32 {
    match enc_kind {
        "ADPCM" => ADPCM_BITRATE_KBPS,
        "PCM" => quality.bitrate_kbps() as u32,
        _ => (quality.opus_bitrate_bps().unwrap_or(256_000) / 1000) as u32,
    }
}
