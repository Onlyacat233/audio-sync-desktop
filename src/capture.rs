//! 系统声音采集源（发送端使用）：
//! - [ToneSource]：内置 440/660Hz 测试音源（跨平台，无需音频设备即可验证全链路）；
//! - [CpalInputSource]：cpal 输入设备采集（Linux 下选择 "Monitor of …" 监听源即可采集系统声音）；
//! - [WasapiLoopbackSource]（仅 Windows）：WASAPI 回环采集默认/指定输出设备正在播放的声音。
//!
//! 所有采集源统一输出 48kHz/16bit/立体声 20ms 帧，帧时间戳使用样本时钟
//! （首帧对齐墙钟，之后每帧严格 +20ms，偏差超过 200ms 才重新对齐），与 Android 端一致。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::Sample;

use crate::clock::now_us;

/// 每帧时长（毫秒）与采样参数。
pub const CAPTURE_FRAME_MS: usize = 20;
pub const CAPTURE_SAMPLE_RATE: u32 = 48_000;
pub const CAPTURE_CHANNELS: usize = 2;
/// 单帧采样数（每声道 960）。
pub const CAPTURE_FRAME_SAMPLES_PER_CH: usize = CAPTURE_SAMPLE_RATE as usize * CAPTURE_FRAME_MS / 1000;
/// 单帧 i16 交错采样总数：960 × 2 = 1920（对应 3840 字节 PCM）。
pub const CAPTURE_FRAME_SAMPLES: usize = CAPTURE_FRAME_SAMPLES_PER_CH * CAPTURE_CHANNELS;

/// 采集到的一帧 20ms 48kHz 立体声 16bit PCM。
#[derive(Clone)]
pub struct CapturedFrame {
    pub data: Vec<i16>,
    pub capture_ts_us: i64,
}

pub type FrameHandler = Box<dyn FnMut(CapturedFrame) + Send>;

/// 采集源统一接口。
pub trait CaptureSource: Send {
    /// 启动采集并把整帧回调到 on_frame；失败返回可读错误。
    fn start(&mut self, on_frame: FrameHandler) -> Result<(), String>;
    fn stop(&mut self);
}

/// 采集帧时间戳生成器：首帧对齐墙钟，之后严格每帧 +frame_us；与墙钟偏差超过 200ms 才重新对齐。
pub struct FrameClock {
    initialized: bool,
    next_ts_us: i64,
    frame_us: i64,
}

impl FrameClock {
    pub fn new(frame_ms: i64) -> Self {
        Self {
            initialized: false,
            next_ts_us: 0,
            frame_us: frame_ms * 1000,
        }
    }

    pub fn next(&mut self) -> i64 {
        let wall = now_us() - self.frame_us;
        // 用独立标记判断首帧，避免首帧时间戳恰好为 0 时被误判为未初始化
        if !self.initialized || (wall - self.next_ts_us).abs() > 200_000 {
            self.initialized = true;
            self.next_ts_us = wall;
        }
        let ts = self.next_ts_us;
        self.next_ts_us += self.frame_us;
        ts
    }
}

/// 把任意声道/采样率/位深的输入样本转换为 48kHz 立体声 20ms i16 帧。
pub struct CaptureConverter {
    in_channels: usize,
    in_rate: u32,
    /// 每个输出帧消耗的输入帧数（in_rate / 48000）。
    step: f64,
    /// 输入侧待重采样缓冲（立体声 f32）。
    inbuf: Vec<[f32; 2]>,
    /// 输入缓冲起点对应的相位（相对 inbuf[0]）。
    phase: f64,
    /// 输出 48k 立体声 i16 累积缓冲。
    out: Vec<i16>,
}

impl CaptureConverter {
    pub fn new(in_channels: usize, in_rate: u32) -> Self {
        let ch = in_channels.max(1);
        let rate = if in_rate == 0 { 48_000 } else { in_rate };
        Self {
            in_channels: ch,
            in_rate: rate,
            step: rate as f64 / 48_000.0,
            inbuf: Vec::new(),
            phase: 0.0,
            out: Vec::with_capacity(CAPTURE_FRAME_SAMPLES * 2),
        }
    }

