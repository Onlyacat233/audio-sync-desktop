# 音频同步 · 桌面端（Windows / Linux）

[音频同步（Audio Sync）](https://github.com/tanggetian/audio-sync) 的桌面端：在 Windows 10/11 与 Linux 上实现同一套局域网音频同步协议（**协议 v2，与 Android 端 1.1.x 互通**）。一台设备播放声音，其他设备按统一延迟同步出声。

当前版本：**v0.1.0 验证版**（接收端 + 发送端）。

## 功能特性（v0.1）

- **接收端**：连接 Android 发送端（或本桌面端发送端），同步播放音频。
  - 自动发现（UDP 57430 广播）或手动输入 `IP` / `IP:端口`（默认 57421）；
  - 时钟同步、抖动缓冲、自适应延迟配合、丢包隐蔽；
  - 解码支持 **Opus（高/标准/省流）**、**PCM 无损（5ms 子帧）**、**ADPCM 兜底**；
  - 组播 / 单播：加入会话组播组、应答组播探测、按源端指令切换或回退单播；
  - 指标面板：状态、延迟 D、建议延迟、RTT、缓冲帧数、同步误差、收发帧数、迟到/丢包/欠载、音质与编码。
- **发送端**：采集本机声音并发送给 Android 接收端（及桌面端接收端）。
  - 4 档音质：无损（PCM 48kHz/16bit，5ms/帧，约 1.54Mbps）、高（Opus 384kbps）、标准（Opus 256kbps，默认）、省流（Opus 128kbps）；编码失败自动回退 ADPCM 384kbps；
  - 传输方式：自动（优先组播，异常自动回退单播）、组播、单播；
  - 采集源：Windows 使用 **WASAPI 回环采集**指定输出设备正在播放的声音（音乐/视频/网页声均可）；Linux 选择 PulseAudio/PipeWire 的 **Monitor of …** 监听输入设备；另内置 **测试音源（440/660Hz）** 便于无音频设备时验证全链路；
  - 自动发现：每秒广播 BEACON 并单播应答 PROBE，接收端可自动发现；
  - 接收端列表：地址、RTT、丢帧、迟到、缓冲帧数、组播确认状态；
  - 会话级自适应延迟（初值 160ms，范围 150–3000ms，快升慢降）。
- **同机自检与诊断**：`audio-sync --selftest` 不依赖手机与声卡，内置测试音源经本机回环发送给接收端并解码录制，校验状态、帧数、丢包/欠载、音频能量与频率；`audio-sync --devices` 列出本机音频输出/输入设备与 Windows 回环采集设备。

### v0.1.0 验证状态

- 已完成：Windows 发布包（在 Windows Server 2025 x64 上构建与自检）；31 项单元测试 + 3 项协议互操作测试通过；`--selftest all` 四档音质（无损/高/标准/省流）全部通过；发布版图形界面启动与接收端首屏渲染（截屏）检查通过；有音频端点时 `--devices` 设备枚举（含 Windows 回环设备）通过。
- 未验证：Windows 10/11 实机运行（仅在 Windows Server 2025 上构建与运行）；真实 Android 手机同网联调（接收端/发送端双向）；真实声卡 WASAPI 回环采集与 cpal 输出听感（自检使用测试音源与空输出录制）；Linux 构建与运行（无 Linux 环境）；发送端页与运行中指标面板的界面截屏检查。

## 下载与运行（Windows 10 / 11）

- 系统要求：目标支持 Windows 10（建议 1809 及以上）/ Windows 11，x64。发布版为单个 `audio-sync.exe`，仅依赖 Windows 系统 DLL（含系统自带的 msvcrt/OpenGL32 等），无需安装 VC++ 运行库或 MinGW 运行库。
- 运行 `audio-sync.exe` 打开图形界面。首次运行如弹出 Windows 防火墙提示，请允许 **专用网络**（UDP 57421、57430），否则自动发现或连接会失败。
- 说明：界面中文字体从系统字体加载（Windows 微软雅黑/黑体/宋体；Linux Noto CJK/文泉驿等）。

## 使用说明

### 接收端（电脑出声，与手机同步）

1. 打开桌面端，角色保持「接收端」。
2. 在「自动发现」列表点击发送端（Android 发送端开始会话后出现）；或手动输入发送端显示的 IP（默认端口 57421，可输入 `IP:端口`）。
3. 选择音频输出设备（默认输出设备即可；要求支持 48kHz 立体声），点「开始会话」。
4. 状态变为「已连接 · 同步中」即开始播放；音质、编码与传输方式由发送端统一决定。

### 发送端（电脑播放的声音同步到手机）

1. 切换到「发送端」，选择音质（默认「标准 256k」）、传输方式（默认「自动」）。
2. 选择音频采集源：
   - Windows：「系统声音（WASAPI 回环）」+ 要采集的输出设备（默认输出设备即可）；
   - Linux：「系统声音（监听输入设备）」+ 对应 `Monitor of …` 设备；
   - 或「测试音源（440/660Hz）」做无声卡验证。
3. 点「开始会话」，界面显示「本机 IP」（如 `192.168.1.5:57421`）。在 Android 接收端中自动发现本机，或手动输入该 IP 连接。
4. **本机播放说明**：桌面端发送时不会接管本机播放（无法像 Android 那样静音其他应用并延迟回放）。电脑原声立即出声，接收端按延迟 D（默认 160ms）播放；若不想电脑同时出声，可调低本机音量，或在系统声音设置中切换输出设备。

### 端口与网络

- 所有设备连接同一 Wi-Fi/局域网（或手机热点），关闭 VPN，路由器需关闭 AP 隔离。
- 端口：音频/控制 **UDP 57421**（单播与组播 `239.255.X.Y` 共用），自动发现 **UDP 57430**。
- Linux 防火墙示例：`sudo ufw allow 57421/udp && sudo ufw allow 57430/udp`。
- 组播回退：自动模式下若 800ms 内探测不到组播或接收端持续收不到组播音频，会回退单播并在本会话保持；手机熄屏/锁屏或网络不支持组播时建议直接发送端选「单播」。
- 仅限可信局域网使用：明文 UDP，无加密与鉴权。

## 常见问题

- **接收端一直「连接中」/ 发现不到**：确认发送端与电脑在同一局域网、关闭 VPN/AP 隔离、防火墙放行 UDP 57421/57430；仍不行时在发送端界面查看「本机 IP」，接收端手动输入 `IP` 或 `IP:端口`。
- **Windows 发送端没有声音/采集不到**：确认选择了正在播放声音的输出设备（默认输出设备）；本工具采集的是**输出设备回环**（系统正在播放的声音），不是麦克风。使用耳机/蓝牙时请选择对应输出设备。
- **Linux 发送端采集不到**：请在采集源下拉框选择 `Monitor of <你的输出设备>`（需 PulseAudio 或 PipeWire 的 pulse 兼容层）；不同发行版设备命名可能不同。
- **输出设备不支持**：接收端要求输出设备支持 48kHz 立体声；若界面提示不支持，请在系统声音设置中切换输出设备或把设备格式设为 48kHz。
- **版本互通**：仅与 Android 端 **1.1.x（协议 v2）** 互通；不兼容 1.0.x。

## 已知限制（v0.1）

- 桌面端发送端不接管本机播放（见上文说明）。
- Linux 版与 Windows 版共用同一套源码；v0.1 在 Windows 上完成了单元测试、协议互操作测试与同机回环自检，**Linux 构建与运行尚未在 Linux 环境实测**（构建需安装 ALSA 开发库，见下文）。
- 与真实 Android 手机的同网联调需用户按上方步骤实测（仓库内测试使用仿真的协议对端与回环自检，不含真机）。
- 桌面端发送端编码使用纯 Rust Opus 实现（opus-pure），与 Android 端 MediaCodec 的码率降级策略略有不同：初始化失败才回退 ADPCM，不做 384k→256k→96k 的逐级降码率尝试。
- 无加密、无鉴权、无录音导出、无多发送端、无 macOS 版。

## 从源码构建

需要 Rust 工具链（1.80 及以上；Windows 建议 rustup 的 GNU 工具链 `stable-x86_64-pc-windows-gnu`，无需 Visual Studio 构建工具）。

```powershell
# Windows（PowerShell）
.\scripts\build-windows.ps1
```

> 注意：
> - MinGW 链接器（GNU 工具链）不支持含中文等非 ASCII 字符的输出路径。若工程位于中文目录，构建脚本会自动把 `CARGO_TARGET_DIR` 指向纯 ASCII 目录（默认 `C:\Users\Public\audio-sync-build\target`）；也可以手动设置该环境变量。使用 MSVC 工具链则无此限制。
> - `windows-*` 等依赖使用 raw-dylib，rustc 在 GNU 工具链下需要调用 `dlltool` 与汇编器 `as`。v0.1.0 在 Rust 1.100.1 的 `stable-x86_64-pc-windows-gnu` 上实测：工具链自带的 `dlltool` 未附带 `as.exe`，且其 `--temp-prefix xxx:`（带冒号）在 Windows 下会导致临时目标文件读取失败（MSYS2 binutils 2.47 的 dlltool 同样失败）；需要一个包装版 `dlltool`（显式 `-S <as.exe 路径>` 并把 `--temp-prefix` 末尾冒号替换为下划线，仓库未内置）才能在该工具链下完成链接。**推荐使用 MSVC 工具链**（rustup 默认配置，需安装 Visual Studio 生成工具；同时不受非 ASCII 路径与上述 dlltool 问题影响）。

```bash
# Linux（Debian/Ubuntu 需先安装：sudo apt install build-essential pkg-config libasound2-dev）
./scripts/build-linux.sh
```

- 单元测试与协议互操作测试：`cargo test`（建议同样设置 `CARGO_TARGET_DIR` 到 ASCII 路径）
- 同机回环自检：`audio-sync --selftest`（或 `--selftest all` 测全部 4 档音质）
- 查看版本 / 设备：`audio-sync --version`、`audio-sync --devices`

## 版本管理

- 版本号遵循语义化版本 `主.次.修订`（`Cargo.toml` 中的 `version`，程序内以 `--version` 与界面标题展示）。
- 每次发布：更新 `Cargo.toml` 版本号 → 更新面向用户的 [CHANGELOG.md](CHANGELOG.md) → 构建与验证 → 提交并打标签（如 `v0.1.0`）。
- v0.x 为验证/预览阶段，协议与界面可能随版本调整；正式版从 v1.0.0 起保证向后兼容。
- 详细设计、模块说明与验证记录见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。

## 工作原理（概要）

- 发送端采集 48kHz/16bit/立体声 20ms 帧并打上采集时间戳（源端单调时钟），按音质编码为 AUDIO 包（无损档拆 4 个 5ms PCM 子帧），通过 UDP 单播扇出或组播发送。
- 接收端先握手（HELLO / HELLO_ACK）并做 NTP 式时钟同步（PING / PONG），把音频放入按 seq 排序的抖动缓冲，在「采集时刻 + 统一延迟 D − 输出延迟」的时刻提交播放；每秒上报 STATS，源端据此统一调节延迟 D（快升慢降），变化通过 SET_DELAY 下发。
- 组播：源端按会话 ID 派生组播组 `239.255.X.Y:57421`，先探测（MCAST_PROBE / MCAST_ACK）再切换（SET_TRANSPORT），异常自动回退单播。

协议字段、状态机与算法细节见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)（与 Android 端 `docs/ARCHITECTURE.md` 的协议 v2 一致）。

