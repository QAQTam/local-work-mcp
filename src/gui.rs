use cpui::{
    App, Appearance, BaseColor, Bitmap, Color, CursorIcon, FileDialog, FontSet, FontSpec, IconName,
    Locale, Options, Theme, Ui,
};
use std::sync::Arc;

use crate::config::{CodeMode, CodeModeState, WorkspaceState};
use crate::events::{EventStatus, MonitorBus, MonitorEvent, ServerSummary, ToolDescriptor};

const LOGO_PNG: &[u8] = include_bytes!("../assets/app-64.png");
const FONT_UI_REGULAR: &[u8] = include_bytes!("../assets/fonts/GoogleSans-Regular.ttf");
const FONT_UI_MEDIUM: &[u8] = include_bytes!("../assets/fonts/GoogleSans-Medium.ttf");
const FONT_UI_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/GoogleSans-SemiBold.ttf");
const FONT_UI_BOLD: &[u8] = include_bytes!("../assets/fonts/GoogleSans-Bold.ttf");
const FONT_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/GoogleSansCode-Regular.ttf");
const FONT_MONO_BOLD: &[u8] = include_bytes!("../assets/fonts/GoogleSansCode-Bold.ttf");

const COPIED_FEEDBACK_SECS: f32 = 1.6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Monitor,
    Tools,
    Connect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusFilter {
    ToolsOnly,
    All,
    Ok,
    Running,
    Blocked,
    Error,
    SystemOnly,
}