    /// 喂入一段交错 f32 采样，返回本次凑满的全部 20ms 帧（每帧 1920 个 i16）。
    pub fn push_f32(&mut self, samples: &[f32]) -> Vec<Vec<i16>> {
        let ch = self.in_channels;
        let full = samples.len() / ch;
        for i in 0..full {
            let base = i * ch;
            let l = samples[base];
            let r = if ch >= 2 { samples[base + 1] } else { l };
            self.inbuf.push([l, r]);
        }

        if self.in_rate == 48_000 {
            // 先取出再输出，避免同时可变借用 inbuf 与 self
            let drained: Vec<[f32; 2]> = self.inbuf.drain(..).collect();
            for fr in drained {
                self.push_out(fr);
            }
        } else {
            // 线性插值重采样，跨回调保持相位连续
            let len = self.inbuf.len() as f64;
            while self.phase + 1.0 < len {
                let i0 = self.phase.floor() as usize;
                let i1 = (i0 + 1).min(self.inbuf.len() - 1);
                let frac = (self.phase - i0 as f64) as f32;
                let a = self.inbuf[i0];
                let b = self.inbuf[i1];
                self.push_out([
                    a[0] + (b[0] - a[0]) * frac,
                    a[1] + (b[1] - a[1]) * frac,
                ]);
                self.phase += self.step;
            }
            // 丢弃已经越过相位起点的输入帧，保留跨回调重叠的一帧
            let drop_n = self.phase.floor() as usize;
            if drop_n > 0 {
                let n = drop_n.min(self.inbuf.len());
                self.inbuf.drain(0..n);
                self.phase -= n as f64;
            }
        }

        let mut frames = Vec::new();
        while self.out.len() >= CAPTURE_FRAME_SAMPLES {
            let rest = self.out.split_off(CAPTURE_FRAME_SAMPLES);
            frames.push(std::mem::replace(&mut self.out, rest));
        }
        frames
    }

    fn push_out(&mut self, fr: [f32; 2]) {
        self.out.push(f32_to_i16(fr[0]));
        self.out.push(f32_to_i16(fr[1]));
    }
}

#[inline]
fn f32_to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// 内置测试音源：每 0.5 秒在 440Hz 与 660Hz 之间切换，幅度 0.35，带 5ms 淡入淡出避免爆音。
pub struct ToneSource {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ToneSource {
    pub fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }
}

