//! Settings → Mail gateway: configure the local-only SMTP + read-only IMAP
//! gateway (enable, ports, generated credentials) that lets a normal mail client
//! reach the signed-in mailbox over loopback without the token leaving the app.

use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::rows::{ROW_INSET, caption, control_row, toggle_row};
use crate::agent_api::{self, ServerStatus};
use crate::app_state::AppState;
use crate::i18n::{tr, tr_with};
use crate::theme;

const COPIED_SHOWN: Duration = Duration::from_millis(1500);
const PORT_WIDTH: f32 = 72.;
const FIELD_HEIGHT: f32 = 28.;
const FIELD_LABEL_WIDTH: f32 = 60.;
const SMALL_BUTTON_HEIGHT: f32 = 28.;
const TOKEN_TAIL: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Copied {
    Username,
    Password,
}

pub struct MailGatewayView {
    _app: Entity<AppState>,
    port_input: Entity<InputState>,
    port_invalid: bool,
    imap_port_input: Entity<InputState>,
    imap_port_invalid: bool,
    copied: Option<Copied>,
    _subscriptions: Vec<Subscription>,
}

impl MailGatewayView {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = agent_api::gateway_config(cx);
        let port_input = cx.new(|cx| InputState::new(window, cx));
        port_input.update(cx, |input, cx| {
            input.set_value(config.port.to_string(), window, cx)
        });
        let imap_port_input = cx.new(|cx| InputState::new(window, cx));
        imap_port_input.update(cx, |input, cx| {
            input.set_value(config.imap_port.to_string(), window, cx)
        });
        let mut subscriptions = vec![
            cx.subscribe_in(&port_input, window, Self::on_port_event),
            cx.subscribe_in(&imap_port_input, window, Self::on_imap_port_event),
        ];
        if let Some(api) = agent_api::handle(cx) {
            subscriptions.push(cx.observe(&api, |_, _, cx| cx.notify()));
        }
        MailGatewayView {
            _app: app,
            port_input,
            port_invalid: false,
            imap_port_input,
            imap_port_invalid: false,
            copied: None,
            _subscriptions: subscriptions,
        }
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
        let current = agent_api::gateway_config(cx).port;
        let typed = parse_port(input.read(cx).value());
        self.port_invalid = typed.is_none();
        if let Some(port) = typed
            && port != current
        {
            agent_api::update_gateway_config(cx, |config| config.port = port);
        }
        cx.notify();
    }

    fn on_imap_port_event(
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
        let typed = parse_port(input.read(cx).value());
        self.imap_port_invalid = typed.is_none();
        if let Some(port) = typed
            && port != current
        {
            agent_api::update_gateway_config(cx, |config| config.imap_port = port);
        }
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
}

impl Render for MailGatewayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .child(Input::new(&self.port_input)),
            ))
            .when(self.port_invalid, |column| column.child(invalid_note()))
            .child(control_row(
                tr("settings.mail_gateway.imap_port"),
                tr("settings.mail_gateway.port_detail"),
                div()
                    .w(px(PORT_WIDTH))
                    .flex_none()
                    .child(Input::new(&self.imap_port_input)),
            ))
            .when(self.imap_port_invalid, |column| {
                column.child(invalid_note())
            })
            .child(self.field_row(
                tr("settings.mail_gateway.username"),
                username.clone(),
                vec![self.copy_button("mail-gw-user-copy", Copied::Username, username, cx)],
                cx,
            ))
            .child(self.field_row(
                tr("settings.mail_gateway.password"),
                masked_token(&password),
                vec![
                    self.copy_button("mail-gw-password-copy", Copied::Password, password, cx),
                    regenerate,
                ],
                cx,
            ))
            .child(caption(tr("settings.mail_gateway.hint")))
    }
}

fn parse_port(value: impl AsRef<str>) -> Option<u16> {
    value
        .as_ref()
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
}

fn invalid_note() -> Div {
    div()
        .px(px(ROW_INSET))
        .pb(px(4.))
        .text_size(px(12.))
        .text_color(theme::red_soft())
        .child(tr("settings.mcp.port_invalid"))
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

fn small_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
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
        .cursor_pointer()
        .text_color(theme::text())
        .hover(|button| button.bg(theme::popup_hover()))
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