impl StatusFilter {
    fn matches(self, ev: &MonitorEvent) -> bool {
        match self {
            Self::ToolsOnly => ev.source == "qaqh-tools",
            Self::All => true,
            Self::Ok => ev.status == EventStatus::Ok,
            Self::Running => ev.status == EventStatus::Running,
            Self::Blocked => ev.status == EventStatus::Blocked,
            Self::Error => ev.status == EventStatus::Error,
            Self::SystemOnly => ev.source != "qaqh-tools",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopySlot {
    Endpoint,
    ClientId,
    ClientSecret,
    ApprovalPassword,
    Workspace,
    AllCredentials,
    EventDetail,
    EventArgs,
    EventOutput,
    ToolSchema(usize),
}

pub struct MonitorApp {
    bus: Arc<MonitorBus>,
    workspace: WorkspaceState,
    code_mode: CodeModeState,
    waker_set: bool,
    logo: Option<Bitmap>,
    appearance: Appearance,
    active_tab: ActiveTab,
    show_secrets: bool,
    selected_id: Option<u64>,
    status_filter: StatusFilter,
    event_query: String,
    tool_query: String,
    split_width: f32,
    last_copied: Option<(CopySlot, f32)>,
    preview_cache: Option<(u64, Bitmap)>,
}

impl MonitorApp {
    pub fn new(
        bus: Arc<MonitorBus>,
        workspace: WorkspaceState,
        code_mode: CodeModeState,
        logo: Option<Bitmap>,
    ) -> Self {
        Self {
            bus,
            workspace,
            code_mode,
            waker_set: false,
            logo,
            appearance: Appearance::System,
            active_tab: ActiveTab::Monitor,
            show_secrets: true,
            selected_id: None,
            status_filter: StatusFilter::ToolsOnly,
            event_query: String::new(),
            tool_query: String::new(),
            split_width: 430.0,
            last_copied: None,
            preview_cache: None,
        }
    }

    fn switch_code_mode(&self, ui: &mut Ui<'_>, next: CodeMode) {
        if self.code_mode.get() == next {
            return;
        }
        match self.code_mode.set(next) {
            Ok(_) => {
                self.bus.trigger_summary_refresh();
                self.bus.push(
                    "server",
                    "已切换工具模式",
                    EventStatus::Info,
                    next.label(),
                    format!("Code Mode switched dynamically to: {}", next.label()),
                );
                ui.toast(format!(
                    "已切换为 {}（客户端下次 tools/list 生效）",
                    next.label()
                ))
                .icon(IconName::Code);
            }
            Err(err) => {
                self.bus.trigger_summary_refresh();
                ui.toast(err).icon(IconName::Warning);
            }
        }
    }

    fn render_code_mode_pills(&self, ui: &mut Ui<'_>) {
        let current = self.code_mode.get();
        let t = ui.theme();
        ui.row()
            .gap(4)
            .px(4)
            .py(3)
            .bg(t.muted)
            .rounded_md()
            .children(|ui| {
                for (mode, label, tip) in [
                    (
                        CodeMode::Hybrid,
                        "混合",
                        "Hybrid：常规核心工具 + run_code 并存（默认）",
                    ),
                    (
                        CodeMode::Only,
                        "仅 PTC",
                        "Code Mode Only：顶层仅暴露 get_workspace + run_code",
                    ),
                    (
                        CodeMode::Off,
                        "关闭",
                        "Off：仅常规核心工具，不暴露 run_code",
                    ),
                ] {
                    let active = current == mode;
                    if ui
                        .button(label)
                        .variant(if active {
                            cpui::ButtonVariant::Primary
                        } else {
                            cpui::ButtonVariant::Ghost
                        })
                        .small()
                        .tooltip(tip)
                        .clicked()
                    {
                        self.switch_code_mode(ui, mode);
                    }
                }
            });
    }

    fn open_workspace_picker(&self, ui: &mut Ui<'_>) {
        ui.show_file_dialog(
            "workspace",
            FileDialog::open_folder()
                .title("选择工作区文件夹")
                .directory(self.workspace.get()),
        );
    }

    fn is_just_copied(&self, ui: &Ui<'_>, slot: CopySlot) -> bool {
        let now = ui.elapsed().as_secs_f32();
        matches!(self.last_copied, Some((s, at)) if s == slot && (now - at) < COPIED_FEEDBACK_SECS)
    }

    fn trigger_copy(&mut self, ui: &mut Ui<'_>, slot: CopySlot, text: &str, toast_label: &str) {
        ui.copy_text(text);
        self.last_copied = Some((slot, ui.elapsed().as_secs_f32()));
        ui.toast(format!("已复制{toast_label}"))
            .icon(IconName::ClipboardCheck)
            .success();
    }

    fn render_header(
        &mut self,
        ui: &mut Ui<'_>,
        summary: &ServerSummary,
        events: &[Arc<MonitorEvent>],
        blocked: u64,
        errors: u64,
    ) {
        let t = ui.theme();
        ui.row()
            .w_fill()
            .px(14)
            .py(8)
            .gap(10)
            .bg(t.surface)
            .border(1, t.border)
            .rounded_lg()
            .children(|ui| {
                if let Some(logo) = &self.logo {
                    ui.image(logo).size(22, 22).alt("Local Work");
                } else {
                    ui.icon(IconName::Sparkle).size(18);
                }

                ui.text("Local Work").font_semibold().text_size(15);

                if summary.has_tls || summary.endpoint_url.starts_with("https://") {
                    ui.badge("HTTPS").success().icon(IconName::ShieldCheck);
                } else {
                    ui.badge("HTTP").warning().icon(IconName::Globe);
                }

                ui.tabs(
                    &mut self.active_tab,
                    &[
                        (ActiveTab::Monitor, "实时监控"),
                        (ActiveTab::Tools, "工具目录"),
                        (ActiveTab::Connect, "连接配置"),
                    ],
                );

                ui.spacer();

                if blocked > 0 {
                    ui.badge(format_args!("{blocked} 拦截"))
                        .warning()
                        .icon(IconName::Ban);
                }
                if errors > 0 {
                    ui.badge(format_args!("{errors} 错误"))
                        .danger()
                        .icon(IconName::Error);
                }

                let ws_label = summary
                    .workspace_root
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&summary.workspace_root);
                if ui
                    .button(format!("工作区: {ws_label}"))
                    .icon(IconName::FolderOpen)
                    .outline()
                    .small()
                    .tooltip(format!("当前工作区: {}（点击切换）", summary.workspace_root))
                    .clicked()
                {
                    self.open_workspace_picker(ui);
                }

                let cur_mode = self.code_mode.get();
                let (cm_label, cm_variant, cm_next, cm_tip) = match cur_mode {
                    CodeMode::Only => (
                        "PTC Only",
                        cpui::ButtonVariant::Primary,
                        CodeMode::Hybrid,
                        "Code Mode Only 已开启（仅暴露 get_workspace + run_code；点击切回混合模式）",
                    ),
                    CodeMode::Hybrid => (
                        "PTC 混合",
                        cpui::ButtonVariant::Outline,
                        CodeMode::Only,
                        "当前为混合模式（核心工具 + run_code）；点击一键切换为 Code Mode Only",
                    ),
                    CodeMode::Off => (
                        "PTC 已关",
                        cpui::ButtonVariant::Ghost,
                        CodeMode::Only,
                        "Code Mode 当前关闭；点击切换为 Code Mode Only",
                    ),
                };
                if ui
                    .button(cm_label)
                    .icon(IconName::Code)
                    .variant(cm_variant)
                    .small()
                    .tooltip(cm_tip)
                    .clicked()
                {
                    self.switch_code_mode(ui, cm_next);
                }

                let (theme_icon, theme_tip, next_appearance) = match self.appearance {
                    Appearance::System => (
                        IconName::Monitor,
                        "外观：跟随系统（点击切换为亮色）",
                        Appearance::Light,
                    ),
                    Appearance::Light => (
                        IconName::Sun,
                        "外观：暖纸亮色（点击切换为暗色）",
                        Appearance::Dark,
                    ),
                    Appearance::Dark => (
                        IconName::Moon,
                        "外观：深石墨暗色（点击跟随系统）",
                        Appearance::System,
                    ),
                };
                if ui
                    .button("切换主题")
                    .icon(theme_icon)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip(theme_tip)
                    .clicked()
                {
                    self.appearance = next_appearance;
                    ui.set_appearance(next_appearance);
                }

                if ui
                    .button("清空")
                    .icon(IconName::Trash)
                    .ghost()
                    .small()
                    .disabled(events.is_empty())
                    .tooltip("清空事件日志")
                    .clicked()
                {
                    self.bus.clear();
                    self.selected_id = None;
                    self.preview_cache = None;
                    ui.toast("已清空监控日志");
                }
            });
    }

    fn render_connect_tab(
        &mut self,
        ui: &mut Ui<'_>,
        summary: &ServerSummary,
        total: u64,
        blocked: u64,
        errors: u64,
    ) {
        let t = ui.theme();
        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.card().w_fill().p(16).gap(12).children(|ui| {
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.icon(IconName::Link).size(16).text_color(t.foreground);
                        ui.text("连接到 MCP 客户端").font_semibold().text_size(15);
                        ui.text("· 支持 Streamable HTTP + OAuth 2.1 的客户端（Gemini、Claude 等）")
                            .text_sm()
                            .muted()
                            .truncate()
                            .w_fill();

                        let eye_icon = if self.show_secrets {
                            IconName::EyeOff
                        } else {
                            IconName::Eye
                        };
                        let eye_label = if self.show_secrets {
                            "隐藏密钥"
                        } else {
                            "显示密钥"
                        };
                        if ui.button(eye_label).icon(eye_icon).ghost().small().clicked() {
                            self.show_secrets = !self.show_secrets;
                        }

                        let all_copied = self.is_just_copied(ui, CopySlot::AllCredentials);
                        if ui
                            .button(if all_copied { "已复制全部" } else { "复制全部" })
                            .icon(if all_copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .outline()
                            .small()
                            .clicked()
                        {
                            let bundle = format!(
                                "MCP 服务器网址: {}\nOAuth 客户端 ID: {}\nOAuth 客户端密钥: {}\n本地授权密码: {}\n工作区: {}",
                                summary.endpoint_url,
                                summary.client_id,
                                summary.client_secret,
                                summary.approval_password,
                                summary.workspace_root
                            );
                            self.trigger_copy(ui, CopySlot::AllCredentials, &bundle, "全部连接参数");
                        }
                    });

                    if !summary.endpoint_url.starts_with("https://") {
                        ui.alert(
                            "远程 MCP 客户端通常要求服务器网址以 https:// 开头。可使用 cloudflared tunnel 或在 .mcp-config.json 中配置 tlsCertPath / tlsKeyPath。",
                        )
                        .title("当前为本地 HTTP 监听")
                        .warning();
                    }

                    ui.grid_cols(2).gap(10).children(|ui| {
                        self.credential_tile(
                            ui,
                            CopySlot::Endpoint,
                            IconName::Globe,
                            "MCP 服务器网址",
                            "必填 · 网址输入框",
                            &summary.endpoint_url,
                            false,
                            "MCP 服务器网址",
                        );
                        self.credential_tile(
                            ui,
                            CopySlot::ApprovalPassword,
                            IconName::LockKeyhole,
                            "本地授权密码 (Approval Password)",
                            "浏览器授权确认页输入",
                            &summary.approval_password,
                            !self.show_secrets,
                            "本地授权密码",
                        );
                        self.credential_tile(
                            ui,
                            CopySlot::ClientId,
                            IconName::Key,
                            "OAuth 客户端 ID",
                            "其他设置 · 客户端 ID",
                            &summary.client_id,
                            false,
                            "OAuth 客户端 ID",
                        );
                        self.credential_tile(
                            ui,
                            CopySlot::ClientSecret,
                            IconName::Shield,
                            "OAuth 客户端密钥",
                            "其他设置 · 客户端密钥",
                            &summary.client_secret,
                            !self.show_secrets,
                            "OAuth 客户端密钥",
                        );
                    });
                });

                ui.card().w_fill().p(16).gap(10).children(|ui| {
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.icon(IconName::Server).size(16).text_color(t.foreground);
                        ui.text("运行环境与调试统计").font_semibold().text_size(15);
                        ui.spacer();
                        ui.badge(format_args!("{} 工具", summary.tool_count))
                            .icon(IconName::Wrench);
                        ui.badge(format_args!("{total} 调用"))
                            .primary()
                            .icon(IconName::Zap);
                        if blocked > 0 {
                            ui.badge(format_args!("{blocked} 拦截"))
                                .warning()
                                .icon(IconName::Ban);
                        }
                        if errors > 0 {
                            ui.badge(format_args!("{errors} 错误"))
                                .danger()
                                .icon(IconName::Error);
                        }
                    });

                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(8)
                        .bg_muted()
                        .rounded_md()
                        .children(|ui| {
                            ui.icon(IconName::FolderOpen)
                                .size(15)
                                .text_color(t.muted_foreground);
                            ui.text("工作区根目录").text_sm().muted();
                            ui.text(&summary.workspace_root)
                                .mono()
                                .text_sm()
                                .selectable()
                                .truncate()
                                .w_fill();
                            if ui
                                .button("选择工作区")
                                .icon(IconName::FolderOpen)
                                .outline()
                                .small()
                                .clicked()
                            {
                                self.open_workspace_picker(ui);
                            }
                            let ws_copied = self.is_just_copied(ui, CopySlot::Workspace);
                            if ui
                                .button(if ws_copied { "已复制" } else { "复制路径" })
                                .icon(if ws_copied {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .ghost()
                                .small()
                                .clicked()
                            {
                                self.trigger_copy(
                                    ui,
                                    CopySlot::Workspace,
                                    &summary.workspace_root,
                                    "工作区路径",
                                );
                            }
                        });

                    ui.flow().w_fill().gap(12).children(|ui| {
                        let pty_label = if summary.default_pty { "开启" } else { "关闭" };
                        let shell_name = if summary.default_shell.is_empty() {
                            "bash"
                        } else {
                            summary.default_shell.as_str()
                        };
                        ui.text(format_args!("默认 Shell: {shell_name}"))
                            .mono()
                            .text_sm()
                            .muted();
                        ui.text(format_args!("默认 PTY: {pty_label}"))
                            .mono()
                            .text_sm()
                            .muted();
                        ui.row().gap(6).children(|ui| {
                            ui.text("Code Mode:").mono().text_sm().muted();
                            self.render_code_mode_pills(ui);
                        });
                        if !summary.listen_url.is_empty() {
                            ui.text(format_args!("本地监听: {}", summary.listen_url))
                                .mono()
                                .text_sm()
                                .muted()
                                .selectable();
                        }
                    });
                });
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn credential_tile(
        &mut self,
        ui: &mut Ui<'_>,
        slot: CopySlot,
        icon: IconName,
        label: &str,
        hint: &str,
        value: &str,
        masked: bool,
        toast_name: &str,
    ) {
        let t = ui.theme();
        let copied = self.is_just_copied(ui, slot);
        ui.column()
            .w_fill()
            .px(12)
            .py(9)
            .gap(6)
            .bg(t.muted)
            .border(1, if copied { t.success } else { t.border })
            .rounded_md()
            .children(|ui| {
                ui.row().w_fill().gap(6).children(|ui| {
                    ui.icon(icon).size(14).text_color(t.muted_foreground);
                    ui.text(label).text_sm().font_medium();
                    ui.text(hint).text_sm().muted().truncate().w_fill();
                    if ui
                        .button(if copied { "已复制" } else { "复制" })
                        .icon(if copied {
                            IconName::Check
                        } else {
                            IconName::Copy
                        })
                        .variant(if copied {
                            cpui::ButtonVariant::Primary
                        } else {
                            cpui::ButtonVariant::Outline
                        })
                        .small()
                        .clicked()
                    {
                        self.trigger_copy(ui, slot, value, toast_name);
                    }
                });

                let display_val = if masked {
                    "••••••••••••••••••••••••".to_string()
                } else if value.is_empty() {
                    "(未生成)".to_string()
                } else {
                    value.to_string()
                };
                ui.row()
                    .w_fill()
                    .px(8)
                    .py(5)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded_sm()
                    .children(|ui| {
                        ui.text(display_val)
                            .mono()
                            .text_sm()
                            .selectable()
                            .truncate()
                            .w_fill();
                    });
            });
    }

    fn render_monitor_tab(&mut self, ui: &mut Ui<'_>, events: &[Arc<MonitorEvent>]) {
        let t = ui.theme();
        let query_lower = self.event_query.trim().to_lowercase();
        let filtered: Vec<&MonitorEvent> = events
            .iter()
            .map(|ev| &**ev)
            .filter(|ev| self.status_filter.matches(ev))
            .filter(|ev| {
                if query_lower.is_empty() {
                    return true;
                }
                ev.title.to_lowercase().contains(&query_lower)
                    || ev.summary.to_lowercase().contains(&query_lower)
                    || ev.source.to_lowercase().contains(&query_lower)
                    || ev
                        .brief
                        .as_deref()
                        .is_some_and(|b| b.to_lowercase().contains(&query_lower))
                    || ev
                        .tool_name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&query_lower))
            })
            .collect();

        let count_tools = events.iter().filter(|e| e.source == "qaqh-tools").count();
        let count_sys = events.iter().filter(|e| e.source != "qaqh-tools").count();
        let count_ok = events.iter().filter(|e| e.status == EventStatus::Ok).count();
        let count_run = events
            .iter()
            .filter(|e| e.status == EventStatus::Running)
            .count();
        let count_blk = events
            .iter()
            .filter(|e| e.status == EventStatus::Blocked)
            .count();
        let count_err = events
            .iter()
            .filter(|e| e.status == EventStatus::Error)
            .count();

        let mut split_width = self.split_width;
        ui.resizable(&mut split_width)
            .min(300)
            .max(660)
            .first(|ui| {
                ui.column()
                    .fill()
                    .p(10)
                    .gap(8)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded_lg()
                    .children(|ui| {
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text_input(&mut self.event_query)
                                .placeholder("搜索操作、简述或文件路径...")
                                .icon(IconName::Search)
                                .clearable()
                                .small()
                                .w_fill();
                        });

                        ui.flow().w_fill().gap(4).children(|ui| {
                            self.filter_pill(ui, StatusFilter::ToolsOnly, "工具调用", count_tools);
                            self.filter_pill(ui, StatusFilter::All, "全部", events.len());
                            if count_run > 0 {
                                self.filter_pill(ui, StatusFilter::Running, "运行中", count_run);
                            }
                            self.filter_pill(ui, StatusFilter::Ok, "成功", count_ok);
                            if count_blk > 0 {
                                self.filter_pill(ui, StatusFilter::Blocked, "拦截", count_blk);
                            }
                            if count_err > 0 {
                                self.filter_pill(ui, StatusFilter::Error, "错误", count_err);
                            }
                            if count_sys > 0 {
                                self.filter_pill(ui, StatusFilter::SystemOnly, "协议/系统", count_sys);
                            }
                        });

                        ui.separator();

                        ui.scroll().fill().children(|ui| {
                            ui.column().w_fill().gap(6).children(|ui| {
                                if filtered.is_empty() {
                                    if events.is_empty() {
                                        ui.empty("等待 MCP 客户端连接与调用")
                                            .icon(IconName::Sparkle)
                                            .description(
                                                "前往顶部「连接配置」标签页复制连接参数并完成 OAuth 授权后，工具调用轨迹将实时显示在此。",
                                            );
                                    } else {
                                        ui.empty("没有匹配的事件")
                                            .icon(IconName::Search)
                                            .description("可尝试切换上方筛选标签或清空搜索关键词。");
                                    }
                                    return;
                                }

                                for ev in &filtered {
                                    let selected = self.selected_id == Some(ev.id)
                                        || (self.selected_id.is_none()
                                            && filtered.first().is_some_and(|f| f.id == ev.id));
                                    ui.key(ev.id, |ui| {
                                        if self.render_event_row(ui, ev, selected) {
                                            self.selected_id = Some(ev.id);
                                        }
                                    });
                                }
                            });
                        });
                    });
            })
            .second(|ui| {
                let chosen = self
                    .selected_id
                    .and_then(|id| filtered.iter().copied().find(|e| e.id == id))
                    .or_else(|| filtered.first().copied())
                    .or_else(|| {
                        self.selected_id
                            .and_then(|id| events.iter().find(|e| e.id == id))
                            .map(|ev| &**ev)
                    });

                ui.column()
                    .fill()
                    .p(14)
                    .gap(10)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded_lg()
                    .children(|ui| match chosen.cloned() {
                        Some(ev) => self.render_event_inspector(ui, &ev),
                        None => {
                            ui.empty("暂无事件详情")
                                .icon(IconName::Code)
                                .description(
                                    "点击左侧任意卡片即可检视完整的调用参数、执行输出与图片预览。",
                                );
                        }
                    });
            });
        self.split_width = split_width;
    }

    fn filter_pill(
        &mut self,
        ui: &mut Ui<'_>,
        filter: StatusFilter,
        label: &str,
        count: usize,
    ) {
        let active = self.status_filter == filter;
        let text = if count > 0 {
            format!("{label} {count}")
        } else {
            label.to_string()
        };
        if ui
            .button(text)
            .variant(if active {
                cpui::ButtonVariant::Primary
            } else {
                cpui::ButtonVariant::Ghost
            })
            .small()
            .clicked()
        {
            self.status_filter = filter;
        }
    }

    fn render_event_row(&self, ui: &mut Ui<'_>, ev: &MonitorEvent, selected: bool) -> bool {
        let t = ui.theme();
        let (status_color, status_icon) = status_visual(ev.status, &t);
        let cat_icon = event_category_icon(ev);

        let bg = if selected { t.muted } else { t.surface };
        let border_col = if selected { t.border_strong } else { t.border };

        let row = ui
            .column()
            .w_fill()
            .px(10)
            .py(8)
            .gap(4)
            .bg(bg)
            .border(1, border_col)
            .rounded_md()
            .hover(|s| {
                s.bg(t.muted)
                    .border(1, t.border_strong)
            });

        let (_, resp) = row.children_with_response(|ui| {
            ui.row().w_fill().gap(6).children(|ui| {
                if ev.status == EventStatus::Running {
                    ui.spinner().size(13);
                } else {
                    ui.icon(status_icon).size(14).text_color(status_color);
                }
                ui.icon(cat_icon).size(14).text_color(t.muted_foreground);
                ui.text(&ev.title)
                    .text_sm()
                    .font_semibold()
                    .truncate()
                    .w_fill();
                if let Some(ms) = ev.duration_ms {
                    ui.text(format_args!("{ms}ms")).mono().text_sm().muted();
                }
                ui.text(&ev.timestamp).mono().text_sm().muted();
            });
            let subtitle = if ev.status == EventStatus::Running {
                ev.live_line
                    .as_deref()
                    .map(|l| format!("▸ {l}"))
                    .or_else(|| ev.brief.clone())
                    .unwrap_or_else(|| ev.summary.clone())
            } else {
                ev.brief
                    .clone()
                    .unwrap_or_else(|| ev.summary.clone())
            };
            ui.row().w_fill().pl(20).children(|ui| {
                ui.text(subtitle).text_sm().muted().truncate().w_fill();
            });
        });

        if resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        resp.clicked()
    }

    fn ensure_preview_bitmap(&mut self, ev: &MonitorEvent) -> Option<Bitmap> {
        let preview = ev.preview_image.as_ref()?;
        if let Some((cached_id, bmp)) = &self.preview_cache {
            if *cached_id == ev.id {
                return Some(bmp.clone());
            }
        }
        let bmp = Bitmap::from_rgba(preview.width, preview.height, Arc::clone(&preview.rgba))?;
        self.preview_cache = Some((ev.id, bmp.clone()));
        Some(bmp)
    }

    fn render_event_inspector(&mut self, ui: &mut Ui<'_>, ev: &MonitorEvent) {
        let t = ui.theme();
        let (status_color, status_icon) = status_visual(ev.status, &t);
        let cat_icon = event_category_icon(ev);

        // Inspector Header
        ui.row().w_fill().gap(8).children(|ui| {
            ui.icon(cat_icon).size(18).text_color(t.foreground);
            ui.heading(&ev.title);
            let badge = ui.badge(ev.status.zh_label()).icon(status_icon);
            match ev.status {
                EventStatus::Ok => badge.success(),
                EventStatus::Running => badge.primary(),
                EventStatus::Blocked => badge.warning(),
                EventStatus::Error => badge.danger(),
                EventStatus::Info => badge,
            };
            ui.spacer();
            let detail_copied = self.is_just_copied(ui, CopySlot::EventDetail);
            if ui
                .button(if detail_copied { "已复制" } else { "复制详情" })
                .icon(if detail_copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .outline()
                .small()
                .clicked()
            {
                self.trigger_copy(ui, CopySlot::EventDetail, &ev.detail, "事件完整详情");
            }
        });

        if let Some(brief) = &ev.brief {
            ui.row()
                .w_fill()
                .px(10)
                .py(7)
                .gap(6)
                .bg_muted()
                .border(1, t.border)
                .rounded_md()
                .children(|ui| {
                    ui.icon(IconName::Sparkle).size(14).text_color(t.muted_foreground);
                    ui.text(format_args!("简述：{brief}")).text_sm().w_fill();
                });
        }

        // Metadata chips
        ui.flow().w_fill().gap(10).children(|ui| {
            ui.row().gap(4).children(|ui| {
                ui.icon(IconName::Clock).size(13).text_color(t.muted_foreground);
                ui.text(format_args!("时间: {}", ev.timestamp)).text_sm().muted();
            });
            if let Some(tool) = &ev.tool_name {
                ui.row().gap(4).children(|ui| {
                    ui.icon(IconName::Wrench).size(13).text_color(t.muted_foreground);
                    ui.text(format_args!("工具: {tool}")).mono().text_sm().muted();
                });
            }
            if let Some(ms) = ev.duration_ms {
                ui.row().gap(4).children(|ui| {
                    ui.icon(IconName::Timer).size(13).text_color(t.muted_foreground);
                    ui.text(format_args!("耗时: {ms} ms")).mono().text_sm().muted();
                });
            }
            ui.row().gap(4).children(|ui| {
                ui.icon(status_icon).size(13).text_color(status_color);
                ui.text(ev.status.label()).mono().text_sm().text_color(status_color);
            });
        });

        ui.separator();

        let preview_bmp = self.ensure_preview_bitmap(ev);

        // Scrollable detail sections
        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().gap(12).children(|ui| {
                if let Some(bmp) = &preview_bmp {
                    ui.column()
                        .w_fill()
                        .p(10)
                        .gap(6)
                        .bg(t.muted)
                        .border(1, t.border)
                        .rounded_md()
                        .children(|ui| {
                            ui.text("图片预览").text_sm().font_semibold();
                            ui.image(bmp).alt(&ev.title);
                        });
                }

                let has_structured = ev.args_pretty.is_some()
                    || ev.output_text.is_some()
                    || ev.code_delta.is_some();

                if has_structured {
                    if let Some(out) = &ev.output_text {
                        self.render_code_section(
                            ui,
                            CopySlot::EventOutput,
                            IconName::Terminal,
                            "执行输出 (Output)",
                            out,
                            "执行输出",
                        );
                    }
                    if let Some(delta) = &ev.code_delta {
                        self.render_code_section(
                            ui,
                            CopySlot::EventDetail,
                            IconName::Code,
                            "代码变更 (CodeDelta)",
                            delta,
                            "代码变更",
                        );
                    }
                    if let Some(args) = &ev.args_pretty {
                        self.render_code_section(
                            ui,
                            CopySlot::EventArgs,
                            IconName::Braces,
                            "调用参数 (Arguments)",
                            args,
                            "调用参数",
                        );
                    }
                } else {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(6)
                        .bg(t.muted)
                        .border(1, t.border)
                        .rounded_md()
                        .children(|ui| {
                            ui.text(&ev.detail).mono().text_sm().selectable().w_fill();
                        });
                }
            });
        });
    }

    fn render_code_section(
        &mut self,
        ui: &mut Ui<'_>,
        slot: CopySlot,
        icon: IconName,
        heading: &str,
        body: &str,
        toast_name: &str,
    ) {
        let t = ui.theme();
        let copied = self.is_just_copied(ui, slot);
        ui.column()
            .w_fill()
            .border(1, t.border)
            .rounded_md()
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(6)
                    .gap(6)
                    .bg(t.muted)
                    .children(|ui| {
                        ui.icon(icon).size(14).text_color(t.muted_foreground);
                        ui.text(heading).text_sm().font_semibold().w_fill();
                        if ui
                            .button(if copied { "已复制" } else { "复制" })
                            .icon(if copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .ghost()
                            .small()
                            .clicked()
                        {
                            self.trigger_copy(ui, slot, body, toast_name);
                        }
                    });
                ui.column().w_fill().p(10).bg(t.surface).children(|ui| {
                    let text = if body.trim().is_empty() {
                        "(空)"
                    } else {
                        body
                    };
                    ui.text(text).mono().text_sm().selectable().w_fill();
                });
            });
    }

    fn render_tools_tab(&mut self, ui: &mut Ui<'_>, tools: &[ToolDescriptor]) {
        let t = ui.theme();
        let query = self.tool_query.trim().to_lowercase();
        let filtered: Vec<(usize, &ToolDescriptor)> = tools
            .iter()
            .enumerate()
            .filter(|(_, tool)| {
                if query.is_empty() {
                    return true;
                }
                tool.name.to_lowercase().contains(&query)
                    || tool.description.to_lowercase().contains(&query)
                    || tool.category.to_lowercase().contains(&query)
            })
            .collect();

        ui.column()
            .fill()
            .gap(10)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .px(14)
                    .py(10)
                    .gap(10)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded_lg()
                    .children(|ui| {
                        ui.text_input(&mut self.tool_query)
                            .placeholder("搜索 QAQHarness 工具名称、分类或描述...")
                            .icon(IconName::Search)
                            .clearable()
                            .w_fill();
                        self.render_code_mode_pills(ui);
                        ui.badge(format_args!("共 {} / {} 个工具", filtered.len(), tools.len()))
                            .icon(IconName::Layers);
                    });

                ui.scroll().fill().children(|ui| {
                    ui.column().w_fill().gap(8).children(|ui| {
                        if filtered.is_empty() {
                            ui.empty("未找到匹配的工具")
                                .icon(IconName::Wrench)
                                .description("尝试输入工具名关键字，如 read、edit、bash、grep。");
                            return;
                        }

                        for (idx, tool) in filtered {
                            ui.key(idx, |ui| {
                                let icon = tool_name_icon(&tool.name);
                                ui.column()
                                    .w_fill()
                                    .p(12)
                                    .gap(6)
                                    .bg(t.surface)
                                    .border(1, t.border)
                                    .rounded_lg()
                                    .children(|ui| {
                                        ui.row().w_fill().gap(8).children(|ui| {
                                            ui.icon(icon).size(16).text_color(t.foreground);
                                            ui.text(&tool.name).mono().font_semibold().selectable();
                                            ui.badge(&tool.category);
                                            ui.spacer();
                                            let copied =
                                                self.is_just_copied(ui, CopySlot::ToolSchema(idx));
                                            if ui
                                                .button(if copied {
                                                    "已复制 Schema"
                                                } else {
                                                    "复制 Schema"
                                                })
                                                .icon(if copied {
                                                    IconName::Check
                                                } else {
                                                    IconName::Copy
                                                })
                                                .ghost()
                                                .small()
                                                .clicked()
                                            {
                                                self.trigger_copy(
                                                    ui,
                                                    CopySlot::ToolSchema(idx),
                                                    &tool.schema_pretty,
                                                    &format!("{} Schema", tool.name),
                                                );
                                            }
                                        });
                                        if !tool.description.is_empty() {
                                            ui.text(&tool.description).text_sm().muted().w_fill();
                                        }
                                        ui.collapsible("查看参数 Schema (JSON)").children(|ui| {
                                            ui.column()
                                                .w_fill()
                                                .p(10)
                                                .bg(t.muted)
                                                .border(1, t.border)
                                                .rounded_sm()
                                                .children(|ui| {
                                                    ui.text(&tool.schema_pretty)
                                                        .mono()
                                                        .text_sm()
                                                        .selectable()
                                                        .w_fill();
                                                });
                                        });
                                    });
                            });
                        }
                    });
                });
            });
    }
}

