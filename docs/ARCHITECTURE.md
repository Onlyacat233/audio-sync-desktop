# 架构与移植说明

> 面向用户的使用说明见根目录 `README.md`；版本历史见 `CHANGELOG.md`。
> 协议 v2 的字段定义、状态机与算法细节以 Android 端仓库 `docs/ARCHITECTURE.md` 为准，本文件记录桌面端的模块划分、实现取舍与验证方式。

## 模块结构（`src/`）

| 模块 | 对应 Android 端 | 说明 |
|---|---|---|
| `protocol.rs` | `core/Protocol.kt` | 协议 v2 包头（32B 小端）与全部负载编解码（HELLO/HELLO_ACK/PONG/STATS/SET_DELAY/MCAST_PROBE/MCAST_ACK/SET_TRANSPORT），严格长度校验 |
| `quality.rs` | `core/AudioQuality.kt` | 音质档位、传输策略、传输模式 |
| `clock.rs` / `clock_sync.rs` | `core/MonotonicClock.kt` / `sync/ClockSync.kt` | 进程内单调时钟（us）；NTP 四时间戳时钟同步（7 样本中位数 + 1/4 平滑、RTT 门限与放宽、跳变拒绝） |
| `jitter.rs` | `sync/JitterBuffer.kt` | 按 seq 升序插入、去重、容量 220/800、迟到 80ms 丢弃、过期丢弃 |
| `stats.rs` | `core/SequenceGapDetector.kt` / `sync/ReceiverStats.kt` / `sync/AdaptiveDelay.kt` | 序号缺口检测、接收端 1s 窗口统计与建议延迟、源端自适应延迟（快升慢降） |
| `timeline.rs` | `sync/PlaybackTimeline.kt` / `PlaybackScheduler.kt` / `Resampler.kt` | 理想播放时刻、漂移校正速率（死区 30ms、±0.1%、低通）、流式线性重采样 |
| `conceal.rs` | `playback/PcmConceal.kt` | 丢包隐蔽（×1/4、×1/16、静音，最多 8 帧） |
| `adpcm.rs` | `codec/PcmCodec.kt` | 4:1 IMA ADPCM 编解码（3 字节状态头 + nibble） |
| `opus_codec.rs` | `codec/OpusEncoder.kt` / `OpusDecoder.kt` | 纯 Rust Opus 封装（opus-pure），48kHz 立体声 20ms，i16 入口 |
| `discovery.rs` | `core/Discovery.kt` | BEACON 编解码、名称截断、手动地址解析、发现列表（3s 过期、最多 16 项） |
| `udp.rs` | `transport/UdpPort.kt` / `DiscoveryPort.kt` / `DiscoveryManager.kt` | 音频/控制 UDP（单收包线程 + fanout 发送线程，队列 64 帧，收发缓冲区 1MB，单播扇出/组播单发，组播加入离开；停止时断开 targets provider 引用避免端口泄漏；Windows 下收发线程提升为高优先级）；发现端口 57430 与 DiscoveryService |
| `source_session.rs` | `core/SourceSession.kt` | 源端会话状态机：槽位/peerId 分配、HELLO_ACK/PONG、STATS 评估、SET_DELAY、组播探测/切换/回退、SET_TRANSPORT |
| `receiver_session.rs` | `core/ReceiverSession.kt` | 接收端会话状态机：握手重试、时钟同步、重连、STATS 上报、MCAST_ACK、SET_DELAY/SET_TRANSPORT；组播模式下持续迟到/欠载计入上报 loss_frames 以促使源端回退单播 |
| `source_pipeline.rs` | `source/SourcePipeline.kt` | 采集队列（16/80）→ 编码线程（1ms/2ms）→ AUDIO 包 fanout；PCM 5ms 子帧拆分与均匀喂入；Opus→ADPCM 回退 |
| `capture.rs` | `capture/SystemAudioCapture.kt` | 采集源抽象：ToneSource（测试音）、CpalInputSource（跨平台输入/监听设备）、WasapiLoopbackSource（Windows 设备回环）、ProcessLoopbackSource（Windows 进程回环：排除本进程树，float32 读取并乘增益补偿）；统一转换到 48kHz 立体声 20ms 帧与样本时钟时间戳 |
| `sink.rs` | `playback/AudioPlayer.kt` | 输出端抽象：CpalSink（48kHz 立体声、支持设备常见全部采样格式 F32/I16/I32/U16/U8/I8/I24/U24/I64/U32/U64/F64、±0.1% 变速、输出延迟估计）、NullSink（录制校验）；设备枚举 |
| `receiver_playback.rs` | `playback/ReceiverPlayback.kt` | 接收播放线程：提前 30ms 解码、readyQueue（8/40）、到期提交（15ms 节流/背压 2/6 帧）、统一隐蔽、欠载静音补帧、调度误差统计；Windows 下提升为最高线程优先级并启用 1ms 定时器精度（5ms 档 1ms / 20ms 档 2ms 轮询） |
| `engine.rs` | `core/SyncEngine.kt` | 会话编排：启动/停止发送端与接收端、20ms 控制线程、BEACON 广播与探测应答、发现服务、状态快照；Windows 发送端系统声音采集时编排本机同步（本机监听 → 压低原声 → 进程回环采集，失败自动回退设备回环并提示） |
| `win_audio.rs` | —（Android 由系统处理） | Windows 会话压低：独立 MTA 线程每 300ms 枚举默认输出设备的音频会话，把其他应用的会话音量临时压到 0.002（约 -54dB）并记录原音量，停止时恢复；恢复文件 `%TEMP%\audio-sync-duck-recovery.txt` 用于异常退出后的下次启动恢复 |
| `local_monitor.rs` | —（Android 用闹钟通道延迟回放） | Windows 本机延迟监听：把采集帧按「采集时刻 + 会话延迟 D − 输出延迟」提交到本进程默认输出设备；仅与进程回环采集配合（排除本进程树，避免自激回声）；监听线程提升为最高优先级并启用 1ms 定时器精度 |
| `win_timing.rs` | — | Windows 定时与优先级辅助：`timeBeginPeriod(1)` 守卫（Drop 时恢复）与 `SetThreadPriority` 封装（播放/监听线程用 TIME_CRITICAL，UDP 线程用 HIGHEST） |
| `ui.rs` | `ui/SyncScreen.kt` + `SyncViewModel.kt` | egui 界面（现代深色主题）：顶部栏（角色分段切换、运行状态徽标）、卡片式设置、指标磁贴、宽屏双栏 / 窄屏单栏自适应、发现列表与接收端卡片、Windows 本机延迟同步开关 |
| `main.rs` | — | 入口：GUI / `--version` / `--help` / `--selftest` / `--devices`；Windows 发布版为 GUI 子系统（不弹终端窗口），CLI 模式附着父控制台输出 |

