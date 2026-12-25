use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mcp::install::{InstallReport, InstallState, Location, Target};
use mcp::{Access, AgentPolicy};

use super::rows::{ROW_INSET, caption, control_row, stacked_field, toggle_row};
use crate::agent_api::{self, ServerStatus};
use crate::app_state::AppState;
use crate::data::is_one_on_one;
use crate::fuzzy;
use crate::i18n::{tr, tr_with};
use crate::theme;
use crate::views::switcher::{Candidate, candidate_avatar, candidates_from};
use crate::views::widgets::icon;

const COPIED_SHOWN: Duration = Duration::from_millis(1500);
const PORT_WIDTH: f32 = 72.;
const FIELD_HEIGHT: f32 = 28.;
const FIELD_LABEL_WIDTH: f32 = 60.;
const SMALL_BUTTON_HEIGHT: f32 = 28.;
const PICKER_ROW_HEIGHT: f32 = 30.;
const PICKER_MAX_ROWS: usize = 6;
const PICKER_RESULTS: usize = 40;
const TOKEN_TAIL: usize = 4;
const CHIP_MAX_WIDTH: f32 = 180.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Chats,
    Channels,
}

impl Scope {
    fn access(self, policy: &AgentPolicy) -> &Access {
        match self {
            Scope::Chats => &policy.chats,
            Scope::Channels => &policy.channels,
        }
    }

    fn access_mut(self, policy: &mut AgentPolicy) -> &mut Access {
        match self {
            Scope::Chats => &mut policy.chats,
            Scope::Channels => &mut policy.channels,
        }
    }

    fn title(self) -> String {
        tr(match self {
            Scope::Chats => "settings.mcp.chats",
            Scope::Channels => "settings.mcp.channels",
        })
    }

    fn add_label(self) -> String {
        tr(match self {
            Scope::Chats => "settings.mcp.add_chat",
            Scope::Channels => "settings.mcp.add_channel",
        })
    }