impl App for MonitorApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if !self.waker_set {
            self.bus.set_waker(ui.waker());
            self.waker_set = true;
        }

        if let Some(chosen) = ui
            .file_dialog_result("workspace")
            .and_then(|paths| paths.first().cloned())
        {
            match self.workspace.set(chosen) {
                Ok(cleaned) => {
                    self.bus.set_workspace_root(cleaned.clone());
                    self.bus.push(
                        "server",
                        "工作区已切换",
                        EventStatus::Ok,
                        cleaned.clone(),
                        format!("Workspace Root: {cleaned}"),
                    );
                    ui.toast(format!("工作区已切换: {cleaned}"))
                        .icon(IconName::FolderOpen)
                        .success();
                }
                Err(err) => {
                    ui.toast(format!("切换工作区失败: {err}"))
                        .icon(IconName::Error);
                }
            }
        }

        if self.last_copied.is_some() {
            let now = ui.elapsed().as_secs_f32();
            if let Some((_, at)) = self.last_copied {
                if now - at >= COPIED_FEEDBACK_SECS {
                    self.last_copied = None;
                } else {
                    ui.request_repaint();
                }
            }
        }

        let (summary, events, total, blocked, errors) = self.bus.snapshot();

        ui.column().fill().p(14).gap(10).children(|ui| {
            self.render_header(ui, &summary, &events, blocked, errors);
            match self.active_tab {
                ActiveTab::Monitor => self.render_monitor_tab(ui, &events),
                ActiveTab::Tools => self.render_tools_tab(ui, &summary.tools),
                ActiveTab::Connect => self.render_connect_tab(ui, &summary, total, blocked, errors),
            }
        });
    }
}

