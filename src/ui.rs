//! egui 图形界面：接收端 / 发送端两个角色页，显示状态、指标与接收端列表。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;

use crate::capture::CaptureConfig;
use crate::discovery::parse_manual_address;
use crate::engine::{
    default_device_name, describe_capture, Engine, ReceiverOptions, SourceOptions,
};
use crate::protocol::AUDIO_PORT;
use crate::quality::{AudioQuality, TransportPolicy};
use crate::sink::{list_output_devices, SinkConfig};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoleTab {
    Receiver,
    Source,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureChoice {
    /// 系统声音（Windows：WASAPI 回环；Linux：选择监听输入设备）
    System,
    /// 内置测试音源
    Tone,
}

pub struct AudioSyncApp {
    engine: Engine,
    role: RoleTab,
    // 接收端设置
    source_input: String,
    sink_device: Option<String>,
    sink_devices: Vec<String>,
    // 发送端设置
    device_name: String,
    quality: AudioQuality,
    policy: TransportPolicy,
    capture_choice: CaptureChoice,
    capture_device_index: Option<usize>,
    loopback_devices: Vec<String>,
    #[allow(dead_code)]
    input_device: Option<String>,
    #[allow(dead_code)]
    input_devices: Vec<String>,
    // 刷新节拍
    last_refresh_time: f64,
    last_discovery_attempt: f64,
    // 提示
    ui_error: String,
}

impl AudioSyncApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_cjk_fonts(&cc.egui_ctx);
        let mut app = Self {
            engine: Engine::new(),
            role: RoleTab::Receiver,
            source_input: String::new(),
            sink_device: None,
            sink_devices: Vec::new(),
            device_name: default_device_name(),
            quality: AudioQuality::DEFAULT,
            policy: TransportPolicy::DEFAULT,
            capture_choice: CaptureChoice::System,
            capture_device_index: None,
            loopback_devices: Vec::new(),
            input_device: None,
            input_devices: Vec::new(),
            last_refresh_time: -100.0,
            last_discovery_attempt: -100.0,
            ui_error: String::new(),
        };
        app.refresh_devices();
        app
    }

    fn refresh_devices(&mut self) {
        self.sink_devices = list_output_devices();
        if let Some(sel) = &self.sink_device {
            if !self.sink_devices.contains(sel) {
                self.sink_device = None;
            }
        }
        #[cfg(windows)]
        {
            self.loopback_devices = crate::capture::wasapi::list_loopback_devices();
            if let Some(i) = self.capture_device_index {
                if i >= self.loopback_devices.len() {
                    self.capture_device_index = None;
                }
            }
        }
        #[cfg(not(windows))]
        {
            self.input_devices = crate::sink::list_input_devices();
            if let Some(sel) = &self.input_device {
                if !self.input_devices.contains(sel) {
                    self.input_device = None;
                }
            }
        }
    }

    fn is_running(&self) -> bool {
        self.engine.source.is_some() || self.engine.receiver.is_some()
    }

    fn build_capture_config(&self) -> CaptureConfig {
        match self.capture_choice {
            CaptureChoice::Tone => CaptureConfig::Tone,
            CaptureChoice::System => {
                #[cfg(windows)]
                {
                    CaptureConfig::SystemLoopback {
                        device_index: self.capture_device_index,
                    }
                }
                #[cfg(not(windows))]
                {
                    CaptureConfig::InputDevice {
                        device_name: self.input_device.clone(),
                    }
                }
            }
        }
    }

    fn start_receiver(&mut self) {
        self.ui_error.clear();
        let Some(hp) = parse_manual_address(&self.source_input, AUDIO_PORT) else {
            self.ui_error = "源地址无效：请输入 IPv4 地址（如 192.168.1.5）或 IPv4:端口".to_string();
            return;
        };
        let Ok(ip) = hp.host.parse::<Ipv4Addr>() else {
            self.ui_error = "源地址无效：仅支持 IPv4".to_string();
            return;
        };
        let opts = ReceiverOptions {
            source_addr: SocketAddr::new(IpAddr::V4(ip), hp.port),
            sink: SinkConfig::Cpal {
                device_name: self.sink_device.clone(),
            },
            bind_port: AUDIO_PORT,
            preferred_delay_ms: 0,
        };
        if let Err(e) = self.engine.start_receiver(opts) {
            self.ui_error = e;
        }
    }

    fn start_source(&mut self) {
        self.ui_error.clear();
        let name = if self.device_name.trim().is_empty() {
            default_device_name()
        } else {
            self.device_name.trim().to_string()
        };
        let opts = SourceOptions {
            device_name: name,
            quality: self.quality,
            policy: self.policy,
            capture: self.build_capture_config(),
            bind_port: AUDIO_PORT,
            discovery: true,
        };
        if let Err(e) = self.engine.start_source(opts) {
            self.ui_error = e;
        }
    }
}