## 线程模型

- **UDP 收包线程**（每个 UdpPort 一个）：收包 → 会话 `on_packet`（会话由 `Arc<Mutex<…>>` 保护）。
- **UDP fanout 发送线程**：从 64 帧队列取包，每帧发送前取活跃目标快照；组播模式且已配置组地址时单发组播，否则逐目标单播。
- **控制线程**（每会话一个，20ms）：调用会话 `on_tick`；发送端同步传输方式到 UdpPort，并每秒广播 BEACON。
- **编码线程**（发送端）：2ms（PCM 1ms）循环取采集队列帧编码并封装 AUDIO 包入 fanout 队列。
- **采集线程**：ToneSource / WASAPI 回环 / cpal 输入回调把样本转换为 20ms 帧后回调管线。
- **播放线程**（接收端）：4ms（5ms 档 2ms）循环执行 tick；输出回调（cpal）从队列取帧写入设备。
- **发现服务**：UDP 57430 收包线程 + 200ms ticker（列表为空时每 2s 广播 PROBE，清理过期项）。
- **本机同步压低线程**（Windows 发送端本机同步时）：MTA 线程首次立即扫描并压低，之后每 300ms 扫描新出现的其他应用音频会话；停止时恢复原音量。
- **本机延迟监听线程**（Windows 发送端本机同步时）：4ms 循环按「采集时刻 + 延迟 D − 输出延迟」提交采集帧到本进程输出端，欠载补 20ms 静音帧。
- **Windows 实时性**：`cpal` 启用 `realtime` 特性（WASAPI 回调线程走 MMCSS，运行时动态加载 `avrt.dll`）；播放与本机监听线程 `THREAD_PRIORITY_TIME_CRITICAL`，UDP 收发线程 `THREAD_PRIORITY_HIGHEST`；播放/监听线程持有 `timeBeginPeriod(1)` 守卫。
- 采集/播放线程内不做阻塞式网络调用；会话锁内只做状态更新，发送回调内不重入会话。

## 与 Android 端的主要差异（v1.0）