fn status_visual(status: EventStatus, t: &Theme) -> (Color, IconName) {
    match status {
        EventStatus::Ok => (t.success, IconName::Success),
        EventStatus::Running => (t.accent, IconName::Loader),
        EventStatus::Blocked => (t.warning, IconName::Ban),
        EventStatus::Error => (t.danger, IconName::Error),
        EventStatus::Info => (t.muted_foreground, IconName::Info),
    }
}

fn event_category_icon(ev: &MonitorEvent) -> IconName {
    if let Some(tool) = &ev.tool_name {
        return tool_name_icon(tool);
    }
    match ev.source.as_str() {
        "server" => IconName::Server,
        "oauth" => IconName::ShieldCheck,
        "mcp" => IconName::Link,
        "http" => IconName::Globe,
        "exec_session" | "exec_stream" => IconName::Terminal,
        "progress" => IconName::Zap,
        _ => IconName::Wrench,
    }
}

fn tool_name_icon(name: &str) -> IconName {
    let lower = name.to_ascii_lowercase();
    if lower.contains("code") {
        IconName::Code
    } else if lower.contains("bash") || lower.contains("exec") || lower.contains("stdin") {
        IconName::Terminal
    } else if lower.contains("read") {
        IconName::FileCode
    } else if lower.contains("write") {
        IconName::FilePlus
    } else if lower.contains("edit") || lower.contains("patch") {
        IconName::Edit
    } else if lower.contains("list") || lower.contains("dir") || lower.contains("workspace") {
        IconName::FolderOpen
    } else if lower.contains("find") || lower.contains("grep") || lower.contains("glob") {
        IconName::Search
    } else if lower.contains("todo") || lower.contains("task") {
        IconName::SquareCheck
    } else if lower.contains("web") || lower.contains("fetch") {
        IconName::Globe
    } else {
        IconName::Wrench
    }
}