impl Default for ToneSource {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureSource for ToneSource {
    fn start(&mut self, mut on_frame: FrameHandler) -> Result<(), String> {
        self.stop.store(false, Ordering::SeqCst);
        let stop = Arc::clone(&self.stop);
        let thread = thread::Builder::new()
            .name("tone-source".into())
            .spawn(move || {
                let mut clock = FrameClock::new(CAPTURE_FRAME_MS as i64);
                let mut sample_idx: u64 = 0;
                let mut next_emit = Instant::now();
                while !stop.load(Ordering::SeqCst) {
                    let mut pcm = Vec::with_capacity(CAPTURE_FRAME_SAMPLES);
                    for i in 0..CAPTURE_FRAME_SAMPLES_PER_CH {
                        let n = sample_idx + i as u64;
                        let t = n as f32 / CAPTURE_SAMPLE_RATE as f32;
                        // 每 0.5 秒切换一次音高
                        let freq = if ((n as f32 / CAPTURE_SAMPLE_RATE as f32) % 1.0) < 0.5 {
                            440.0f32
                        } else {
                            660.0f32
                        };
                        // 每 0.5 秒区间首尾 5ms 淡入淡出
                        let phase_in_half = (n as f32 / CAPTURE_SAMPLE_RATE as f32) % 0.5;
                        let env = if phase_in_half < 0.005 {
                            phase_in_half / 0.005
                        } else if phase_in_half > 0.495 {
                            (0.5 - phase_in_half) / 0.005
                        } else {
                            1.0
                        };
                        let s = (t * freq * std::f32::consts::TAU).sin() * 0.35 * env;
                        let v = f32_to_i16(s);
                        pcm.push(v);
                        pcm.push(v);
                    }
                    sample_idx += CAPTURE_FRAME_SAMPLES_PER_CH as u64;
                    let ts = clock.next();
                    on_frame(CapturedFrame {
                        data: pcm,
                        capture_ts_us: ts,
                    });
                    next_emit += Duration::from_millis(CAPTURE_FRAME_MS as u64);
                    let now = Instant::now();
                    if next_emit > now {
                        thread::sleep(next_emit - now);
                    } else {
                        // 落后超过 200ms 时重新对齐节拍，避免突发追帧
                        if (now - next_emit).as_millis() > 200 {
                            next_emit = now;
                        }
                    }
                }
            })
            .map_err(|e| format!("启动测试音源线程失败：{e}"))?;
        self.thread = Some(thread);
        Ok(())
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// cpal 输入设备采集源（跨平台）：Linux 下选择 PulseAudio/PipeWire 的 "Monitor of …" 监听源
/// 即可采集系统正在播放的声音；在 Windows 上可用于麦克风等输入设备。
pub struct CpalInputSource {
    device_name: Option<String>,
    stream: Option<cpal::Stream>,
}

impl CpalInputSource {
    pub fn new(device_name: Option<String>) -> Self {
        Self {
            device_name,
            stream: None,
        }
    }

    fn build_stream<T>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        sample_format_channels: usize,
        sample_rate: u32,
        mut on_frame: FrameHandler,
    ) -> Result<cpal::Stream, String>
    where
        T: cpal::SizedSample,
        f32: cpal::FromSample<T>,
    {
        use cpal::traits::{DeviceTrait, StreamTrait};
        let mut converter = CaptureConverter::new(sample_format_channels, sample_rate);
        let mut clock = FrameClock::new(CAPTURE_FRAME_MS as i64);
        let err_msg = Arc::new(std::sync::Mutex::new(String::new()));
        let err_msg_cb = Arc::clone(&err_msg);
        let stream = device
            .build_input_stream::<T, _, _>(
                config,
                move |data: &[T], _info: &cpal::InputCallbackInfo| {
                    let f: Vec<f32> = data.iter().map(|s| f32::from_sample(*s)).collect();
                    for frame in converter.push_f32(&f) {
                        let ts = clock.next();
                        on_frame(CapturedFrame {
                            data: frame,
                            capture_ts_us: ts,
                        });
                    }
                },
                move |err| {
                    if let Ok(mut g) = err_msg_cb.lock() {
                        *g = err.to_string();
                    }
                },
                None,
            )
            .map_err(|e| format!("创建采集流失败：{e}"))?;
        stream.play().map_err(|e| format!("启动采集流失败：{e}"))?;
        Ok(stream)
    }
}

impl CaptureSource for CpalInputSource {
    fn start(&mut self, on_frame: FrameHandler) -> Result<(), String> {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        let device = match &self.device_name {
            Some(name) if !name.is_empty() => {
                let mut found = None;
                if let Ok(devices) = host.input_devices() {
                    for d in devices {
                        if let Ok(desc) = d.description() {
                            if desc.name() == name {
                                found = Some(d);
                                break;
                            }
                        }
                    }
                }
                found.ok_or_else(|| format!("找不到输入/监听设备：{name}"))?
            }
            _ => host.default_input_device().ok_or_else(|| "没有可用的输入/监听设备".to_string())?,
        };
        let default_cfg = device
            .default_input_config()
            .map_err(|e| format!("无法读取输入设备默认格式：{e}"))?;
        let format = default_cfg.sample_format();
        let channels = default_cfg.channels() as usize;
        let sample_rate = default_cfg.sample_rate();
        let config: cpal::StreamConfig = default_cfg.config();
        let stream = match format {
            cpal::SampleFormat::I16 => Self::build_stream::<i16>(&device, config, channels, sample_rate, on_frame)?,
            cpal::SampleFormat::F32 => Self::build_stream::<f32>(&device, config, channels, sample_rate, on_frame)?,
            cpal::SampleFormat::U16 => Self::build_stream::<u16>(&device, config, channels, sample_rate, on_frame)?,
            cpal::SampleFormat::I32 => Self::build_stream::<i32>(&device, config, channels, sample_rate, on_frame)?,
            other => return Err(format!("不支持的输入采样格式：{other:?}")),
        };
        self.stream = Some(stream);
        Ok(())
    }

