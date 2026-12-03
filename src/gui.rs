use cpui::{App, Options, Ui};
use std::sync::Arc;

use crate::events::{EventStatus, MonitorBus};

pub struct MonitorApp {
    bus: Arc<MonitorBus>,
    waker_set: bool,
    selected_id: Option<u64>,
    show_oauth: bool,
}

impl MonitorApp {
    pub fn new(bus: Arc<MonitorBus>) -> Self {
        Self {
            bus,
            waker_set: false,
            selected_id: None,
            show_oauth: false,
        }
    }
}

impl App for MonitorApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if !self.waker_set {
            self.bus.set_waker(ui.waker());
            self.waker_set = true;
        }

        let (summary, events, total, blocked, errors) = self.bus.snapshot();

        ui.column().w_fill().h_fill().p(16).gap(12).children(|ui| {
            // Header bar
            ui.row().w_fill().gap(10).children(|ui| {
                ui.heading("Local Gemini MCP × QAQHarness");
                ui.badge(format_args!("工具 {} 个", summary.tool_count));
                ui.badge(format_args!("调用 {total}"));
                if blocked > 0 {
                    ui.badge(format_args!("拦截 {blocked}"));
                }
                if errors > 0 {
                    ui.badge(format_args!("错误 {errors}"));
                }
                if ui.button(if self.show_oauth { "隐藏 OAuth" } else { "显示 OAuth" }).clicked() {
                    self.show_oauth = !self.show_oauth;
                }
                if ui.button("清空日志").clicked() {
                    self.bus.clear();
                    self.selected_id = None;
                }
            });

            // Connection & workspace summary
            ui.card().w_fill().p(12).gap(4).children(|ui| {
                ui.text(format_args!("MCP 地址: {}", summary.endpoint_url));
                ui.text(format_args!("工作区:   {}", summary.workspace_root)).muted();
                if self.show_oauth {
                    ui.text(format_args!(
                        "Client ID: {}  |  Approval Password: {}",
                        summary.client_id, summary.approval_password
                    ))
                    .muted();
                }
            });

            ui.separator();

            // Main split: left event list, right detail inspector
            ui.row().w_fill().h_fill().gap(12).children(|ui| {
                // Left column: live feed
                ui.scroll().w_fill().h_fill().children(|ui| {
                    ui.column().w_fill().gap(6).children(|ui| {
                        if events.is_empty() {
                            ui.text("等待 Gemini App 连接并调用工具...").muted();
                        }
                        for ev in &events {
                            let tag = match ev.status {
                                EventStatus::Ok => "[OK]",
                                EventStatus::Running => "[RUN]",
                                EventStatus::Blocked => "[BLOCK]",
                                EventStatus::Error => "[ERR]",
                                EventStatus::Info => "[INFO]",
                            };
                            let label = format!(
                                "{} {} | {} — {}",
                                ev.timestamp, tag, ev.title, ev.summary
                            );
                            let selected = self.selected_id == Some(ev.id);
                            let btn = ui.button(label).w_fill();
                            let btn = if selected { btn.primary() } else { btn };
                            if btn.clicked() {
                                self.selected_id = Some(ev.id);
                            }
                        }
                    });
                });

                // Right column: selected event detail
                ui.card().w_fill().h_fill().p(12).gap(8).children(|ui| {
                    let chosen = self
                        .selected_id
                        .and_then(|id| events.iter().find(|e| e.id == id))
                        .or_else(|| events.first());
                    match chosen {
                        Some(ev) => {
                            ui.heading(format_args!("{} ({})", ev.title, ev.status.label()));
                            ui.text(format_args!("时间: {}  |  来源: {}", ev.timestamp, ev.source))
                                .muted();
                            ui.separator();
                            ui.scroll().w_fill().h_fill().children(|ui| {
                                ui.text(&ev.detail);
                            });
                        }
                        None => {
                            ui.text("点击左侧任意事件查看完整参数与输出").muted();
                        }
                    }
                });
            });
        });
    }
}

pub fn run_monitor_gui(bus: Arc<MonitorBus>) -> Result<(), cpui::Error> {
    let options = Options::new("Local Gemini MCP Monitor (CPUI)");
    cpui::run(options, MonitorApp::new(bus))
}