/// WarmPaper light theme aligned with QAQHarness DESIGN LAW v3.0.
fn warm_paper_light_theme() -> Theme {
    let base = Theme::light()
        .with_base_color(BaseColor::Stone)
        .with_accent(Color::hex(0x18181b))
        .with_radius(8.0);
    Theme {
        background: Color::hex(0xf6f5f0),
        surface: Color::hex(0xffffff),
        muted: Color::hex(0xefede7),
        muted_foreground: Color::hex(0x52525b),
        border: Color::hex(0xe5e3dc),
        border_strong: Color::hex(0xd1cfc7),
        secondary: Color::hex(0xedece7),
        secondary_foreground: Color::hex(0x18181b),
        success: Color::hex(0x15803d),
        warning: Color::hex(0xb45309),
        danger: Color::hex(0xdc2626),
        ..base
    }
}

/// Obsidian/WarmPaper dark theme aligned with QAQHarness DESIGN LAW v3.0.
fn warm_paper_dark_theme() -> Theme {
    let base = Theme::dark()
        .with_base_color(BaseColor::Zinc)
        .with_accent(Color::hex(0xf4f4f5))
        .with_radius(8.0);
    Theme {
        background: Color::hex(0x141416),
        surface: Color::hex(0x1e1d1b),
        muted: Color::hex(0x262522),
        muted_foreground: Color::hex(0xa1a1aa),
        border: Color::hex(0x2e2d29),
        border_strong: Color::hex(0x45433e),
        secondary: Color::hex(0x292723),
        secondary_foreground: Color::hex(0xf4f4f5),
        success: Color::hex(0x34d399),
        warning: Color::hex(0xf59e0b),
        danger: Color::hex(0xf87171),
        ..base
    }
}