1. **发送端本机播放（Windows 延迟同步；Linux 不接管）**：Windows 默认开启「本机延迟同步播放」——用进程回环采集（排除本进程树）取得其他应用的系统声音，同时把其他应用会话音量临时压到 0.002（约 -54dB）并记录原音量，再由本机延迟监听按延迟 D 播放，使本机与接收端同步。实测静音或音量归零会让回环采集同样静音（采集点在会话音量处理之后），因此采用「压低 + float32 采集 ×500 增益还原」。停止会话恢复原音量；异常退出时由恢复文件在下次启动还原。系统不支持进程回环或启动失败时自动回退为设备回环采集，界面提示本机声音会比接收端提前约延迟 D。Linux 发送端不接管本机播放：本机原声立即出声，接收端按延迟 D 播放。
2. **Opus 编解码为纯 Rust**：不依赖 MediaCodec / libopus C 库，Windows 无需额外运行库；发送端不做 384k→256k→96k 的逐级降码率尝试（初始化失败直接回退 ADPCM 384k），解码端与 Android 产生/接收的 Opus 包完全兼容。
3. **设备 ID 不持久化**：接收端每次会话随机生成 16 字节 deviceId（同一会话内重连由源端按新会话处理；对端源端仍按 deviceId 复用槽位）。
4. **播放输出端**：cpal 共享模式，输出延迟由回调时间戳估计（clamp 0..60ms）；要求输出设备支持 48kHz 立体声，兼容 cpal 全部 PCM 采样格式（F32/I16/I32/U16/U8/I8/I24/U24/I64/U32/U64/F64），自动选择 48kHz 立体声配置时优先 F32/I16 等高质量格式。输出端异常时上报错误并结束播放线程（不自动重建，需重启会话），比 Android 的看门狗重建更简单。
5. **时间戳基准**：桌面端使用进程内单调时钟（us），与 Android 的 elapsedRealtime 数值不同但语义一致（协议只要求同一会话内单调）。
6. **Windows 声音采集**：设备回环采集输出设备混音（f32/i16/i32 等，非 48kHz 或声道非立体声时自动重采样/混为 48kHz 立体声）；本机同步使用进程回环（排除本进程树，WAVEFORMATEXTENSIBLE float32 + AUTOCONVERTPCM 直接输出 48kHz 立体声，读出后乘增益还原被压低的信号）。
7. **发布版不弹终端窗口**：Windows 发布版使用 GUI 子系统（`windows_subsystem = "windows"`），启动图形界面时不出现控制台窗口；带命令行参数时附着父控制台以便查看 `--version` / `--selftest` / `--devices` 输出。

## 测试与验证

- **单元测试**（各模块 `#[cfg(test)]`）：协议编解码与非法输入、时钟同步、抖动缓冲、统计与自适应延迟、时间轴/调度器/重采样、丢包隐蔽、ADPCM 往返（SNR）、Opus 往返与多码率、发现编解码与列表、采集转换器（44.1k 单声道→48k 立体声）、采集帧时间戳单调性。
- **协议互操作测试**（`tests/session_flow.rs`，确定性仿真时间）：
  - 单播：HELLO→HELLO_ACK→PING/PONG→时钟就绪→AUDIO 按序取出→STATS 回传与接收端列表统计；
  - AUTO 组播：MCAST_PROBE→MCAST_ACK→SET_TRANSPORT(MULTICAST)→组播音频→停流后连续两个零接收窗口回退 UNICAST→SET_TRANSPORT(UNICAST)，并验证接收端未反复重连；
  - 伪造源 IP / 错误长度 / 坏魔数包被丢弃且不 panic。
- **同机回环自检**（`audio-sync --selftest`）：真实线程 + 真实 UDP 回环（127.0.0.1）+ 模拟发送端采集（ToneSource）+ 空输出录制，校验状态、发送/接收/播放帧数、丢包/迟到/欠载、录制音频 RMS 与过零频率（440/660Hz）。
- **v0.1.0 实际结果（Windows x64，Rust 1.100.1 GNU 工具链）**：
  - `cargo test`：库单元测试 31 通过，`tests/session_flow.rs` 3 项通过；
  - `audio-sync --selftest all`（发布版）：无损 PCM 与高/标准/省流 Opus 四档均 PASS（发送/接收/播放帧数正常，迟到 0、丢包 0、欠载 0、重连 0，同步误差 1–2ms；录制音频 RMS≈8054、过零频率约 570–573Hz，与 0.35 幅度 440/660Hz 测试音吻合）；
  - 发布版界面：启动后用截屏确认中文渲染、接收端首屏布局、自动发现提示与页脚文案（发送端页与运行中指标面板未逐一截屏检查）；`--devices` 在有音频端点时能列出输出设备与回环设备；
  - 发布 exe 的 PE 导入表只包含 Windows 系统 DLL（kernel32/ole32/user32/gdi32/ws2_32/mmdevapi/dwrite/OPENGL32 等），不含 VC++ 运行库或 MinGW 运行库（libwinpthread/libgcc_s）；
  - 发布包：`dist/audio-sync-v0.1.0-windows-x64.exe`（7.93 MB）与 `audio-sync-v0.1.0-windows-x64.zip`（3.9 MB）。