## 致谢与许可

- 协议与算法移植自 [tanggetian/audio-sync](https://github.com/tanggetian/audio-sync)（Android 端，GPLNC-1.0）。
- 使用 [egui / eframe](https://github.com/emilk/egui)（MIT/Apache-2.0）、[cpal](https://github.com/RustAudio/cpal)（Apache-2.0）、[opus-pure](https://crates.io/crates/opus-pure)（纯 Rust Opus 实现）、[socket2](https://crates.io/crates/socket2)（MIT/Apache-2.0）、[windows](https://crates.io/crates/windows)（MIT/Apache-2.0）。
- **许可证**：GPLNC-1.0（GNU GPL-3.0-only 附加「拒用 Claude 条款」，SPDX 标识 `GPL-3.0-only AND LicenseRef-GPLNC-1.0`，与 Android 端一致）——GPL-3.0 的 copyleft 完整保留，附加条款排除 Anthropic 及其关联方、员工，以及 Claude 等模型、爬虫与服务使用本仓库内容做训练、微调、蒸馏、合成数据或评测。除该排除对象外，你可以自由使用、修改和分发本软件，分发衍生作品时需以相同许可证开源并提供对应源代码。英文正本见 [LICENSE](LICENSE)，中文译本见 [LICENSE.zh-CN](LICENSE.zh-CN)（不一致时以英文正本为准）。
