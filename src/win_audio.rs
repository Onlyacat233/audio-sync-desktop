//! Windows 音频会话压低（本机同步播放时让其他应用的「原声」几乎听不见）。
//!
//! 注意：WASAPI 回环（设备/进程）采集点位于会话音量/静音处理之后——静音或音量归零会让采集信号同样变静音。
//! 因此本机同步采用「压低而非静音」：把其他应用会话音量设为极低（约 -54dB，0.2%），
//! 采集端用 float32 格式读取并按 1/0.2% = ×500 增益还原（float32 尾数保证还原后精度足够）。
//!
//! - 独立 MTA 线程每 300ms 枚举默认输出设备的音频会话：非本进程、原本未静音且尚未压低的会话被压低并记录原音量；
//! - 停止（或 Drop）时恢复全部原音量；
//! - 进程异常退出时会把待恢复列表写入临时文件，下次启动调用 [`recover_pending`] 或在启动压低前自动恢复。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    ISimpleAudioVolume, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

/// 压低后的会话音量（0.2%，约 -54dB）。
pub const DUCK_VOLUME: f32 = 0.002;
/// 采集端补偿增益（500 倍），用于还原被压低的信号。
pub const DUCK_GAIN: f32 = 1.0 / DUCK_VOLUME;

fn recovery_path() -> std::path::PathBuf {
    std::env::temp_dir().join("audio-sync-duck-recovery.txt")
}

/// 读取崩溃恢复文件：会话实例标识 → 原始音量。
fn load_recovery() -> HashMap<String, f32> {
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(recovery_path()) {
        for line in text.lines() {
            if let Some((vol, id)) = line.split_once('\t') {
                if let Ok(v) = vol.parse::<f32>() {
                    map.insert(id.to_string(), v);
                }
            }
        }
    }
    map
}

fn save_recovery(map: &HashMap<String, f32>) {
    if map.is_empty() {
        let _ = std::fs::remove_file(recovery_path());
        return;
    }
    let mut text = String::new();
    for (id, v) in map {
        text.push_str(&format!("{:.6}\t{}\n", v, id));
    }
    let _ = std::fs::write(recovery_path(), text);
}

/// 会话压低控制器：启动后持续压低其他应用的音频会话；停止（或 Drop）时恢复。
pub struct SessionDucker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    count: Arc<AtomicUsize>,
}

impl SessionDucker {
    /// 启动压低线程（立即扫描一次，之后每 300ms 扫描新出现的会话）。
    pub fn start() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let stop_t = Arc::clone(&stop);
        let count_t = Arc::clone(&count);
        let thread = thread::Builder::new()
            .name("session-ducker".into())
            .spawn(move || unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let need_uninit = hr.is_ok();
                let own_pid = std::process::id();
                // 被压低的会话：实例标识 → (音量对象, 原始音量)
                let mut ducked: HashMap<String, (ISimpleAudioVolume, f32)> = HashMap::new();
                // 上次崩溃遗留的待恢复记录：启动时先恢复，之后不再参与循环扫描
                let mut pending = load_recovery();
                if !pending.is_empty() {
                    sweep_raw_restore(&mut pending);
                }
                // 先完成首次压低再通知启动成功，避免开播瞬间原声以满音量漏出
                sweep(own_pid, &mut ducked);
                save_active_recovery(&pending, &ducked);
                count_t.store(ducked.len(), Ordering::Relaxed);
                let _ = tx.send(Ok(()));
                while !stop_t.load(Ordering::SeqCst) {
                    for _ in 0..3 {
                        if stop_t.load(Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    if stop_t.load(Ordering::SeqCst) {
                        break;
                    }
                    sweep(own_pid, &mut ducked);
                    // 恢复记录 = 启动时未能恢复的遗留项 + 当前正在压低的会话（异常退出后下次启动可还原）
                    save_active_recovery(&pending, &ducked);
                    count_t.store(ducked.len(), Ordering::Relaxed);
                }
                // 恢复：还原全部被压低会话的原始音量
                for (_id, (vol, orig)) in ducked.drain() {
                    let _ = vol.SetMasterVolume(orig, std::ptr::null());
                }
                // 恢复文件里剩余未恢复的记录保留（下次启动再试）；本次已全部恢复则清空
                save_recovery(&pending);
                count_t.store(0, Ordering::Relaxed);
                if need_uninit {
                    CoUninitialize();
                }
            })
            .map_err(|e| format!("启动会话压低线程失败：{e}"))?;
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                thread: Some(thread),
                count,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                Err("会话压低线程启动超时".to_string())
            }
        }
    }

    /// 当前已被压低的其他应用会话数量。
    pub fn ducked_count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// 停止线程并恢复所有被压低的会话（幂等）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SessionDucker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 启动时恢复上次异常退出遗留的压低记录（不压低任何新会话）。
