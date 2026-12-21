//! Messages with a picture: [`EmptyState`] for a pane with nothing in it
//! and [`Callout`] for introducing a feature.
//!
//! ```text
//! EmptyState::new("Inbox zero")
//!     .illustration(Illustration::EmptyInboxZero.element(theme.dark, window))
//!     .body("Nothing needs you right now.")
//!     .action(Button::new("compose", "Compose").key("c").action(Box::new(Compose)))
//!
//! Callout::new("Agents can read your mail, with your say-so")
//!     .illustration(img(Illustration::CalloutMcp.image(theme.dark, scale)).size(px(64.)))
//!     .body("Turn on the MCP server to let Claude Code, Codex or Roder work with RumoMail.")
//!     .action(Button::new("mcp", "Set up").action(Box::new(OpenSettings)))
//! ```
//!
//! The picture is passed in as an element (`crate::brand::Illustration`);
//! pass the variant for `theme.dark`, never tint it. Pictures are
//! decorative: the meaning is in the title and body, which is what assistive
//! technology reads.

use crate::theme::{Theme, radius, space, text};
use gpui::{
    AnyElement, App, FontWeight, IntoElement, Pixels, RenderOnce, SharedString, Window, div,
    prelude::*, px,
};
use smallvec::SmallVec;

/// A centred picture, title, one or two sentences and optional actions.
/// Fills its parent and centres itself; the parent needs a definite size.
#[derive(IntoElement)]
pub struct EmptyState {
    title: SharedString,
    body: Option<SharedString>,
    illustration: Option<AnyElement>,
    max_width: Pixels,
    actions: SmallVec<[AnyElement; 2]>,
}

impl EmptyState {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            body: None,
            illustration: None,
            max_width: px(340.),
            actions: SmallVec::new(),
        }
    }
    pub fn body(mut self, body: impl Into<SharedString>) -> Self {
        self.body = Some(body.into());
        self
    }
    /// The picture above the title, at the size the caller gave it.
    pub fn illustration(mut self, illustration: impl IntoElement) -> Self {
        self.illustration = Some(illustration.into_any_element());
        self
    }
    /// Width the text wraps at (default 340 px).
    pub fn max_width(mut self, width: Pixels) -> Self {
        self.max_width = width;
        self
    }
    /// A button under the text; call again for a second one.
    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(space::S6)
            .font_family(theme.font_ui.clone())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(space::S2)
                    .max_w(self.max_width)
                    .when_some(self.illustration, |el, illustration| {
                        el.child(div().flex_none().mb(space::S2).child(illustration))
                    })
                    .child(
                        div()
                            .text_size(text::LG)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .text_center()
                            .child(gpui::text!(self.title)),
                    )
                    .when_some(self.body, |el, body| {
                        el.child(
                            div()
                                .text_size(text::BASE)
                                .text_color(theme.text_muted)
                                .text_center()
                                .child(gpui::text!(body)),
                        )
                    })
                    .when(!self.actions.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .mt(space::S3)
                                .children(self.actions),
                        )
                    }),
            )
    }
}

/// A feature callout: a card with a small picture, a title, a sentence and
/// optional actions, laid out in a row.
#[derive(IntoElement)]
pub struct Callout {
    title: SharedString,
    body: Option<SharedString>,
    illustration: Option<AnyElement>,
    actions: SmallVec<[AnyElement; 2]>,
}

impl Callout {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            body: None,
            illustration: None,
            actions: SmallVec::new(),
        }
    }
    pub fn body(mut self, body: impl Into<SharedString>) -> Self {
        self.body = Some(body.into());
        self
    }
    /// The picture at the leading edge (64 px reads well here).
    pub fn illustration(mut self, illustration: impl IntoElement) -> Self {
        self.illustration = Some(illustration.into_any_element());
        self
    }
    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
}

impl RenderOnce for Callout {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        super::glass::card(cx)
            .flex()
            .items_center()
            .gap(space::S4)
            .p(space::S4)
            .rounded(radius::PANEL)
            .font_family(theme.font_ui.clone())
            .when_some(self.illustration, |el, illustration| {
                el.child(div().flex_none().child(illustration))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(space::S1)
                    .child(
                        div()
                            .text_size(text::BASE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(gpui::text!(self.title)),
                    )
                    .when_some(self.body, |el, body| {
                        el.child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(gpui::text!(body)),
                        )
                    }),
            )
            .when(!self.actions.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(space::S2)
                        .children(self.actions),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ThemeEnv, ThemeMode};
    use crate::ui::components::{Badge, Button, Chip, KeyHint, ListRow, ModalFrame, glass};
    use gpui::{Context, Render, TestAppContext};

    /// Every stateless component of the kit, drawn once.
    struct Gallery;

    impl Render for Gallery {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    EmptyState::new("Inbox zero")
                        .illustration(div().size(px(120.)))
                        .body("Nothing needs you right now.")
                        .action(Button::new("compose", "Compose").primary().key("c"))
                        .action(Button::new("later", "Later").danger().key("l")),
                )
                .child(
                    Callout::new("Agents can work with your mail")
                        .illustration(div().size(px(64.)))
                        .body("Turn on the MCP server.")
                        .action(Button::new("setup", "Set up")),
                )
                .child(glass::panel(cx).child(ListRow::new("row").selected(true).child("Row")))
                .child(
                    glass::card(cx)
                        .child(Badge::count(3))
                        .child(Chip::new("Work")),
                )
                .child(glass::well(cx).child(KeyHint::keys("cmd-k")))
                .child(glass::hairline(cx))
                .child(
                    ModalFrame::new()
                        .title("Sheet")
                        .footer(Button::new("ok", "OK")),
                )
        }
    }

    /// The kit draws in every palette variant: dark and light, solid and
    /// glass, normal and high contrast.
    #[gpui::test]
    fn the_kit_draws_in_every_palette(cx: &mut TestAppContext) {
        for dark in [true, false] {
            for translucent in [false, true] {
                for high_contrast in [false, true] {
                    let env = ThemeEnv {
                        translucent,
                        high_contrast,
                        ..ThemeEnv::default()
                    };
                    cx.update(|cx| {
                        Theme::install(Theme::build(ThemeMode::System, dark, env), cx);
                    });
                    let window = cx.add_window(|_, _| Gallery);
                    cx.run_until_parked();
                    window
                        .update(cx, |_, window, cx| {
                            assert!(window.viewport_size().width > px(0.));
                            window.refresh();
                            cx.notify();
                        })
                        .unwrap();
                    cx.run_until_parked();
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .unwrap();
                }
            }
        }
    }
}