    fn stop(&mut self) {
        // 丢弃 Stream 即停止采集
        self.stream.take();
    }
}

/// 采集源配置（由界面选择）。
#[derive(Clone, Debug)]
pub enum CaptureConfig {
    /// 内置测试音源（440/660Hz）。
    Tone,
    /// cpal 输入设备（Linux 下为监听源）。
    InputDevice { device_name: Option<String> },
    /// Windows WASAPI 回环采集输出设备（None=默认输出设备）。
    #[cfg(windows)]
    SystemLoopback { device_index: Option<usize> },
}

/// 按配置创建采集源。
pub fn create_capture(cfg: &CaptureConfig) -> Box<dyn CaptureSource> {
    match cfg {
        CaptureConfig::Tone => Box::new(ToneSource::new()),
        CaptureConfig::InputDevice { device_name } => Box::new(CpalInputSource::new(device_name.clone())),
        #[cfg(windows)]
        CaptureConfig::SystemLoopback { device_index } => {
            Box::new(wasapi::WasapiLoopbackSource::new(*device_index))
        }
    }
}

/// Windows WASAPI 回环采集实现（仅 Windows 编译）。
#[cfg(windows)]
pub mod wasapi {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::{null_mut, NonNull};

    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    fn open_enumerator() -> Result<IMMDeviceEnumerator, String> {
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| format!("创建音频设备枚举器失败：{e}"))
    }

    fn get_device(enumerator: &IMMDeviceEnumerator, index: Option<usize>) -> Result<IMMDevice, String> {
        unsafe {
            match index {
                None => enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| format!("获取默认输出设备失败：{e}")),
                Some(i) => {
                    let collection = enumerator
                        .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                        .map_err(|e| format!("枚举输出设备失败：{e}"))?;
                    let count = collection.GetCount().map_err(|e| format!("读取输出设备数量失败：{e}"))?;
                    if (i as u32) >= count {
                        return Err(format!("输出设备序号越界：{i} ≥ {count}"));
                    }
                    collection.Item(i as u32).map_err(|e| format!("打开输出设备失败：{e}"))
                }
            }
        }
    }