impl eframe::App for AudioSyncApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let now = ui.input(|i| i.time);
        // 空闲时每 3 秒刷新设备列表
        if now - self.last_refresh_time >= 3.0 {
            self.last_refresh_time = now;
            self.refresh_devices();
        }
        // 接收端页空闲时确保自动发现服务运行（失败每 5 秒重试一次）
        if self.role == RoleTab::Receiver && self.engine.receiver.is_none() && now - self.last_discovery_attempt >= 5.0 {
            self.last_discovery_attempt = now;
            let _ = self.engine.ensure_discovery();
        }
        // 定期重绘以刷新指标
        ui.ctx().request_repaint_after(Duration::from_millis(100));

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                self.ui_header(ui);
                ui.add_space(6.0);
                self.ui_role_selector(ui);
                ui.add_space(8.0);
                match self.role {
                    RoleTab::Receiver => self.ui_receiver(ui),
                    RoleTab::Source => self.ui_source(ui),
                }
                ui.add_space(10.0);
                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "协议 v2 · 与 Android 端 1.1.x 互通 · 局域网明文 UDP（音频/控制 {}，发现 {}） · 仅限可信网络",
                        AUDIO_PORT,
                        crate::protocol::DISCOVERY_PORT
                    ))
                    .small()
                    .weak(),
                );
            });
        });
    }
}