- **v0.1.1 实际结果（Windows Server 2025 x64，远程音频端点）**：
  - `cargo test`：库单元测试 32 通过（含 U8 输出中心值与采样格式优先级回归测试），`tests/session_flow.rs` 3 项通过；发布版 `--selftest all` 四档音质全部 PASS；
  - 真实音频端点实验（独立进程循环播放 440Hz / 0.4 幅度测试音，进程回环排除本进程树）：未压低采集 RMS 9262.9、峰值 13138；压低到 0.002 后以 float32 采集 ×500 增益还原 RMS 9263.3、峰值 13138；会话音量 0.002 → 停止后恢复 1.0；
  - 引擎级本机同步探针：`local_monitor=true`、被压低会话 3 个（本进程除外）、进程回环稳定 20 帧/400ms 无丢帧、状态含本机同步提示、恢复文件运行中存在且停止后清除；
  - 界面渲染检查（egui 视口截图，1.5× 缩放）：接收端空闲、发送端空闲 / 运行中 / 窄屏单列均布局与中文渲染正常。
- **v0.1.2 实际结果（Windows Server 2025 x64）**：
  - `cargo test`：库单元测试 32 通过，`tests/session_flow.rs` 5 项通过（新增：发送端停止后 `UdpPort` 引用计数归 1、同端口重启可重新握手；组播无丢包但持续迟到/欠载时源端在宽限期 + 2 个 STATS 窗口内回退单播）；
  - 本机真实 UDP 组播环路探针（Engine 发送端 AUTO → 组播，无损 5ms，接收端空输出）：5.5 秒发送 1095 / 接收 1094 / 播放 1073 帧，丢包 0、迟到 0、欠载 0、延迟 D 160ms，收发两端均显示组播组地址；
  - 发布版 PE 子系统 = 2（GUI），无参数启动窗口正常且不弹终端；重定向/管道下 `--version`、`--devices` 输出正常。
- **v0.1.3 补充（Windows 接收端偶发杂音排查与加固）**：
  - 实测本机当前系统定时器精度为 1ms；发布版 `cpal` 启用 `realtime` 前后均由真实设备回环录音验证：无损 5ms 档播放 6.6 秒，稳态无静音窗口、无异常样本跳变，接收端迟到/丢包/欠载均为 0（RDP 远程音频端点会间歇掉线，探针出现 late 突增属端点消失而非播放逻辑）；
  - 新增 `win_timing.rs` 与线程优先级/定时器加固，`cargo test` 32 单元 + 5 集成通过，发布版 `--selftest all` 四档 PASS；真实 Wi-Fi 偶发杂音是否消除需真机确认。
- **v1.0.0**：版本号升级为正式版 1.0.0（代码基于 v0.1.3），重新构建并复跑 `cargo test`（32 单元 + 5 集成）、`--selftest all` 四档与 GUI 启动检查。
- **未覆盖**：真实 Android 手机联调、真实 Wi-Fi 环境下的组播丢包/回退与偶发杂音效果、本机延迟播放的实际听感同步、真实声卡（非远程音频端点）的 WASAPI 回环与 cpal 输出、Linux 构建与运行、长时间稳定性。

## 网络与防火墙

- 端口：UDP 57421（音频/控制，单播与组播共用）、UDP 57430（发现）。Windows 首次监听会触发防火墙授权提示，需允许专用网络。
- Windows 上若源端 57421 被占用会自动回退临时端口并提示（接收端改用自动发现或 `IP:临时端口`）；接收端 57421 被占用时回退临时端口并通过 HELLO `localPort` 告知源端。
- 组播：Windows 回环默认加入默认接口；接收端按到源地址的路由出口选择加入接口；Linux 由内核按路由选择。