    /// 列出可回环采集的输出设备（活动渲染端点），返回界面展示标签（下标即 device_index）。
    pub fn list_loopback_devices() -> Vec<String> {
        let mut out = Vec::new();
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let need_uninit = hr.is_ok();
            let result = (|| -> Result<Vec<String>, String> {
                let enumerator = open_enumerator()?;
                let collection = enumerator
                    .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                    .map_err(|e| e.to_string())?;
                let count = collection.GetCount().map_err(|e| e.to_string())?;
                let mut v = Vec::new();
                for i in 0..count {
                    let label = match collection.Item(i) {
                        Ok(dev) => {
                            let id = dev
                                .GetId()
                                .ok()
                                .and_then(|p| p.to_string().ok())
                                .unwrap_or_default();
                            let tail: String = id.chars().rev().take(12).collect::<String>().chars().rev().collect();
                            if tail.is_empty() {
                                format!("输出设备 #{}", i + 1)
                            } else {
                                format!("输出设备 #{}（{}）", i + 1, tail)
                            }
                        }
                        Err(_) => format!("输出设备 #{}", i + 1),
                    };
                    v.push(label);
                }
                Ok(v)
            })();
            if need_uninit {
                CoUninitialize();
            }
            if let Ok(v) = result {
                out = v;
            }
        }
        out
    }

    /// WASAPI 回环采集源：把输出设备正在播放的声音转换为 20ms 48kHz 立体声 i16 帧。
    pub struct WasapiLoopbackSource {
        device_index: Option<usize>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl WasapiLoopbackSource {
        pub fn new(device_index: Option<usize>) -> Self {
            Self {
                device_index,
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
            }
        }
    }

    impl CaptureSource for WasapiLoopbackSource {
        fn start(&mut self, mut on_frame: FrameHandler) -> Result<(), String> {
            self.stop.store(false, Ordering::SeqCst);
            let stop = Arc::clone(&self.stop);
            let index = self.device_index;
            let (tx, rx) = mpsc::channel::<Result<(), String>>();
            let thread = thread::Builder::new()
                .name("wasapi-loopback".into())
                .spawn(move || {
                    run_loopback(index, stop, &mut on_frame, tx);
                })
                .map_err(|e| format!("启动回环采集线程失败：{e}"))?;
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => {
                    self.thread = Some(thread);
                    Ok(())
                }
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => {
                    self.stop.store(true, Ordering::SeqCst);
                    Err("启动 WASAPI 回环采集超时".to_string())
                }
            }
        }

        fn stop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    fn run_loopback(
        device_index: Option<usize>,
        stop: Arc<AtomicBool>,
        on_frame: &mut FrameHandler,
        init_tx: mpsc::Sender<Result<(), String>>,
    ) {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let need_uninit = hr.is_ok();
            let result = run_loopback_inner(device_index, &stop, on_frame, &init_tx);
            if need_uninit {
                CoUninitialize();
            }
            if let Err(e) = result {
                // 若初始化阶段已失败由 init_tx 通知；运行期错误忽略（停止时正常退出）
                let _ = init_tx.send(Err(e));
            }
        }
    }

    unsafe fn run_loopback_inner(
        device_index: Option<usize>,
        stop: &Arc<AtomicBool>,
        on_frame: &mut FrameHandler,
        init_tx: &mpsc::Sender<Result<(), String>>,
    ) -> Result<(), String> {
        let enumerator = open_enumerator()?;
        let device = get_device(&enumerator, device_index)?;
        // 激活 IAudioClient（typed 包装，需要 StructuredStorage/Variant 特性以提供 PROPVARIANT 类型）
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("激活音频客户端失败：{e}"))?;

        let pwfx = client.GetMixFormat().map_err(|e| format!("读取设备混音格式失败：{e}"))?;
        if pwfx.is_null() {
            return Err("设备混音格式为空".to_string());
        }
        let wfx: WAVEFORMATEX = *pwfx;
        let channels = wfx.nChannels as usize;
        let rate = wfx.nSamplesPerSec;
        let bits = wfx.wBitsPerSample as usize;
        let tag = wfx.wFormatTag;
        // 判断采样编码：WAVE_FORMAT_IEEE_FLOAT(3) / PCM(1) / EXTENSIBLE(0xFFFE) 看 SubFormat.Data1
        let mut kind = tag;
        if tag == 0xFFFE {
            // WAVEFORMATEXTENSIBLE 的 SubFormat GUID 起始于偏移 24，其 Data1 为 u32 小端
            let p = pwfx as *const u8;
            let d1 = u32::from_le_bytes([*p.add(24), *p.add(25), *p.add(26), *p.add(27)]);
            kind = if d1 == 3 { 3 } else { 1 };
        }
        if channels == 0 || rate == 0 {
            return Err("设备混音格式无效".to_string());
        }

        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000, // 100ms 缓冲（100ns 单位）
                0,
                pwfx,
                None,
            )
            .map_err(|e| format!("初始化回环采集失败：{e}"))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("获取采集客户端失败：{e}"))?;
        client.Start().map_err(|e| format!("启动回环采集失败：{e}"))?;

        // 初始化成功：通知调用方可以开始会话
        let _ = init_tx.send(Ok(()));
        let mut converter = CaptureConverter::new(channels, rate);
        let mut clock = FrameClock::new(CAPTURE_FRAME_MS as i64);

        while !stop.load(Ordering::SeqCst) {
            let mut packet = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => break,
            };
            if packet == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            while packet > 0 && !stop.load(Ordering::SeqCst) {
                let mut data: *mut u8 = null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                if capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                if frames > 0 {
                    let n = frames as usize * channels;
                    let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                    let mut samples: Vec<f32> = Vec::with_capacity(n);
                    if silent || data.is_null() {
                        samples.resize(n, 0.0);
                    } else if kind == 3 && bits == 32 {
                        let s = std::slice::from_raw_parts(data as *const f32, n);
                        samples.extend_from_slice(s);
                    } else if bits == 16 {
                        let s = std::slice::from_raw_parts(data as *const i16, n);
                        samples.extend(s.iter().map(|&v| v as f32 / 32768.0));
                    } else if bits == 32 {
                        let s = std::slice::from_raw_parts(data as *const i32, n);
                        samples.extend(s.iter().map(|&v| v as f32 / 2_147_483_648.0));
                    } else {
                        // 不支持的位置深（如 24bit 打包）：补静音避免崩溃
                        samples.resize(n, 0.0);
                    }
                    for frame in converter.push_f32(&samples) {
                        let ts = clock.next();
                        on_frame(CapturedFrame {
                            data: frame,
                            capture_ts_us: ts,
                        });
                    }
                }
                let _ = capture.ReleaseBuffer(frames);
                packet = capture.GetNextPacketSize().unwrap_or(0);
            }
        }
        let _ = client.Stop();
        CoTaskMemFree(Some(pwfx as *const c_void));
        Ok(())
    }

    /// 保留给未来使用的空指针辅助（避免 NonNull 未使用告警）。
    #[allow(dead_code)]
    fn non_null(p: *mut c_void) -> Option<NonNull<c_void>> {
        NonNull::new(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converter_passes_through_48k_stereo() {
        let mut c = CaptureConverter::new(2, 48_000);
        let mut input = Vec::new();
        for i in 0..CAPTURE_FRAME_SAMPLES_PER_CH * 2 {
            let v = ((i % 100) as f32) / 100.0;
            input.push(v);
            input.push(-v);
        }
        let frames = c.push_f32(&input);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].len(), CAPTURE_FRAME_SAMPLES);
        // 第一帧首样本 = 0，第二样本 = 0
        assert_eq!(frames[0][0], 0);
    }

    #[test]
    fn converter_resamples_44100_mono_to_48k_stereo() {
        let mut c = CaptureConverter::new(1, 44_100);
        // 1 秒 44.1k 单声道正弦
        let mut input = Vec::new();
        for i in 0..44_100 {
            let t = i as f32 / 44_100.0;
            input.push((t * 440.0 * std::f32::consts::TAU).sin() * 0.5);
        }
        let frames = c.push_f32(&input);
        // 约 50 帧 20ms（48k 共 48000 采样 = 50 帧）；留 1 帧插值边界余量
        assert!(frames.len() >= 49 && frames.len() <= 51, "got {}", frames.len());
        for f in &frames {
            assert_eq!(f.len(), CAPTURE_FRAME_SAMPLES);
        }
    }

    #[test]
    fn frame_clock_is_strictly_monotonic() {
        let mut fc = FrameClock::new(20);
        let a = fc.next();
        let b = fc.next();
        let c = fc.next();
        assert_eq!(b - a, 20_000);
        assert_eq!(c - b, 20_000);
    }
}