impl AudioSyncApp {
    fn ui_header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("音频同步 · 桌面端");
            ui.label(egui::RichText::new(format!("v{}", crate::VERSION)).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (text, color) = if self.is_running() {
                    ("会话运行中", egui::Color32::from_rgb(46, 160, 67))
                } else {
                    ("空闲", egui::Color32::from_rgb(140, 140, 140))
                };
                ui.colored_label(color, text);
            });
        });
    }

    fn ui_role_selector(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("角色：");
            ui.add_enabled_ui(!self.is_running(), |ui| {
                ui.selectable_value(&mut self.role, RoleTab::Receiver, "接收端：接收并同步播放");
                ui.selectable_value(&mut self.role, RoleTab::Source, "发送端：采集并发送音频");
            });
            if self.is_running() {
                ui.label(egui::RichText::new("（会话运行中不可切换角色）").small().weak());
            }
        });
    }

    fn section_frame(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(egui::RichText::new(title).strong());
            ui.add_space(4.0);
            add(ui);
        });
    }

    fn ui_receiver(&mut self, ui: &mut egui::Ui) {
        let running = self.engine.receiver.is_some();
        // ---------- 连接设置 ----------
        Self::section_frame(ui, "连接设置", |ui| {
            ui.add_enabled_ui(!running, |ui| {
                egui::Grid::new("receiver_settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("源地址");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.source_input)
                                .desired_width(240.0)
                                .hint_text("发送端 IP，如 192.168.1.5 或 192.168.1.5:57421"),
                        );
                        ui.label(egui::RichText::new("默认端口 57421").small().weak());
                    });
                    ui.end_row();

                    ui.label("音频输出设备");
                    let selected_text = self
                        .sink_device
                        .clone()
                        .unwrap_or_else(|| "默认输出设备".to_string());
                    egui::ComboBox::from_id_salt("sink_device")
                        .selected_text(selected_text)
                        .width(320.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.sink_device, None, "默认输出设备");
                            for d in &self.sink_devices {
                                ui.selectable_value(&mut self.sink_device, Some(d.clone()), d);
                            }
                        });
                    ui.end_row();
                });

                ui.add_space(4.0);
                ui.label(egui::RichText::new("自动发现（同一局域网/热点）").strong());
                let discovered = self.engine.discover_sources();
                if let Some(err) = &self.engine.discovery_error {
                    ui.colored_label(egui::Color32::from_rgb(200, 120, 30), err);
                }
                if discovered.is_empty() {
                    ui.label(egui::RichText::new("未发现源设备：请确认发送端已开始会话、与本机在同一 Wi-Fi，并关闭 AP 隔离/VPN；也可手动输入源地址。").small().weak());
                } else {
                    for src in &discovered {
                        let label = format!("{}  ·  {}  （点击填入）", src.name, src.endpoint());
                        if ui.button(label).clicked() {
                            self.source_input = src.endpoint();
                        }
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let start = ui.add_enabled(!running, egui::Button::new("开始会话"));
                if start.clicked() {
                    self.start_receiver();
                }
                let stop = ui.add_enabled(running, egui::Button::new("停止会话"));
                if stop.clicked() {
                    self.engine.stop_receiver();
                    self.ui_error.clear();
                    self.last_discovery_attempt = -100.0;
                }
                if let Some(n) = &self.engine.notice {
                    ui.colored_label(egui::Color32::from_rgb(200, 120, 30), n);
                }
            });
            if !self.ui_error.is_empty() {
                ui.colored_label(egui::Color32::from_rgb(220, 60, 60), &self.ui_error);
            }
        });

        ui.add_space(8.0);

        // ---------- 会话状态与指标 ----------
        Self::section_frame(ui, "会话指标", |ui| {
            let Some(receiver) = self.engine.receiver.as_ref() else {
                ui.label(egui::RichText::new("未启动：选择发送端或等待自动发现后点击「开始会话」").weak());
                return;
            };
            let st = receiver.status();
            let state_color = match st.state {
                crate::receiver_session::ReceiverState::Connected => egui::Color32::from_rgb(46, 160, 67),
                crate::receiver_session::ReceiverState::Reconnecting => egui::Color32::from_rgb(200, 120, 30),
                crate::receiver_session::ReceiverState::Connecting => egui::Color32::from_rgb(120, 120, 200),
            };
            egui::Grid::new("receiver_metrics")
                .num_columns(4)
                .spacing([18.0, 6.0])
                .striped(true)
                .show(ui, |ui| {
                    ui.label("状态");
                    ui.colored_label(state_color, st.state.display_name());
                    ui.label("端到端延迟");
                    ui.label(format!("约 {} ms", st.delay_ms));
                    ui.end_row();

                    ui.label("当前延迟 D");
                    ui.label(format!("{} ms", st.delay_ms));
                    ui.label("建议延迟");
                    ui.label(format!("{} ms", st.suggested_delay_ms));
                    ui.end_row();

                    ui.label("RTT");
                    ui.label(format!("{} ms", st.rtt_ms));
                    ui.label("缓冲帧数");
                    ui.label(format!("{} 帧", st.buffered_frames));
                    ui.end_row();

                    ui.label("同步误差（平均调度偏差）");
                    ui.label(format!("{} ms", st.sync_error_ms));
                    ui.label("时钟同步");
                    ui.label(if st.clock_ready { "已就绪" } else { "同步中…" });
                    ui.end_row();

                    ui.label("已接收帧");
                    ui.label(format!("{}", st.received_frames));
                    ui.label("已播放帧");
                    ui.label(format!("{}", st.played_frames));
                    ui.end_row();

                    ui.label("迟到帧");
                    ui.label(format!("{}", st.late_frames));
                    ui.label("丢包（估算）");
                    ui.label(format!("{}", st.loss_frames));
                    ui.end_row();

                    ui.label("欠载");
                    ui.label(format!("{}", st.underruns));
                    ui.label("重连次数");
                    ui.label(format!("{}", st.reconnect_count));
                    ui.end_row();

                    ui.label("当前音质");
                    ui.label(st.quality.display_name());
                    ui.label("编码/码率");
                    ui.label(format!(
                        "{} · {} kbps · {}ms",
                        st.codec_name, st.bitrate_kbps, st.frame_duration_ms
                    ));
                    ui.end_row();

                    ui.label("传输方式");
                    ui.label(&st.multicast_text);
                    ui.label("本机 IP");
                    ui.label(format!("{}:{}", st.local_ip, st.local_port));
                    ui.end_row();

                    ui.label("源地址");
                    ui.label(&st.source_text);
                    ui.label("peerId");
                    ui.label(format!("{}", st.peer_id));
                    ui.end_row();
                });
            if !st.message.is_empty() {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::from_rgb(220, 60, 60), format!("提示：{}", st.message));
            }
        });
    }

    fn ui_source(&mut self, ui: &mut egui::Ui) {
        let running = self.engine.source.is_some();
        // ---------- 会话设置 ----------
        Self::section_frame(ui, "会话设置（开始会话后生效，修改需停止后重新开始）", |ui| {
            ui.add_enabled_ui(!running, |ui| {
                egui::Grid::new("source_settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("音质");
                    ui.horizontal(|ui| {
                        for q in AudioQuality::ALL {
                            ui.selectable_value(&mut self.quality, q, q.display_name());
                        }
                        ui.label(
                            egui::RichText::new(format!(
                                "{} · {} kbps · {}ms",
                                self.quality.display_name(),
                                self.quality.bitrate_kbps(),
                                self.quality.frame_duration_ms()
                            ))
                            .small()
                            .weak(),
                        );
                    });
                    ui.end_row();

                    ui.label("传输方式");
                    ui.horizontal(|ui| {
                        for p in TransportPolicy::ALL {
                            ui.selectable_value(&mut self.policy, p, p.display_name());
                        }
                        ui.label(egui::RichText::new("自动：优先组播，异常自动回退单播").small().weak());
                    });
                    ui.end_row();

                    ui.label("音频采集源");
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.selectable_value(
                                &mut self.capture_choice,
                                CaptureChoice::System,
                                if cfg!(windows) { "系统声音（WASAPI 回环）" } else { "系统声音（监听输入设备）" },
                            );
                            ui.selectable_value(&mut self.capture_choice, CaptureChoice::Tone, "测试音源（440/660Hz）");
                        });
                        if self.capture_choice == CaptureChoice::System {
                            #[cfg(windows)]
                            {
                                let selected = self
                                    .capture_device_index
                                    .and_then(|i| self.loopback_devices.get(i).cloned())
                                    .unwrap_or_else(|| "默认输出设备".to_string());
                                egui::ComboBox::from_id_salt("loopback_device")
                                    .selected_text(selected)
                                    .width(320.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut self.capture_device_index, None, "默认输出设备");
                                        for (i, d) in self.loopback_devices.iter().enumerate() {
                                            ui.selectable_value(&mut self.capture_device_index, Some(i), d);
                                        }
                                    });
                                ui.label(
                                    egui::RichText::new("回环采集该输出设备正在播放的声音（音乐/视频/网页声均可）")
                                        .small()
                                        .weak(),
                                );
                            }
                            #[cfg(not(windows))]
                            {
                                let selected = self
                                    .input_device
                                    .clone()
                                    .unwrap_or_else(|| "默认输入设备".to_string());
                                egui::ComboBox::from_id_salt("monitor_device")
                                    .selected_text(selected)
                                    .width(320.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut self.input_device, None, "默认输入设备");
                                        for d in &self.input_devices {
                                            ui.selectable_value(&mut self.input_device, Some(d.clone()), d);
                                        }
                                    });
                                ui.label(
                                    egui::RichText::new("Linux 请选择「Monitor of …」监听源以采集系统声音（PulseAudio/PipeWire）")
                                        .small()
                                        .weak(),
                                );
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("设备名");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.device_name)
                            .desired_width(240.0)
                            .hint_text("显示在接收端自动发现列表中的名称"),
                    );
                    ui.end_row();
                });
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("说明：桌面端发送时不接管本机播放（无法静音其他应用），接收端按延迟 D 播放；本机原声立即出声。若不想本机同时出声，请将本机音量调低或改用其他输出设备。")
                        .small()
                        .weak(),
                );
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let start = ui.add_enabled(!running, egui::Button::new("开始会话"));
                if start.clicked() {
                    self.start_source();
                }
                let stop = ui.add_enabled(running, egui::Button::new("停止会话"));
                if stop.clicked() {
                    self.engine.stop_source();
                    self.ui_error.clear();
                }
                if let Some(n) = &self.engine.notice {
                    ui.colored_label(egui::Color32::from_rgb(200, 120, 30), n);
                }
            });
            if !self.ui_error.is_empty() {
                ui.colored_label(egui::Color32::from_rgb(220, 60, 60), &self.ui_error);
            }
        });

        ui.add_space(8.0);

        // ---------- 会话指标 ----------
        Self::section_frame(ui, "会话指标", |ui| {
            let Some(source) = self.engine.source.as_ref() else {
                ui.label(egui::RichText::new("未启动：选择音质/传输方式/采集源后点击「开始会话」").weak());
                return;
            };
            let st = source.status();
            egui::Grid::new("source_metrics")
                .num_columns(4)
                .spacing([18.0, 6.0])
                .striped(true)
                .show(ui, |ui| {
                    ui.label("状态");
                    ui.colored_label(
                        egui::Color32::from_rgb(46, 160, 67),
                        format!("已启动 · 接收端 {}", st.receiver_count),
                    );
                    ui.label("本机 IP");
                    ui.label(format!("{}:{}", st.local_ip, st.audio_port));
                    ui.end_row();

                    ui.label("当前音质");
                    ui.label(st.quality.display_name());
                    ui.label("编码/码率");
                    ui.label(format!(
                        "{} · {} kbps · {}ms",
                        st.codec_name, st.bitrate_kbps, st.frame_duration_ms
                    ));
                    ui.end_row();

                    ui.label("当前延迟 D");
                    ui.label(format!("{} ms", st.delay_ms));
                    ui.label("传输方式");
                    ui.label(&st.multicast_text);
                    ui.end_row();

                    ui.label("已发送帧");
                    ui.label(format!("{}", st.sent_frames));
                    ui.label("丢帧");
                    ui.label(format!("{}", st.dropped_frames));
                    ui.end_row();

                    ui.label("采集源");
                    ui.label(&st.capture_label);
                    ui.label("设备名");
                    ui.label(&st.device_name);
                    ui.end_row();
                });
            if !st.message.is_empty() {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::from_rgb(200, 120, 30), &st.message);
            }
        });

        ui.add_space(8.0);

        // ---------- 接收端列表 ----------
        Self::section_frame(ui, "接收端列表", |ui| {
            let Some(source) = self.engine.source.as_ref() else {
                ui.label(egui::RichText::new("未启动").weak());
                return;
            };
            let st = source.status();
            if st.peers.is_empty() {
                ui.label(egui::RichText::new("暂无接收端：在 Android 接收端中自动发现本机，或手动输入上方「本机 IP」").weak());
                return;
            }
            egui::Grid::new("peer_list")
                .num_columns(7)
                .spacing([12.0, 6.0])
                .striped(true)
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("#").strong());
                    ui.label(egui::RichText::new("地址").strong());
                    ui.label(egui::RichText::new("RTT").strong());
                    ui.label(egui::RichText::new("丢帧").strong());
                    ui.label(egui::RichText::new("迟到").strong());
                    ui.label(egui::RichText::new("缓冲").strong());
                    ui.label(egui::RichText::new("组播状态").strong());
                    ui.end_row();
                    for p in &st.peers {
                        ui.label(format!("#{}", p.peer_id));
                        ui.label(p.address.to_string());
                        ui.label(format!("{} ms", p.rtt_ms));
                        ui.label(format!("{}", p.loss_frames));
                        ui.label(format!("{}", p.late_frames));
                        ui.label(format!("{} 帧", p.buffered_frames));
                        ui.label(format!(
                            "{}（{} 帧/窗口）",
                            if p.mcast_confirmed { "组播已确认" } else { "组播未确认" },
                            p.multicast_rx_frames
                        ));
                        ui.end_row();
                    }
                });
        });
    }
}

/// 从系统路径加载中文字体（Windows 微软雅黑/黑体/宋体；Linux Noto CJK/文泉驿等）。
fn install_cjk_fonts(ctx: &egui::Context) {
    let candidates = [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyh.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        "/usr/share/fonts/truetype/arphic/uming.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

/// 启动图形界面。
pub fn run_gui() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 800.0])
            .with_min_inner_size([880.0, 640.0])
            .with_title("音频同步 · 桌面端"),
        ..Default::default()
    };
    eframe::run_native(
        "音频同步 · 桌面端",
        options,
        Box::new(|cc| Ok(Box::new(AudioSyncApp::new(cc)))),
    )
}

/// 供外部展示的采集描述包装（保持与引擎一致的文案）。
pub fn capture_label(cfg: &CaptureConfig) -> String {
    describe_capture(cfg)
}