fn bundled_fonts() -> FontSet {
    let mut fonts = FontSet::default();
    fonts.ui = vec![
        FontSpec::Bytes(FONT_UI_REGULAR),
        FontSpec::Bytes(FONT_UI_MEDIUM),
        FontSpec::Bytes(FONT_UI_SEMIBOLD),
        FontSpec::Bytes(FONT_UI_BOLD),
    ];
    fonts.mono = vec![
        FontSpec::Bytes(FONT_MONO_REGULAR),
        FontSpec::Bytes(FONT_MONO_BOLD),
    ];
    fonts.cjk_language = Some("zh-CN".to_string());
    fonts
}

pub fn run_monitor_gui(
    bus: Arc<MonitorBus>,
    workspace: WorkspaceState,
    code_mode: CodeModeState,
) -> Result<(), cpui::Error> {
    let logo = Bitmap::from_png(LOGO_PNG).ok();
    let mut options = Options::new("Local Work × QAQHarness")
        .size(1180, 780)
        .min_size(840, 560)
        .locale(Locale::zh_cn())
        .themes(warm_paper_light_theme(), warm_paper_dark_theme())
        .fonts(bundled_fonts());
    if let Some(icon) = logo.clone() {
        options = options.icon(icon);
    }
    cpui::run(options, MonitorApp::new(bus, workspace, code_mode, logo))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{Context, Offscreen};
    use std::io::Write;
    use std::path::PathBuf;

    fn sample_bus() -> Arc<MonitorBus> {
        let bus = MonitorBus::new();
        bus.set_summary(ServerSummary {
            endpoint_url: "https://qaqtam.xyz:8443/mcp".to_string(),
            listen_url: "https://0.0.0.0:8443/mcp".to_string(),
            workspace_root: r"D:\local-gemini-mcp\workspace".to_string(),
            client_id: "gemini-local-239b095d".to_string(),
            client_secret: "1c7f906e0346ac77d51205d0ded557d9e9226a0f".to_string(),
            approval_password: "5ecc9563d5a0".to_string(),
            has_tls: true,
            default_shell: "bash".to_string(),
            default_pty: false,
            code_mode: "Hybrid (工具 + run_code)".to_string(),
            tool_count: 11,
            tools: vec![ToolDescriptor {
                name: "read_file".to_string(),
                description: "Read file contents by line range".to_string(),
                category: "Read".to_string(),
                schema_pretty: "{\n  \"type\": \"object\"\n}".to_string(),
            }],
        });
        bus.push(
            "server",
            "服务已启动",
            EventStatus::Ok,
            "https://qaqtam.xyz:8443/mcp (17 个 QAQHarness 工具)",
            "Endpoint: https://qaqtam.xyz:8443/mcp\nWorkspace: D:\\local-gemini-mcp\\workspace",
        );
        bus.push(
            "oauth",
            "OAuth Token 签发成功",
            EventStatus::Ok,
            "MCP 客户端已获取 Access Token (mcp:tools)",
            "client_id: gemini-local-239b095d\ngrant_type: authorization_code",
        );
        bus.finish_tool_call(
            "sample-1",
            "read",
            "已读取 main.rs".to_string(),
            EventStatus::Ok,
            "查看服务端入口逻辑".to_string(),
            "Tool: read".to_string(),
            Some("查看服务端入口逻辑".to_string()),
            Some(14),
            Some("{\n  \"path\": \"src/main.rs\",\n  \"start_line\": 1,\n  \"end_line\": 40\n}".to_string()),
            Some("1: mod config;\n2: mod events;\n3: mod gui;\n4: mod mcp;".to_string()),
            None,
            None,
        );
        bus.begin_tool_call(
            "sample-2",
            "exec_command",
            "正在运行 cargo test",
            "运行单元测试",
            "Tool: exec_command",
            Some("运行单元测试".to_string()),
            Some("{\n  \"cmd\": \"cargo test\"\n}".to_string()),
            None,
        );
        bus.bind_exec_session("sample-2", "execs_sample");
        bus.append_exec_stream("execs_sample", "Compiling local-work v0.2.0");
        bus.finish_tool_call(
            "sample-3",
            "exec_command",
            "命令被拦截 rm -rf /".to_string(),
            EventStatus::Blocked,
            "dangerous command outside workspace".to_string(),
            "Blocked".to_string(),
            None,
            None,
            Some("{\n  \"cmd\": \"rm -rf /\"\n}".to_string()),
            Some("Blocked by QAQHarness safety policy".to_string()),
            None,
            None,
        );
        bus
    }

    fn write_ppm(path: &str, snap: &cpui::Snapshot) {
        let mut f = std::fs::File::create(path).unwrap();
        writeln!(f, "P6\n{} {}\n255", snap.width, snap.height).unwrap();
        let mut rgb = Vec::with_capacity(snap.pixels.len() * 3);
        for &px in &snap.pixels {
            rgb.push(((px >> 16) & 0xff) as u8);
            rgb.push(((px >> 8) & 0xff) as u8);
            rgb.push((px & 0xff) as u8);
        }
        f.write_all(&rgb).unwrap();
    }

    #[test]
    fn renders_light_and_dark_frames_offscreen() {
        let bus = sample_bus();
        let workspace = WorkspaceState::new(PathBuf::from(r"D:\local-gemini-mcp\workspace"), None);
        let code_mode = CodeModeState::new(CodeMode::Hybrid, None);
        let logo = Bitmap::from_png(LOGO_PNG).ok();
        let mut app = MonitorApp::new(bus, workspace, code_mode, logo);
        let fonts = bundled_fonts();

        let mut target = Offscreen::with_fonts(1180.0, 780.0, 1.0, &fonts).unwrap();
        let mut ctx = Context::new(warm_paper_light_theme());
        // Run 2 frames so layout-measured widths (tabs/resizable) settle.
        ctx.frame(&mut target, &mut app);
        let out = ctx.frame(&mut target, &mut app);
        assert!(out.drawn);

        let mut dark_target = Offscreen::with_fonts(1180.0, 780.0, 1.0, &fonts).unwrap();
        let mut dark_ctx = Context::new(warm_paper_dark_theme());
        dark_ctx.frame(&mut dark_target, &mut app);
        let dark_out = dark_ctx.frame(&mut dark_target, &mut app);
        assert!(dark_out.drawn);

        app.active_tab = ActiveTab::Tools;
        ctx.frame(&mut target, &mut app);
        let tools_out = ctx.frame(&mut target, &mut app);
        assert!(tools_out.drawn);

        app.active_tab = ActiveTab::Connect;
        ctx.frame(&mut target, &mut app);
        let connect_out = ctx.frame(&mut target, &mut app);
        assert!(connect_out.drawn);

        if let Ok(dir) = std::env::var("CPUI_PREVIEW_DIR") {
            let _ = std::fs::create_dir_all(&dir);
            write_ppm(&format!("{dir}\\preview-dark.ppm"), dark_target.snapshot());
            write_ppm(&format!("{dir}\\preview-tools.ppm"), target.snapshot());
        }
    }
}