pub fn recover_pending() {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let need_uninit = hr.is_ok();
        let mut pending = load_recovery();
        if !pending.is_empty() {
            sweep_raw_restore(&mut pending);
            save_recovery(&pending);
        }
        if need_uninit {
            CoUninitialize();
        }
    }
}

/// 只做恢复：把待恢复记录中仍存在的会话还原到记录音量（不压低任何会话）。
unsafe fn sweep_raw_restore(pending: &mut HashMap<String, f32>) {
    if pending.is_empty() {
        return;
    }
    let Ok(enumerator) =
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    else {
        return;
    };
    let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
        return;
    };
    let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
        return;
    };
    let Ok(sessions) = manager.GetSessionEnumerator() else {
        return;
    };
    let Ok(count) = sessions.GetCount() else {
        return;
    };
    for i in 0..count {
        let Ok(ctrl) = sessions.GetSession(i as i32) else {
            continue;
        };
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        let id = match ctrl2.GetSessionInstanceIdentifier() {
            Ok(p) => p.to_string().unwrap_or_default(),
            Err(_) => continue,
        };
        if let Some(orig) = pending.remove(&id) {
            if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                let _ = vol.SetMasterVolume(orig, std::ptr::null());
            }
        }
    }
}

/// 把「待恢复遗留项 + 当前压低会话」合并写入恢复文件。
fn save_active_recovery(
    pending: &HashMap<String, f32>,
    ducked: &HashMap<String, (ISimpleAudioVolume, f32)>,
) {
    let mut rec = pending.clone();
    for (id, (_, orig)) in ducked {
        rec.insert(id.clone(), *orig);
    }
    save_recovery(&rec);
}

/// 枚举默认输出设备的会话：
/// 把非本进程、原本未静音、尚未压低的会话音量压到 [`DUCK_VOLUME`] 并记录原始音量。
unsafe fn sweep(
    own_pid: u32,
    ducked: &mut HashMap<String, (ISimpleAudioVolume, f32)>,
) {
    let Ok(enumerator) =
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    else {
        return;
    };
    let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
        return;
    };
    let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
        return;
    };
    let Ok(sessions) = manager.GetSessionEnumerator() else {
        return;
    };
    let Ok(count) = sessions.GetCount() else {
        return;
    };
    let mut seen: Vec<String> = Vec::new();
    for i in 0..count {
        let Ok(ctrl) = sessions.GetSession(i as i32) else {
            continue;
        };
        let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
            continue;
        };
        let pid = ctrl2.GetProcessId().unwrap_or(0);
        // 会话实例标识去重（避免每次扫描重复记录同一会话）
        let id = match ctrl2.GetSessionInstanceIdentifier() {
            Ok(p) => p.to_string().unwrap_or_default(),
            Err(_) => continue,
        };
        if id.is_empty() {
            continue;
        }
        seen.push(id.clone());
        let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() else {
            continue;
        };
        if pid == own_pid {
            continue; // 本进程（本机延迟监听）的会话不压低
        }
        if ducked.contains_key(&id) {
            continue;
        }
        // 用户原本静音的会话不去动它
        let orig_muted = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        if orig_muted {
            continue;
        }
        let orig_vol = vol.GetMasterVolume().unwrap_or(1.0).clamp(0.0, 1.0);
        // 已经比目标还低的会话不动（避免把用户刻意调低的音量抬回去）
        if orig_vol <= DUCK_VOLUME {
            continue;
        }
        if vol.SetMasterVolume(DUCK_VOLUME, std::ptr::null()).is_ok() {
            ducked.insert(id, (vol, orig_vol));
        }
    }
    // 清理已消失（应用退出 / 设备切换）的会话记录，避免之后无法重新压低
    ducked.retain(|id, _| seen.iter().any(|s| s == id));
}