    fn contains(self, candidate: &Candidate) -> bool {
        use crate::app_state::Selection;
        matches!(
            (self, &candidate.selection),
            (Scope::Chats, Selection::Chat(_)) | (Scope::Channels, Selection::Channel(_))
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Copied {
    Url,
    Token,
    GatewayUser,
    GatewayPassword,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallAction {
    Install,
    Update,
    Remove,
}

impl InstallAction {
    fn label(self) -> String {
        tr(match self {
            InstallAction::Install => "settings.mcp.install",
            InstallAction::Update => "settings.mcp.update",
            InstallAction::Remove => "common.remove",
        })
    }

    fn busy_label(self) -> String {
        tr(match self {
            InstallAction::Install => "settings.mcp.installing",
            InstallAction::Update => "settings.mcp.updating",
            InstallAction::Remove => "settings.mcp.removing",
        })
    }
}

fn target_logo(target: Target) -> &'static str {
    match target {
        Target::ClaudeCode => "CC",
        Target::Codex => "CX",
        Target::CopilotCli => "GH",
        Target::VsCode => "VS",
        Target::Cursor => "CU",
    }
}

fn target_action(state: &InstallState) -> Option<InstallAction> {
    if state.stale {
        Some(InstallAction::Update)
    } else if !state.installed_at.is_empty() {
        Some(InstallAction::Remove)
    } else if state.available {
        Some(InstallAction::Install)
    } else {
        None
    }
}

fn locations_label(locations: &[Location]) -> String {
    let windows = locations.contains(&Location::Windows);
    let wsl = locations
        .iter()
        .any(|location| matches!(location, Location::Wsl { .. }));
    match (windows, wsl) {
        (true, true) => "Windows + WSL".to_owned(),
        (true, false) => "Windows".to_owned(),
        (false, true) => "WSL".to_owned(),
        (false, false) => tr("settings.mcp.installed"),
    }
}

fn install_detail(target: Target, state: Option<&InstallState>) -> AnyElement {
    let muted = |text: SharedString| {
        div()
            .text_size(px(12.))
            .text_color(theme::text_muted())
            .child(text)
            .into_any_element()
    };
    let Some(state) = state else {
        return muted(target.config_hint().into());
    };
    if state.stale {
        return div()
            .text_size(px(12.))
            .text_color(theme::amber())
            .child(tr("settings.mcp.out_of_date"))
            .into_any_element();
    }
    if !state.installed_at.is_empty() {
        return h_flex()
            .gap(px(6.))
            .items_center()
            .text_size(px(12.))
            .text_color(theme::green())
            .child(div().size(px(6.)).rounded_full().bg(theme::green()))
            .child(locations_label(&state.installed_at))
            .into_any_element();
    }
    if state.available {
        muted(target.config_hint().into())
    } else {
        muted(tr("settings.mcp.not_installed").into())
    }
}

fn wsl_warning() -> Div {
    note_box(
        h_flex()
            .gap(px(8.))
            .items_start()
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme::amber())
                    .child("!"),
            )
            .child(div().flex_1().child(tr("settings.mcp.wsl_warning"))),
        4.,
    )
}

pub struct McpView {
    app: Entity<AppState>,
    picker: Option<Scope>,
    port_input: Entity<InputState>,
    port_invalid: bool,
    gw_port_input: Entity<InputState>,
    gw_port_invalid: bool,
    gw_imap_port_input: Entity<InputState>,
    gw_imap_port_invalid: bool,
    origins_input: Entity<InputState>,
    origins_invalid: bool,
    search_input: Entity<InputState>,
    copied: Option<Copied>,
    install_states: Option<Vec<InstallState>>,
    install_busy: Option<(Target, InstallAction)>,
    install_errors: HashMap<Target, String>,
    wsl_unreachable: bool,
    _subscriptions: Vec<Subscription>,
}

impl McpView {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let policy = agent_api::policy(cx);
        let port = policy.port;
        let port_input = cx.new(|cx| InputState::new(window, cx));
        port_input.update(cx, |input, cx| {
            input.set_value(port.to_string(), window, cx)
        });
        let gw_port_input = cx.new(|cx| InputState::new(window, cx));
        gw_port_input.update(cx, |input, cx| {
            input.set_value(agent_api::gateway_config(cx).port.to_string(), window, cx)
        });
        let gw_imap_port_input = cx.new(|cx| InputState::new(window, cx));
        gw_imap_port_input.update(cx, |input, cx| {
            input.set_value(
                agent_api::gateway_config(cx).imap_port.to_string(),
                window,
                cx,
            )
        });
        let origins_value = policy
            .extra_origins
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let origins_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:8480"));
        origins_input.update(cx, |input, cx| input.set_value(origins_value, window, cx));
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("common.search")));
        let mut subscriptions = vec![
            cx.subscribe_in(&port_input, window, Self::on_port_event),
            cx.subscribe_in(&gw_port_input, window, Self::on_gw_port_event),
            cx.subscribe_in(&gw_imap_port_input, window, Self::on_gw_imap_port_event),
            cx.subscribe_in(&origins_input, window, Self::on_origins_event),
            cx.subscribe_in(&search_input, window, |_, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        if let Some(api) = agent_api::handle(cx) {
            subscriptions.push(cx.observe(&api, |_, _, cx| cx.notify()));
        }
        let mut view = McpView {
            app,
            picker: None,
            port_input,
            port_invalid: false,
            gw_port_input,
            gw_port_invalid: false,
            gw_imap_port_input,
            gw_imap_port_invalid: false,
            origins_input,
            origins_invalid: false,
            search_input,
            copied: None,
            install_states: None,
            install_busy: None,
            install_errors: HashMap::new(),
            wsl_unreachable: false,
            _subscriptions: subscriptions,
        };
        view.refresh_wsl(cx);
        view.refresh_installs(cx);
        view
    }

    fn on_port_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
            return;
        }
        let current = agent_api::policy(cx).port;
        let typed = input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0);
        self.port_invalid = typed.is_none();
        if let Some(port) = typed
            && port != current
        {
            agent_api::update_policy(cx, |policy| policy.port = port);
            self.refresh_installs(cx);
        }
        self.refresh_wsl(cx);
        cx.notify();
    }

    fn on_gw_port_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
            return;
        }
        let current = agent_api::gateway_config(cx).port;
        let typed = input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0);
        self.gw_port_invalid = typed.is_none();
        if let Some(port) = typed
            && port != current
        {
            agent_api::update_gateway_config(cx, |config| config.port = port);
        }
        cx.notify();
    }

    fn on_gw_imap_port_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
            return;
        }
        let current = agent_api::gateway_config(cx).imap_port;
        let typed = input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0);
        self.gw_imap_port_invalid = typed.is_none();
        if let Some(port) = typed
            && port != current
        {
            agent_api::update_gateway_config(cx, |config| config.imap_port = port);
        }
        cx.notify();
    }

    fn on_origins_event(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
            return;
        }
        let raw = input.read(cx).value().to_string();
        let mut normalized = BTreeSet::new();
        let mut valid = true;
        for token in raw
            .split([',', ';', ' ', '\t', '\n', '\r'])
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            match mcp::normalize_loopback_origin(token) {
                Some(origin) => {
                    normalized.insert(origin);
                }
                None => valid = false,
            }
        }
        self.origins_invalid = !valid;
        if valid && normalized != agent_api::policy(cx).extra_origins {
            agent_api::update_policy(cx, |policy| policy.extra_origins = normalized);
        }
        cx.notify();
    }

    fn refresh_wsl(&mut self, cx: &mut Context<Self>) {
        let port = agent_api::policy(cx).port;
        let task = cx.background_spawn(async move { mcp::install::wsl_reachable(port) });
        cx.spawn(async move |this, cx| {
            let reachable = task.await;
            this.update(cx, |this, cx| {
                this.wsl_unreachable = reachable == Some(false);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn refresh_installs(&mut self, cx: &mut Context<Self>) {
        let Some(endpoint) = agent_api::configured_endpoint(cx) else {
            return;
        };
        let demo = agent_api::is_demo(cx);
        let task = cx.background_spawn(async move {
            let homes = agent_api::agent_homes(demo);
            Target::ALL
                .map(|target| mcp::install::status(target, &endpoint, &homes))
                .to_vec()
        });
        cx.spawn(async move |this, cx| {
            let states = task.await;
            this.update(cx, |this, cx| {
                this.install_states = Some(states);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_install_action(
        &mut self,
        target: Target,
        action: InstallAction,
        cx: &mut Context<Self>,
    ) {
        let Some(endpoint) = agent_api::configured_endpoint(cx) else {
            return;
        };
        self.install_busy = Some((target, action));
        self.install_errors.remove(&target);
        let demo = agent_api::is_demo(cx);
        let task = cx.background_spawn(async move {
            let homes = agent_api::agent_homes(demo);
            match action {
                InstallAction::Remove => mcp::install::uninstall(target, &homes).map(|_| None),
                _ => mcp::install::install(target, &endpoint, &homes).map(Some),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.install_busy = None;
                match result {
                    Ok(Some(InstallReport::OpenUrl(url))) => {
                        app_base::open_link::open_url(cx, &url)
                    }
                    Ok(_) => {}
                    Err(error) => {
                        this.install_errors
                            .insert(target, agent_api::describe_install_error(&error));
                    }
                }
                this.refresh_installs(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn copy(&mut self, target: Copied, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = Some(target);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_SHOWN).await;
            this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn open_picker(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = if self.picker == Some(scope) {
            None
        } else {
            Some(scope)
        };
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        if self.picker.is_some() {
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }
}

fn small_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    inert_button(id, label)
        .cursor_pointer()
        .text_color(theme::text())
        .hover(|button| button.bg(theme::popup_hover()))
}

fn inert_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(SMALL_BUTTON_HEIGHT))
        .px(px(12.))
        .flex_none()
        .flex()
        .items_center()
        .rounded(px(7.))
        .bg(theme::surface_raised())
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(label.into())
}

fn note_box(content: impl IntoElement, margin_top: f32) -> Div {
    h_flex()
        .mx(px(ROW_INSET))
        .mt(px(margin_top))
        .mb(px(12.))
        .px(px(12.))
        .py(px(10.))
        .gap(px(8.))
        .rounded(px(8.))
        .bg(theme::surface_raised())
        .text_size(px(12.))
        .text_color(theme::text_muted())
        .child(content)
}

/// A warning line for a gateway server that failed to start, labelled by protocol.
fn gateway_warning(label: &str, status: &ServerStatus) -> Option<String> {
    match status {
        ServerStatus::PortInUse(port) => Some(format!(
            "{label}: {}",
            tr_with(
                "settings.mail_gateway.port_in_use",
                &[("port", &port.to_string())]
            )
        )),
        ServerStatus::Failed(reason) => Some(format!("{label}: {reason}")),
        _ => None,
    }
}

fn masked_token(token: &str) -> String {
    let tail: String = token
        .chars()
        .rev()
        .take(TOKEN_TAIL)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("****...{tail}")
}

fn chat_kind_label(state: &AppState, conversation_id: &str) -> Option<String> {
    let chat = state
        .sidebar
        .chats
        .iter()
        .find(|chat| chat.id == conversation_id)?;
    Some(if chat.kind.eq_ignore_ascii_case("meeting") {
        tr("settings.mcp.kind_meeting")
    } else if is_one_on_one(chat) {
        tr("common.chat")
    } else {
        tr("settings.mcp.kind_group")
    })
}

impl Render for McpView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w_full()
            .child(caption(tr("settings.caption.server")))
            .child(self.server_tab(cx))
            .child(caption(tr("settings.caption.access")))
            .child(self.access_tab(cx))
            .child(caption(tr("settings.caption.install")))
            .child(self.install_tab(cx))
    }
}

impl McpView {
    fn field_row(&self, label: String, value: String, buttons: Vec<AnyElement>, cx: &App) -> Div {
        h_flex()
            .w_full()
            .px(px(ROW_INSET))
            .py(px(6.))
            .gap(px(8.))
            .items_center()
            .child(
                div()
                    .w(px(FIELD_LABEL_WIDTH))
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(theme::text_faint())
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(FIELD_HEIGHT))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(7.))
                    .bg(theme::surface_raised())
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(12.))
                    .text_color(theme::text_soft())
                    .child(div().truncate().child(value)),
            )
            .children(buttons)
    }

    fn copy_button(
        &self,
        id: &'static str,
        target: Copied,
        text: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = if self.copied == Some(target) {
            tr("common.copied")
        } else {
            tr("common.copy")
        };
        small_button(id, label)
            .on_click(cx.listener(move |this, _, _, cx| this.copy(target, text.clone(), cx)))
            .into_any_element()
    }

    fn server_tab(&self, cx: &mut Context<Self>) -> Div {
        let policy = agent_api::policy(cx);
        let (status, token) = match agent_api::handle(cx) {
            Some(api) => {
                let api = api.read(cx);
                (api.status().clone(), api.token().to_owned())
            }
            None => (ServerStatus::Off, String::new()),
        };
        let failed = matches!(status, ServerStatus::PortInUse(_) | ServerStatus::Failed(_));
        let (detail, detail_color) = match (policy.enabled, failed) {
            (false, _) => (tr("settings.mcp.off"), theme::text_muted()),
            (true, true) => (tr("settings.mcp.could_not_start"), theme::red_soft()),
            (true, false) => (tr("settings.mcp.running"), theme::text_muted()),
        };
        let enabled = policy.enabled;
        let running = matches!(status, ServerStatus::Running(_));
        let reinstall_note =
            agent_api::handle(cx).and_then(|api| api.read(cx).reinstall_note().map(str::to_owned));
        let warning = match &status {
            ServerStatus::PortInUse(port) => Some(tr_with(
                "settings.mcp.port_in_use",
                &[("port", &port.to_string())],
            )),
            ServerStatus::Failed(reason) => Some(reason.clone()),
            _ => None,
        }
        .or(reinstall_note);
        let url = agent_api::endpoint_url(policy.port);
        let regenerate = small_button("mcp-token-new", tr("settings.mcp.new_token"))
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(api) = agent_api::handle(cx) {
                    api.update(cx, |api, cx| api.regenerate_token(cx));
                    this.refresh_installs(cx);
                }
            }))
            .into_any_element();
        v_flex()
            .w_full()
            .child(
                toggle_row(
                    "mcp-enabled",
                    tr("settings.mcp.server"),
                    detail,
                    detail_color,
                    enabled,
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    agent_api::update_policy(cx, |policy| policy.enabled = !enabled)
                })),
            )
            .children(warning.map(|text| {
                note_box(
                    h_flex()
                        .gap(px(8.))
                        .items_start()
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme::red_soft())
                                .child("!"),
                        )
                        .child(div().flex_1().child(text)),
                    4.,
                )
            }))
            .child(control_row(
                tr("settings.mcp.port"),
                tr("settings.mcp.port_detail"),
                div()
                    .w(px(PORT_WIDTH))
                    .flex_none()
                    .child(Input::new(&self.port_input)),
            ))
            .when(self.port_invalid, |tab| {
                tab.child(
                    div()
                        .px(px(ROW_INSET))
                        .pb(px(4.))
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .child(tr("settings.mcp.port_invalid")),
                )
            })
            .when(running && self.wsl_unreachable, |tab| {
                tab.child(wsl_warning())
            })
            .child(self.field_row(
                "URL".to_owned(),
                url.clone(),
                vec![self.copy_button("mcp-url-copy", Copied::Url, url, cx)],
                cx,
            ))
            .child(self.field_row(
                tr("settings.mcp.token"),
                masked_token(&token),
                vec![
                    self.copy_button("mcp-token-copy", Copied::Token, token, cx),
                    regenerate,
                ],
                cx,
            ))
            .child(stacked_field(
                "Allowed origins",
                "Extra loopback origins a browser-based client may send, e.g. http://127.0.0.1:8480. Comma-separated; the server's own origin is always allowed.",
                div().w_full().child(Input::new(&self.origins_input)),
            ))
            .when(self.origins_invalid, |tab| {
                tab.child(
                    div()
                        .px(px(ROW_INSET))
                        .pb(px(4.))
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .child("Use http(s)://127.0.0.1:PORT or localhost:PORT. Nothing was saved."),
                )
            })
            .child(self.gateway_section(cx))
    }

    fn gateway_section(&self, cx: &mut Context<Self>) -> Div {
        let config = agent_api::gateway_config(cx);
        let smtp_status = agent_api::gateway_status(cx);
        let imap_status = agent_api::gateway_imap_status(cx);
        let enabled = config.enabled;
        let failed = |status: &ServerStatus| {
            matches!(status, ServerStatus::PortInUse(_) | ServerStatus::Failed(_))
        };
        let any_failed = failed(&smtp_status) || failed(&imap_status);
        let (detail, detail_color) = match (enabled, any_failed) {
            (false, _) => (tr("settings.mail_gateway.off"), theme::text_muted()),
            (true, true) => (
                tr("settings.mail_gateway.could_not_start"),
                theme::red_soft(),
            ),
            (true, false) => (tr("settings.mail_gateway.running"), theme::text_muted()),
        };
        let warning =
            gateway_warning("SMTP", &smtp_status).or_else(|| gateway_warning("IMAP", &imap_status));
        let username = config.username.clone();
        let password = config.password.clone();
        let regenerate = small_button(
            "mail-gw-password-new",
            tr("settings.mail_gateway.new_password"),
        )
        .on_click(cx.listener(|_, _, _, cx| {
            agent_api::regenerate_gateway_password(cx);
        }))
        .into_any_element();
        v_flex()
            .w_full()
            .child(caption(tr("settings.mail_gateway.title")))
            .child(
                toggle_row(
                    "mail-gw-enabled",
                    tr("settings.mail_gateway.enable"),
                    detail,
                    detail_color,
                    enabled,
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    agent_api::update_gateway_config(cx, |config| config.enabled = !enabled)
                })),
            )
            .children(warning.map(|text| {
                note_box(
                    h_flex()
                        .gap(px(8.))
                        .items_start()
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme::red_soft())
                                .child("!"),
                        )
                        .child(div().flex_1().child(text)),
                    4.,
                )
            }))
            .child(control_row(
                tr("settings.mail_gateway.port"),
                tr("settings.mail_gateway.port_detail"),
                div()
                    .w(px(PORT_WIDTH))
                    .flex_none()
                    .child(Input::new(&self.gw_port_input)),
            ))
            .when(self.gw_port_invalid, |tab| {
                tab.child(
                    div()
                        .px(px(ROW_INSET))
                        .pb(px(4.))
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .child(tr("settings.mcp.port_invalid")),
                )
            })
            .child(control_row(
                tr("settings.mail_gateway.imap_port"),
                tr("settings.mail_gateway.port_detail"),
                div()
                    .w(px(PORT_WIDTH))
                    .flex_none()
                    .child(Input::new(&self.gw_imap_port_input)),
            ))
            .when(self.gw_imap_port_invalid, |tab| {
                tab.child(
                    div()
                        .px(px(ROW_INSET))
                        .pb(px(4.))
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .child(tr("settings.mcp.port_invalid")),
                )
            })
            .child(self.field_row(
                tr("settings.mail_gateway.username"),
                username.clone(),
                vec![self.copy_button("mail-gw-user-copy", Copied::GatewayUser, username, cx)],
                cx,
            ))
            .child(self.field_row(
                tr("settings.mail_gateway.password"),
                masked_token(&password),
                vec![
                    self.copy_button(
                        "mail-gw-password-copy",
                        Copied::GatewayPassword,
                        password,
                        cx,
                    ),
                    regenerate,
                ],
                cx,
            ))
            .child(caption(tr("settings.mail_gateway.hint")))
    }

    fn segmented(&self, scope: Scope, access: &Access, cx: &mut Context<Self>) -> Div {
        let options: [(&'static str, &'static str, bool, fn() -> Access); 3] = [
            (
                "All",
                "settings.mcp.all",
                matches!(access, Access::All),
                || Access::All,
            ),
            (
                "Selected",
                "settings.mcp.selected",
                matches!(access, Access::Selected(_)),
                || Access::Selected(BTreeSet::new()),
            ),
            (
                "None",
                "settings.mcp.none",
                matches!(access, Access::None),
                || Access::None,
            ),
        ];
        h_flex()
            .flex_none()
            .p(px(2.))
            .rounded(px(8.))
            .bg(theme::surface_raised())
            .children(options.map(|(label, label_key, active, make)| {
                div()
                    .id(SharedString::from(format!("{}-{label}", scope.title())))
                    .h(px(24.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if active {
                        theme::text()
                    } else {
                        theme::text_muted()
                    })
                    .when(active, |item| item.bg(theme::popup_hover()))
                    .child(tr(label_key))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !active {
                            this.picker = None;
                            agent_api::update_policy(cx, |policy| {
                                *scope.access_mut(policy) = make()
                            });
                        }
                    }))
            }))
    }

    fn scope_detail(scope: Scope, access: &Access) -> String {
        match (scope, access) {
            (Scope::Chats, Access::All) => tr("settings.mcp.all_chats"),
            (Scope::Channels, Access::All) => tr("settings.mcp.all_channels"),
            (Scope::Chats, Access::None) => tr("settings.mcp.no_chat"),
            (Scope::Channels, Access::None) => tr("settings.mcp.no_channel"),
            (Scope::Chats, Access::Selected(ids)) => tr_with(
                "settings.mcp.chats_selected",
                &[("count", &ids.len().to_string())],
            ),
            (Scope::Channels, Access::Selected(ids)) => tr_with(
                "settings.mcp.channels_selected",
                &[("count", &ids.len().to_string())],
            ),
        }
    }

    fn scope_block(
        &self,
        scope: Scope,
        policy: &AgentPolicy,
        titles: &HashMap<String, String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let access = scope.access(policy);
        let header = control_row(
            scope.title(),
            Self::scope_detail(scope, access),
            self.segmented(scope, access, cx),
        );
        let Access::Selected(ids) = access else {
            return v_flex().w_full().child(header);
        };
        let chips = ids.iter().map(|conversation_id| {
            let title = titles
                .get(conversation_id)
                .cloned()
                .unwrap_or_else(|| tr("common.unknown"));
            let conversation_id = conversation_id.clone();
            h_flex()
                .h(px(24.))
                .pl(px(8.))
                .gap(px(4.))
                .items_center()
                .rounded(px(6.))
                .bg(theme::surface_raised())
                .text_size(px(12.))
                .text_color(theme::text_strong())
                .child(div().max_w(px(CHIP_MAX_WIDTH)).truncate().child(title))
                .child(
                    div()
                        .id(SharedString::from(format!("remove-{conversation_id}")))
                        .w(px(16.))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .child(icon(IconName::X, 10., theme::text_faint()))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            let conversation_id = conversation_id.clone();
                            agent_api::update_policy(cx, |policy| {
                                if let Access::Selected(ids) = scope.access_mut(policy) {
                                    ids.remove(&conversation_id);
                                }
                            })
                        })),
                )
        });
        let add = div()
            .id(SharedString::from(format!("add-{}", scope.title())))
            .h(px(24.))
            .px(px(8.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .border_1()
            .border_color(theme::border_strong())
            .cursor_pointer()
            .text_size(px(12.))
            .text_color(theme::accent_text())
            .child(scope.add_label())
            .on_click(cx.listener(move |this, _, window, cx| this.open_picker(scope, window, cx)));
        v_flex()
            .w_full()
            .child(header)
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap(px(6.))
                    .px(px(ROW_INSET))
                    .pb(px(8.))
                    .children(chips)
                    .child(add),
            )
            .children(
                self.picker
                    .filter(|open| *open == scope)
                    .map(|_| self.picker_panel(scope, ids, cx)),
            )
    }

    fn picker_panel(
        &self,
        scope: Scope,
        selected: &BTreeSet<String>,
        cx: &mut Context<Self>,
    ) -> Div {
        let query = self.search_input.read(cx).value().to_string();
        let state = self.app.read(cx);
        let candidates: Vec<(String, Candidate)> = candidates_from(state)
            .into_iter()
            .filter(|(_, candidate)| scope.contains(candidate))
            .collect();
        let results = fuzzy::rank(&query, &candidates, PICKER_RESULTS);
        let rows: Vec<AnyElement> = results
            .into_iter()
            .map(|candidate| {
                let conversation_id = candidate.selection.conversation_id().to_owned();
                let added = selected.contains(&conversation_id);
                let kind = match scope {
                    Scope::Chats => chat_kind_label(state, &conversation_id)
                        .unwrap_or_else(|| tr("common.chat")),
                    Scope::Channels => candidate.subtitle.clone(),
                };
                h_flex()
                    .id(SharedString::from(format!("pick-{conversation_id}")))
                    .h(px(PICKER_ROW_HEIGHT))
                    .flex_none()
                    .px(px(6.))
                    .gap(px(8.))
                    .items_center()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(|row| row.bg(theme::popup_hover()))
                    .child(candidate_avatar(
                        &state.directory,
                        &candidate.avatar,
                        20.,
                        theme::popup(),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(theme::text())
                            .child(candidate.title.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(if added {
                                theme::accent_text()
                            } else {
                                theme::text_faint()
                            })
                            .child(if added {
                                tr("settings.mcp.added")
                            } else {
                                kind
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let conversation_id = conversation_id.clone();
                        this.picker = None;
                        agent_api::update_policy(cx, |policy| {
                            if let Access::Selected(ids) = scope.access_mut(policy) {
                                ids.insert(conversation_id);
                            }
                        });
                    }))
                    .into_any_element()
            })
            .collect();
        v_flex()
            .mx(px(ROW_INSET))
            .mb(px(8.))
            .p(px(6.))
            .gap(px(4.))
            .rounded(px(8.))
            .bg(theme::surface_raised())
            .child(
                h_flex()
                    .h(px(30.))
                    .px(px(6.))
                    .gap(px(6.))
                    .items_center()
                    .child(icon(IconName::Search, 14., theme::text_muted()))
                    .child(
                        div().flex_1().child(
                            Input::new(&self.search_input)
                                .appearance(false)
                                .bordered(false),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .id("mcp-picker-list")
                    .w_full()
                    .max_h(px(PICKER_ROW_HEIGHT * PICKER_MAX_ROWS as f32))
                    .overflow_y_scrollbar()
                    .children(rows),
            )
    }

    fn access_tab(&self, cx: &mut Context<Self>) -> Div {
        let policy = agent_api::policy(cx);
        let titles: HashMap<String, String> = candidates_from(self.app.read(cx))
            .into_iter()
            .map(|(label, candidate)| (candidate.selection.conversation_id().to_owned(), label))
            .collect();
        let toggles: [(
            &'static str,
            String,
            String,
            Hsla,
            bool,
            fn(&mut AgentPolicy),
        ); 6] = [
            (
                "mcp-write",
                tr("settings.mcp.write"),
                tr("settings.mcp.write_detail"),
                theme::text_muted(),
                policy.write,
                |policy| policy.write = !policy.write,
            ),
            (
                "mcp-review",
                tr("settings.mcp.review"),
                if policy.review {
                    tr("settings.mcp.review_on")
                } else {
                    tr("settings.mcp.review_off")
                },
                if policy.review {
                    theme::text_muted()
                } else {
                    theme::amber()
                },
                policy.review,
                |policy| policy.review = !policy.review,
            ),
            (
                "mcp-calendar",
                tr("settings.mcp.calendar"),
                tr("settings.mcp.calendar_detail"),
                theme::text_muted(),
                policy.calendar,
                |policy| policy.calendar = !policy.calendar,
            ),
            (
                "mcp-meetings",
                tr("settings.mcp.meetings"),
                if policy.review {
                    tr("settings.mcp.meetings_on")
                } else {
                    tr("settings.mcp.meetings_off")
                },
                if policy.review {
                    theme::text_muted()
                } else {
                    theme::amber()
                },
                policy.meetings,
                |policy| policy.meetings = !policy.meetings,
            ),
            (
                "mcp-transcripts",
                tr("settings.mcp.transcripts"),
                tr("settings.mcp.transcripts_detail"),
                theme::amber(),
                policy.transcripts,
                |policy| policy.transcripts = !policy.transcripts,
            ),
            (
                "mcp-mail",
                "Mail".to_owned(),
                "Read, search, file, draft and send Outlook mail. Pick below which writes need your approval"
                    .to_owned(),
                theme::amber(),
                policy.mail,
                |policy| policy.mail = !policy.mail,
            ),
        ];
        // When Mail is on, one "approve before…" checkbox per mail write tool. Each toggles
        // the tool's membership in review_tools, so the user picks which calls wait for them.
        let approval_rows: Vec<Stateful<Div>> = if policy.mail {
            mcp::REVIEWABLE_TOOLS
                .iter()
                .map(|tool| {
                    let tool = *tool;
                    let on = policy.tool_needs_review(tool);
                    let (id, title): (&'static str, &'static str) = match tool {
                        mcp::TOOL_SEND_MAIL => ("mcp-approve-send", "Approve before sending mail"),
                        mcp::TOOL_CREATE_DRAFT => {
                            ("mcp-approve-draft", "Approve before saving a draft")
                        }
                        mcp::TOOL_MOVE_MAIL => ("mcp-approve-move", "Approve before moving mail"),
                        _ => ("mcp-approve-other", "Approve before this write"),
                    };
                    let detail = if on {
                        "Each call waits for you to approve it in the app"
                    } else {
                        "Carried out right away, as you"
                    };
                    let color = if on {
                        theme::text_muted()
                    } else {
                        theme::amber()
                    };
                    toggle_row(id, title, detail, color, on).on_click(cx.listener(
                        move |_, _, _, cx| {
                            agent_api::update_policy(cx, move |policy| {
                                if policy.review_tools.contains(tool) {
                                    policy.review_tools.remove(tool);
                                } else {
                                    policy.review_tools.insert(tool.to_owned());
                                }
                            })
                        },
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        v_flex()
            .w_full()
            .child(self.scope_block(Scope::Chats, &policy, &titles, cx))
            .child(self.scope_block(Scope::Channels, &policy, &titles, cx))
            .children(toggles.map(|(id, title, detail, color, on, flip)| {
                toggle_row(id, title, detail, color, on)
                    .on_click(cx.listener(move |_, _, _, cx| agent_api::update_policy(cx, flip)))
            }))
            .children(approval_rows)
            .child(note_box(
                if policy.review {
                    tr("settings.mcp.note_review")
                } else {
                    tr("settings.mcp.note_direct")
                },
                4.,
            ))
    }

    fn install_row(&self, index: usize, target: Target, cx: &mut Context<Self>) -> Div {
        let state = self
            .install_states
            .as_ref()
            .and_then(|states| states.get(index));
        let busy = self.install_busy;
        let action = state.and_then(target_action);
        let button = match (busy, action) {
            (Some((busy_target, busy_action)), _) if busy_target == target => {
                inert_button(target.label(), busy_action.busy_label()).into_any_element()
            }
            (None, Some(action)) => small_button(target.label(), action.label())
                .on_click(
                    cx.listener(move |this, _, _, cx| this.run_install_action(target, action, cx)),
                )
                .into_any_element(),
            _ => inert_button(target.label(), InstallAction::Install.label()).into_any_element(),
        };
        v_flex()
            .w_full()
            .child(
                h_flex()
                    .w_full()
                    .px(px(ROW_INSET))
                    .py(px(8.))
                    .gap(px(12.))
                    .items_center()
                    .child(
                        div()
                            .size(px(28.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(7.))
                            .bg(theme::surface_raised())
                            .text_size(px(11.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::text_soft())
                            .child(target_logo(target)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .child(target.label()),
                            )
                            .child(install_detail(target, state)),
                    )
                    .child(button),
            )
            .children(self.install_errors.get(&target).map(|message| {
                div()
                    .px(px(ROW_INSET))
                    .pb(px(4.))
                    .pl(px(60.))
                    .text_size(px(12.))
                    .text_color(theme::red_soft())
                    .child(message.clone())
            }))
    }

    fn install_tab(&self, cx: &mut Context<Self>) -> Div {
        let rows: Vec<Div> = Target::ALL
            .into_iter()
            .enumerate()
            .map(|(index, target)| self.install_row(index, target, cx))
            .collect();
        v_flex().w_full().children(rows)
    }
}
