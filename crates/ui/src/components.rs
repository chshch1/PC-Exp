//! Reusable controls drawn the way Arke draws them everywhere: buttons, icon buttons, links,
//! toggles, switches, checkboxes, cards, menu rows, a dropdown's list, dialogs and their buttons,
//! the segmented control, keycaps and the frames of text boxes.
//!
//! Each one is built from explicit inputs (its text, icon, state and handlers) and reads nothing
//! of the app: what it says comes from the caller, in the user's language, and what a click does
//! is the caller's handler. They take their sizes and colors from [`crate::theme`] only, so a
//! control looks the same on every page.
//!
//! They are GPUI [`RenderOnce`](gpui::RenderOnce) components: a builder, dropped into a parent
//! with `.child(...)`. Most implement [`Styled`](gpui::Styled), so a caller can still place one
//! (`.flex_none()`, `.w_full()`); those also have `into_div()`, the control as the `div` it draws,
//! for behavior that lives in the app (a tooltip below a toolbar button, a toolbar's own key
//! handling). The text box frames ([`field_frame`], [`search_frame`]) and a segment's style
//! ([`segment`]) are functions on the caller's own element, as what goes in them differs from
//! place to place.

pub mod button {
//! Text buttons: the small outlined and filled buttons of settings rows, cards and bars, the
//! larger ones of dialogs, the quiet ones of the context bar and the subtle ones of lists.

use gpui::{
    AnyView, App, ClickEvent, Div, ElementId, FocusHandle, Pixels, Rgba, SharedString, Stateful,
    StyleRefinement, Window, div, prelude::*, svg,
};

use super::{ClickHandler, TooltipBuilder};
use crate::a11y::{self, A11yExt as _};
use crate::assets::Icon;
use crate::keynav::KeyStop;
use crate::theme;

/// How a [`Button`] looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    /// Filled with the accent: the action a card or dialog suggests (Install, OK, Connect).
    Primary,
    /// Outlined: every other action (Cancel, Reset, Browse, Remove).
    #[default]
    Standard,
    /// Muted text and a 12 px icon, no outline or fill until the pointer is on it, then the
    /// strong wash: a small action inside a list or a panel (Cancel and Undo in the operations
    /// list, the Shelf's Copy here). Always [`theme::h_ctl_xs`] high, whatever its size, with a
    /// small radius ([`theme::r_4`]) and little padding, so a row of them lines up with the text
    /// around it.
    Subtle,
    /// Muted text and a 16 px icon, no outline or fill until the pointer is on it, then a light
    /// wash: an action in a bar that shouldn't compete with what the bar is about (the context
    /// bar's and the Recycle Bin's commands, the welcome guide's Skip).
    Quiet,
    /// [`Self::Quiet`] that turns to the danger color under the pointer: a bar's Delete. A red
    /// label sitting in a bar all the time would draw the eye to the one button you least want
    /// to hit by accident.
    QuietDanger,
    /// Filled in the danger color: the OK of a dialog that deletes or removes.
    Danger,
    /// Outlined in the danger color: opens something destructive without shouting next to the
    /// other cards ("Remove Arke from this PC").
    DangerOutline,
}

impl ButtonVariant {
    /// Whether the button is filled (its text is in the color drawn on the accent).
    const fn filled(self) -> bool {
        matches!(self, Self::Primary | Self::Danger)
    }
}

/// How big a [`Button`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonSize {
    /// [`theme::h_ctl_sm`] high with 12 px text: buttons in settings rows, cards and bars.
    #[default]
    Small,
    /// [`theme::h_ctl`] high (a text box's height) with 14 px text: a dialog's buttons, an empty
    /// state's.
    Regular,
}

/// A text button, with an optional icon before the text.
///
/// The common case is `Button::new(id, label).on_click(...)`: a small outlined button, as in the
/// settings rows. Screen readers read it as a button named by its text. An icon alone is an
/// [`super::IconButton`].
///
/// Every variant has the same states: a wash under the pointer and the strong one while pressed
/// (a filled one takes [`theme::accent_hover`] and [`theme::accent_pressed`], or the danger
/// color's), gray when disabled ([`theme::fill_disabled`] for a filled one), and the keyboard
/// ring ([`theme::focus_ring`]) while it has the focus from the keyboard.
#[derive(IntoElement)]
#[must_use]
pub struct Button {
    id: ElementId,
    label: SharedString,
    lead: Option<Lead>,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    key_stop: bool,
    focus: Option<FocusHandle>,
    in_row: bool,
    selector: Option<String>,
    on_click: Option<ClickHandler>,
    tooltip: Option<TooltipBuilder>,
    refine: StyleRefinement,
}

impl Button {
    /// A button reading `label`. `id` is its element id, and the debug selector tests find it by.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            lead: None,
            variant: ButtonVariant::default(),
            size: ButtonSize::default(),
            disabled: false,
            key_stop: false,
            focus: None,
            in_row: false,
            selector: None,
            on_click: None,
            tooltip: None,
            refine: StyleRefinement::default(),
        }
    }

    /// How it looks (outlined by default).
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    /// How big it is (small by default).
    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    /// An icon before the text.
    pub fn icon(mut self, icon: Icon) -> Self {
        self.lead = Some(Lead::Icon(icon));
        self
    }

    /// The UAC shield before the text: what the button runs asks for administrator permission,
    /// as Windows marks such buttons ([`uac_shield`]).
    pub fn uac_shield(mut self) -> Self {
        self.lead = Some(Lead::UacShield);
        self
    }

    /// Greyed out and inert: no hover, no click, not a Tab stop, and read as unavailable.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A stop of the page's Tab order ([`crate::keynav`]): Space and Enter press it, and a ring
    /// shows when it has the keyboard. Settings pages and their dialogs use this.
    pub fn key_stop(mut self) -> Self {
        self.key_stop = true;
        self
    }

    /// Uses `focus` as its focus handle, so the caller can give it the keyboard (a dialog that
    /// opens with the keyboard on its action). While disabled it keeps the keyboard it has, but
    /// Tab passes it by.
    pub fn track_focus(mut self, focus: &FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }

    /// Sits in a settings row: screen readers read the row's title with the text ("What's new,
    /// View"), as the text alone doesn't say what it acts on (see
    /// [`crate::a11y::A11yExt::a11y_row_button`]).
    pub fn in_row(mut self) -> Self {
        self.in_row = true;
        self
    }

    /// The debug selector tests find it by, when it isn't the id.
    pub fn selector(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// What a click (or Space and Enter on a [`Self::key_stop`]) runs.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    /// The tooltip shown while the pointer rests on it, built by the caller.
    pub fn tooltip(mut self, build: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.tooltip = Some(Box::new(build));
        self
    }

    /// A [`ButtonVariant::Subtle`] button's padding before its icon: a row of them lines its
    /// icons up with what is above when it starts this much further left.
    pub fn subtle_padding() -> Pixels {
        theme::s_6()
    }

    /// The button as the `div` it draws, for what the app adds itself (a tooltip below it, a
    /// toolbar's key handling). A click handler added to it runs even while disabled.
    pub fn into_div(self) -> Stateful<Div> {
        let Self {
            id,
            label,
            lead,
            variant: style,
            size,
            disabled,
            key_stop,
            focus,
            in_row,
            selector,
            on_click,
            tooltip,
            refine,
        } = self;
        let enabled = !disabled;
        let selector = selector.unwrap_or_else(|| id.to_string());
        let look = Look::of(style, size, disabled);
        // The icon lights up with the text under the pointer.
        let icon = match lead {
            Some(Lead::Icon(icon)) => Some(icon),
            _ => None,
        };
        let uac = lead == Some(Lead::UacShield);
        let group = icon.map(|_| SharedString::from(format!("button-{selector}")));
        let mut el = div().id(id).debug_selector(move || selector);
        el = if in_row {
            // One node edit per element (see `a11y`): the row's name and the disabled state in one.
            let text = label.clone();
            el.a11y_button(label.clone()).a11y_node(move |node| {
                a11y::name_row_button(node, &text);
                if disabled {
                    node.set_disabled();
                }
            })
        } else {
            el.a11y_button(label.clone()).a11y_disabled(disabled)
        };
        // A little less room before an icon, so the icon and the text look centered; a subtle
        // button's padding is small already.
        let pad = if lead.is_some() && style != ButtonVariant::Subtle {
            look.pad - theme::s_4()
        } else {
            look.pad
        };
        let mut el = el
            .when(key_stop && enabled, KeyStop::key_stop)
            // Disabled with the keyboard on it (a Fix that starts a prompt): it keeps the
            // keyboard, out of Tab's way, rather than leaving nothing focused (#795).
            .when(key_stop && !enabled, |d| d.tab_index(0).tab_stop(false))
            // GPUI makes its own handles Tab stops each frame, not a caller's: the same here.
            // Disabled, it still holds the keyboard it has (out of Tab's way), as above.
            .when_some(focus, |d, focus| {
                d.track_focus(&focus.tab_stop(key_stop && enabled))
            })
            .when_some(group.clone(), InteractiveElement::group)
            .h(look.height)
            .px(pad)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(look.gap)
            .rounded(look.radius)
            .whitespace_nowrap()
            .text_size(look.text_size)
            .text_color(look.text)
            .focus_visible(|s| s.shadow(theme::focus_ring()))
            .map(|d| match (style, enabled) {
                // A filled button that can't be used turns gray rather than fading: a faded
                // accent lets Mica show through and still reads as the one to press.
                (ButtonVariant::Primary | ButtonVariant::Danger, false) => {
                    d.bg(theme::fill_disabled())
                }
                (ButtonVariant::Primary, true) => d.bg(theme::signal()),
                (ButtonVariant::Danger, true) => d.bg(theme::danger()),
                (ButtonVariant::Standard, true) => d.border_1().border_color(theme::line_strong()),
                (ButtonVariant::DangerOutline, true) => d.border_1().border_color(theme::danger()),
                // An outline that can't be used keeps its shape, fainter.
                (ButtonVariant::Standard | ButtonVariant::DangerOutline, false) => {
                    d.border_1().border_color(theme::line())
                }
                (ButtonVariant::Subtle | ButtonVariant::Quiet | ButtonVariant::QuietDanger, _) => d,
            })
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(move |s| s.bg(look.hover).text_color(look.hover_text))
                    .active(move |s| s.bg(look.pressed))
                    .when_some(on_click, |d, handler| {
                        d.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
            .children(icon.map(|icon| {
                svg()
                    .path(icon.path())
                    .flex_none()
                    .size(look.icon_size)
                    .text_color(look.icon_color)
                    .when_some(group.filter(|_| enabled && !style.filled()), |s, group| {
                        s.group_hover(group, move |s| s.text_color(look.hover_text))
                    })
            }))
            .when(uac, |d| d.child(uac_shield(look.icon_size)))
            .child(div().min_w_0().truncate().child(label))
            .when_some(tooltip, |d, build| {
                d.tooltip(move |window, cx| build(window, cx))
            });
        el.style().refine(&refine);
        el
    }
}

/// The UAC shield, `size` square: its blue and gold quarters on a light edge, so it stays
/// readable on an accent fill as on the card. Its colors are Windows', the same in every theme.
pub fn uac_shield(size: Pixels) -> impl IntoElement {
    let layer = |icon: Icon, color: Rgba| {
        svg()
            .absolute()
            .inset_0()
            .size(size)
            .path(icon.path())
            .text_color(color)
    };
    div()
        .relative()
        .flex_none()
        .size(size)
        .child(layer(Icon::UacShieldBase, theme::uac_edge()))
        .child(layer(Icon::UacShieldBlue, theme::uac_blue()))
        .child(layer(Icon::UacShieldGold, theme::uac_gold()))
}

/// What a [`Button`] shows before its text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lead {
    /// An icon in the text's color.
    Icon(Icon),
    /// The UAC shield, in its own colors.
    UacShield,
}

/// What a [`Button`] looks like, from its variant, size and state.
#[derive(Clone, Copy)]
struct Look {
    height: Pixels,
    /// Padding at each end.
    pad: Pixels,
    text_size: Pixels,
    radius: Pixels,
    /// Between the icon and the text.
    gap: Pixels,
    icon_size: Pixels,
    /// The text's color at rest, and under the pointer.
    text: Rgba,
    hover_text: Rgba,
    /// The icon's color at rest (it takes `hover_text` under the pointer).
    icon_color: Rgba,
    /// The fill under the pointer, and while pressed.
    hover: Rgba,
    pressed: Rgba,
}

impl Look {
    fn of(style: ButtonVariant, size: ButtonSize, disabled: bool) -> Self {
        let subtle = style == ButtonVariant::Subtle;
        let (height, pad, text_size) = match (subtle, size) {
            (true, _) => (theme::h_ctl_xs(), Button::subtle_padding(), theme::fs_12()),
            (false, ButtonSize::Small) => (theme::h_ctl_sm(), theme::s_12(), theme::fs_12()),
            (false, ButtonSize::Regular) => (theme::h_ctl(), theme::s_16(), theme::fs_14()),
        };
        let (radius, gap, icon_size) = if subtle {
            (theme::r_4(), theme::s_4(), theme::icon_sm())
        } else {
            (theme::r_8(), theme::s_6(), theme::icon())
        };
        let (text, hover_text) = match style {
            _ if disabled && style.filled() => {
                (theme::text_on_disabled(), theme::text_on_disabled())
            }
            _ if disabled => (theme::text_disabled(), theme::text_disabled()),
            ButtonVariant::Primary | ButtonVariant::Danger => {
                (theme::on_signal(), theme::on_signal())
            }
            ButtonVariant::Standard => (theme::text(), theme::text()),
            ButtonVariant::DangerOutline => (theme::danger(), theme::danger()),
            ButtonVariant::Subtle | ButtonVariant::Quiet => (theme::text_muted(), theme::text()),
            ButtonVariant::QuietDanger => (theme::text_muted(), theme::danger()),
        };
        // Beside text in the text color, an icon sits a step quieter, as in menus.
        let icon_color = if !disabled && style == ButtonVariant::Standard {
            theme::text_muted()
        } else {
            text
        };
        let (hover, pressed) = match style {
            ButtonVariant::Primary => (theme::accent_hover(), theme::accent_pressed()),
            ButtonVariant::Danger => (theme::danger_hover(), theme::danger_pressed()),
            ButtonVariant::Standard | ButtonVariant::Quiet | ButtonVariant::QuietDanger => {
                (theme::wash(), theme::wash_strong())
            }
            // It hovers at the strong wash already: pressing keeps it.
            ButtonVariant::Subtle => (theme::wash_strong(), theme::wash_strong()),
            ButtonVariant::DangerOutline => (theme::danger_surface(), theme::danger_surface()),
        };
        Self {
            height,
            pad,
            text_size,
            radius,
            gap,
            icon_size,
            text,
            hover_text,
            icon_color,
            hover,
            pressed,
        }
    }
}

impl Styled for Button {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{Count, aria, click, open, tab_and_press};

    fn counted(count: &Count, disabled: bool) -> impl Fn() -> gpui::AnyElement + 'static {
        let count = count.clone();
        move || {
            let count = count.clone();
            Button::new("save", "Save")
                .disabled(disabled)
                .key_stop()
                .on_click(move |_, _, _| count.hit())
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_runs_the_handler(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, false));
        click(cx, "save");
        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    fn a_disabled_button_ignores_clicks_and_keys(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, true));
        click(cx, "save");
        tab_and_press(cx, "space");
        assert_eq!(count.get(), 0);
    }

    #[gpui::test]
    fn space_and_enter_press_a_key_stop(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, false));
        tab_and_press(cx, "space");
        assert_eq!(count.get(), 1);
        tab_and_press(cx, "enter");
        assert_eq!(count.get(), 2);
    }

    #[gpui::test]
    fn screen_readers_read_a_button_by_its_text(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            Button::new("ok", "Connect")
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Regular)
                .into_any_element()
        });
        assert!(aria(cx, "Connect").contains("\"role\": \"Button\""));
    }

    #[gpui::test]
    fn a_row_button_is_read_with_the_row_title(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            gpui::div()
                .child(crate::a11y::label_scope("What's new".into()))
                .child(Button::new("view", "View").in_row())
                .child(crate::a11y::end_label_scope())
                .into_any_element()
        });
        assert!(aria(cx, "What's new, View").contains("\"role\": \"Button\""));
    }

    fn near(a: Pixels, b: Pixels) -> bool {
        f32::from(a - b).abs() < 0.5
    }

    /// Every variant is its size's height whatever it shows (an outline or none, an icon, enabled
    /// or not), a subtle button is always the extra-small height, an icon button is a square of
    /// its size, and a text box is as high as a dialog's buttons.
    #[gpui::test]
    fn buttons_of_a_size_line_up(cx: &mut TestAppContext) {
        use crate::components::{IconButton, IconButtonSize, field_frame};
        let cx = open(cx, || {
            let labelled = |id: &'static str, variant: ButtonVariant| {
                Button::new(id, "Label").variant(variant)
            };
            gpui::div()
                .flex()
                .flex_col()
                .items_start()
                .child(labelled("primary", ButtonVariant::Primary))
                .child(labelled("standard", ButtonVariant::Standard).icon(Icon::Copy))
                .child(labelled("quiet", ButtonVariant::QuietDanger).icon(Icon::Copy))
                .child(labelled("disabled", ButtonVariant::Primary).disabled(true))
                .child(labelled("regular", ButtonVariant::Standard).size(ButtonSize::Regular))
                .child(
                    labelled("subtle", ButtonVariant::Subtle)
                        .icon(Icon::Copy)
                        .size(ButtonSize::Regular),
                )
                .child(
                    IconButton::new("icon", Icon::More, "More")
                        .size(IconButtonSize::Medium)
                        .quiet(),
                )
                .child(IconButton::new("compact", Icon::More, "More").size(IconButtonSize::Compact))
                .child(
                    field_frame(false)
                        .w(theme::scaled_px(100.))
                        .debug_selector(|| "field".to_owned()),
                )
                .into_any_element()
        });
        let bounds = |cx: &mut gpui::VisualTestContext, id: &'static str| {
            cx.debug_bounds(id)
                .unwrap_or_else(|| panic!("{id} is drawn"))
        };
        for id in ["primary", "standard", "quiet", "disabled"] {
            let h = bounds(cx, id).size.height;
            assert!(near(h, theme::h_ctl_sm()), "{id}: {h:?}");
        }
        let regular = bounds(cx, "regular").size.height;
        assert!(near(regular, theme::h_ctl()), "{regular:?}");
        let field = bounds(cx, "field").size.height;
        assert!(near(field, regular), "{field:?} / {regular:?}");
        let subtle = bounds(cx, "subtle").size.height;
        assert!(near(subtle, theme::h_ctl_xs()), "{subtle:?}");
        for (id, side) in [("icon", theme::h_ctl_sm()), ("compact", theme::h_ctl_xs())] {
            let square = bounds(cx, id).size;
            assert!(
                near(square.width, side) && near(square.height, side),
                "{id}: {square:?}"
            );
        }
    }
}

}

pub mod card {
//! The card of the settings pages and the Properties window: a heading, and a box of rows with a
//! line between them.

use gpui::{
    AnyElement, App, Div, Role, SharedString, StyleRefinement, Window, div, prelude::*, svg,
};

use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::theme;

/// Turns a card's heading into what is drawn (the settings search lighting it up).
type HeadingWrap = Box<dyn FnOnce(Div) -> AnyElement>;

/// A card: an optional heading (a title and a short description above the box), then the rows
/// given with `.child(...)` in a box on the card color, a line between each two.
///
/// The title is a heading screen readers can jump between.
#[derive(IntoElement)]
#[must_use]
pub struct Card {
    title: Option<SharedString>,
    description: Option<SharedString>,
    icon: Option<Icon>,
    wrap_heading: Option<HeadingWrap>,
    rows: Vec<AnyElement>,
    refine: StyleRefinement,
}

impl Card {
    /// A card with no heading and no rows yet.
    pub fn new() -> Self {
        Self {
            title: None,
            description: None,
            icon: None,
            wrap_heading: None,
            rows: Vec::new(),
            refine: StyleRefinement::default(),
        }
    }

    /// The title above the box.
    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// A line under the title saying what the card is for.
    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// An icon before the title, as the Properties window's cards have; the heading then sits
    /// closer to the box above it, the window's own gap doing the spacing.
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Passes the heading through `wrap` before it is drawn, for what the app adds to it (the
    /// settings search lighting up the card it found).
    pub fn wrap_heading(mut self, wrap: impl FnOnce(Div) -> AnyElement + 'static) -> Self {
        self.wrap_heading = Some(Box::new(wrap));
        self
    }
}

impl Default for Card {
    fn default() -> Self {
        Self::new()
    }
}

impl Styled for Card {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl ParentElement for Card {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.rows.extend(elements);
    }
}

/// The title, as a heading screen readers can jump between.
fn title_text(title: SharedString) -> impl IntoElement {
    theme::type_card_heading(
        div()
            .id(SharedString::from(format!("card-title-{title}")))
            .a11y(Role::Heading, title.clone())
            .aria_level(2),
    )
    .child(title)
}

fn description_text(description: SharedString) -> impl IntoElement {
    theme::type_caption(div()).child(description)
}

impl RenderOnce for Card {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            title,
            description,
            icon,
            wrap_heading,
            rows,
            refine,
        } = self;
        let heading = match icon {
            Some(icon) => Some(
                div()
                    .pt(theme::s_4())
                    .pb(theme::s_8())
                    .px(theme::s_4())
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        svg()
                            .path(icon.path())
                            .flex_none()
                            .size(theme::icon())
                            .text_color(theme::text_muted()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_2())
                            .children(title.map(title_text))
                            .children(description.map(description_text)),
                    ),
            ),
            None if title.is_some() || description.is_some() => Some(
                div()
                    .pt(theme::s_16())
                    .pb(theme::s_8())
                    .px(theme::s_4())
                    .flex()
                    .flex_col()
                    .gap(theme::s_2())
                    .children(title.map(title_text))
                    .children(description.map(description_text)),
            ),
            None => None,
        };
        let heading = heading.map(|heading| match wrap_heading {
            Some(wrap) => wrap(heading),
            None => heading.into_any_element(),
        });
        let rows = rows.into_iter().enumerate().map(|(ix, row)| {
            div()
                .when(ix > 0, |d| d.border_t_1().border_color(theme::line()))
                .child(row)
        });
        let mut el = div().flex().flex_col().children(heading).child(
            div()
                .flex()
                .flex_col()
                .rounded(theme::r_8())
                .bg(theme::card())
                .border_1()
                .border_color(theme::line())
                .overflow_hidden()
                .children(rows),
        );
        el.style().refine(&refine);
        el
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{aria, open};

    #[gpui::test]
    fn the_title_is_a_heading(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            Card::new()
                .title("Appearance")
                .description("How Arke looks")
                .child(div().child("Dark mode"))
                .child(div().child("Accent color"))
                .into_any_element()
        });
        let aria = aria(cx, "Appearance");
        assert!(aria.contains("\"role\": \"Heading\""), "{aria}");
        assert!(aria.contains("\"level\": 2"), "{aria}");
    }
}

}

pub mod checkbox {
//! A check box with its label, as in the network dialog ("Remember") and the report and uninstall
//! pages.

use gpui::{
    AnyElement, App, Div, ElementId, Role, SharedString, Stateful, StyleRefinement, Toggled,
    Window, div, prelude::*, px, svg,
};

use super::ToggleHandler;
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::keynav::KeyStop;
use crate::theme;

/// Whether a [`Checkbox`] is checked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckState {
    /// Not checked.
    #[default]
    Unchecked,
    /// Checked.
    Checked,
    /// Some of what it stands for is checked (a select-all box with part of the list selected).
    Mixed,
}

impl From<bool> for CheckState {
    fn from(checked: bool) -> Self {
        if checked {
            Self::Checked
        } else {
            Self::Unchecked
        }
    }
}

/// A check box and its label: the box filled with the accent and a check while checked. A click
/// anywhere on it toggles it; under the pointer and while pressed the box lightens or deepens
/// (a wash, or the accent's hover and pressed fills), and one that can't be used turns gray.
///
/// Screen readers read it as a check box named `label`, with its state. Children given with
/// `.child(...)` are drawn after the box in place of the label's text (a folder's icon, name and
/// path); `label` is still its name.
#[derive(IntoElement)]
#[must_use]
pub struct Checkbox {
    id: ElementId,
    label: SharedString,
    state: CheckState,
    disabled: bool,
    key_stop: bool,
    on_toggle: Option<ToggleHandler>,
    children: Vec<AnyElement>,
    refine: StyleRefinement,
}

impl Checkbox {
    /// A check box named `label`, `state` now (a `bool` or a [`CheckState`]). `id` is also the
    /// debug selector tests find it by.
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        state: impl Into<CheckState>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            state: state.into(),
            disabled: false,
            key_stop: false,
            on_toggle: None,
            children: Vec::new(),
            refine: StyleRefinement::default(),
        }
    }

    /// Grey and inert: no click, not a Tab stop, and read as unavailable.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A stop of the page's Tab order ([`crate::keynav`]): Space and Enter toggle it.
    pub fn key_stop(mut self) -> Self {
        self.key_stop = true;
        self
    }

    /// What a click (or Space and Enter on a [`Self::key_stop`]) runs, with the state asked for:
    /// checked unless it is checked now (a mixed box asks to be checked).
    pub fn on_toggle(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }
}

/// The box itself, following the pointer on the check box (its `group`) while it can be used.
/// One that can't is gray rather than faded: under Mica a faded accent lets the desktop show
/// through.
fn check_box(state: CheckState, group: Option<SharedString>) -> Stateful<Div> {
    let enabled = group.is_some();
    let filled = state != CheckState::Unchecked;
    let (fill, mark) = if enabled {
        (theme::signal(), theme::on_signal())
    } else {
        (theme::fill_disabled(), theme::text_on_disabled())
    };
    div()
        // An id, so the box can tell the check box is pressed (`group_active`).
        .id("box")
        .size(theme::icon())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(theme::r_4())
        .border_1()
        .map(|d| match state {
            CheckState::Unchecked => d.border_color(if enabled {
                theme::line_strong()
            } else {
                theme::line()
            }),
            // The gray fill is translucent: no border over it, which would darken its edge.
            CheckState::Checked | CheckState::Mixed => {
                d.bg(fill).border_color(if enabled { fill } else { theme::clear() })
            }
        })
        .map(|d| match state {
            CheckState::Unchecked => d,
            CheckState::Checked => d.child(
                svg()
                    .path(Icon::Check.path())
                    .size(theme::icon_sm())
                    .text_color(mark),
            ),
            // A short bar, as the file list's select-all box draws it.
            CheckState::Mixed => d.child(
                div()
                    .w(theme::scaled_px(8.))
                    .h(px(2.))
                    .rounded(px(1.))
                    .bg(mark),
            ),
        })
        .when_some(group, |d, group| {
            let (hover, pressed) = if filled {
                (theme::accent_hover(), theme::accent_pressed())
            } else {
                (theme::wash(), theme::wash_strong())
            };
            d.group_hover(group.clone(), move |s| {
                let s = s.bg(hover);
                if filled { s.border_color(hover) } else { s }
            })
            .group_active(group, move |s| {
                let s = s.bg(pressed);
                if filled { s.border_color(pressed) } else { s }
            })
        })
}

impl Styled for Checkbox {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl ParentElement for Checkbox {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Checkbox {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            id,
            label,
            state,
            disabled,
            key_stop,
            on_toggle,
            children,
            refine,
        } = self;
        let enabled = !disabled;
        let selector = id.to_string();
        let group = enabled.then(|| SharedString::from(format!("checkbox-{selector}")));
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .a11y(Role::CheckBox, label.clone())
            .aria_toggled(match state {
                CheckState::Unchecked => Toggled::False,
                CheckState::Checked => Toggled::True,
                CheckState::Mixed => Toggled::Mixed,
            })
            .a11y_disabled(disabled)
            .when(key_stop && enabled, KeyStop::key_stop)
            .when_some(group.clone(), InteractiveElement::group)
            .flex()
            .items_center()
            .gap(theme::s_8())
            .when(disabled, |d| d.text_color(theme::text_disabled()))
            .child(check_box(state, group))
            .map(|d| {
                if children.is_empty() {
                    d.child(label)
                } else {
                    d.children(children)
                }
            })
            .when(enabled, |d| {
                d.cursor_pointer().when_some(on_toggle, |d, handler| {
                    d.on_click(move |_, window, cx| {
                        handler(state != CheckState::Checked, window, cx);
                    })
                })
            });
        el.style().refine(&refine);
        el
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{aria, click, open, tab_and_press};

    /// "Remember" as the network dialog has it, turning `on` to what it is asked for.
    fn remember(on: &Rc<Cell<bool>>, disabled: bool) -> impl Fn() -> AnyElement + 'static {
        let on = Rc::clone(on);
        move || {
            let set = Rc::clone(&on);
            Checkbox::new("remember", "Remember", on.get())
                .disabled(disabled)
                .key_stop()
                .on_toggle(move |want, _, _| set.set(want))
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_toggles_it(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, remember(&on, false));
        click(cx, "remember");
        assert!(on.get());
        click(cx, "remember");
        assert!(!on.get());
    }

    #[gpui::test]
    fn space_toggles_a_key_stop(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, remember(&on, false));
        tab_and_press(cx, "space");
        assert!(on.get());
    }

    #[gpui::test]
    fn a_disabled_checkbox_stays_as_it_is(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, remember(&on, true));
        click(cx, "remember");
        tab_and_press(cx, "space");
        assert!(!on.get());
    }

    #[gpui::test]
    fn screen_readers_read_the_label_and_the_state(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            Checkbox::new("all", "Select all", CheckState::Mixed).into_any_element()
        });
        let aria = aria(cx, "Select all");
        assert!(aria.contains("\"role\": \"CheckBox\""), "{aria}");
        assert!(aria.contains("\"toggled\": \"Mixed\""), "{aria}");
    }
}

}

pub mod dialog {
//! A dialog over the window: the veil that keeps the rest from being used, and the panel with its
//! title, message, content and buttons.

use gpui::{
    AnimationExt as _, AnyElement, App, ElementId, FocusHandle, Interactivity, KeyBinding,
    MouseButton, MouseDownEvent, Pixels, Role, SharedString, Size, Stateful, StyleRefinement,
    Window, actions, div, prelude::*, svg,
};

use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::chrome::ChromeExt as _;
use crate::motion;
use crate::theme::{self, UiFont as _};

actions!(
    dialog,
    [
        /// Moves the keyboard to the dialog's next control, staying in the dialog.
        DialogNext,
        /// Moves the keyboard to the dialog's previous control, staying in the dialog.
        DialogPrev
    ]
);

/// The veil's key context: Tab and Shift+Tab stay in the dialog under it.
const CONTEXT: &str = "ArkeDialog";

/// The key context of a dialog's button bar ([`super::DialogButtons`]); a row of other buttons in
/// a dialog wears it too, so Enter presses the one with the keyboard there.
pub const BUTTONS_CONTEXT: &str = "ArkeDialogButtons";

/// Tab and Shift+Tab inside a dialog: from control to control, round inside the dialog (#322).
/// Enter on one of its buttons presses that button: the dialog's own Enter (its default button)
/// and anything bound to Enter behind it are left out there.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", DialogNext, Some(CONTEXT)),
        KeyBinding::new("shift-tab", DialogPrev, Some(CONTEXT)),
        KeyBinding::new("enter", gpui::NoAction {}, Some(BUTTONS_CONTEXT)),
    ]);
}

/// What the app gives the dialogs to follow Windows' "move the pointer to the default button"
/// setting: arke-ui doesn't call the system itself. Install it once with [`set_snap_to_default`].
#[derive(Clone, Copy)]
pub struct SnapToDefault {
    /// Whether the setting is on, asked each time a dialog opens, never remembered.
    pub enabled: fn() -> bool,
    /// Puts the pointer at a point on the screen, in physical pixels.
    pub move_to: fn(i32, i32),
}

impl gpui::Global for SnapToDefault {}

/// Makes every [`Dialog`] that opens move the pointer to its default button (the filled one of its
/// [`super::DialogButtons`]) when `snap.enabled` says so.
pub fn set_snap_to_default(cx: &mut App, snap: SnapToDefault) {
    cx.set_global(snap);
}

/// Where the button bar drew its default button this frame, for the dialog around it.
#[derive(Default)]
pub(super) struct DefaultButton(pub(super) Option<gpui::Bounds<Pixels>>);

impl gpui::Global for DefaultButton {}

/// Once, as a dialog first draws: moves the pointer to the center of its default button, if the
/// setting is on and the window has the focus (a dialog opening behind another program leaves the
/// pointer alone). Runs after the dialog's children are laid out, so the button's bounds are known.
fn snap_once(opened: &gpui::Entity<bool>, window: &Window, cx: &mut App) {
    if *opened.read(cx) {
        return;
    }
    opened.update(cx, |opened, _| *opened = true);
    let Some(snap) = cx.try_global::<SnapToDefault>().copied() else {
        return;
    };
    let Some(bounds) = cx.try_global::<DefaultButton>().and_then(|button| button.0) else {
        return;
    };
    if !window.is_window_active() || !(snap.enabled)() {
        return;
    }
    let (x, y) = crate::popup::to_screen(window, bounds.center());
    (snap.move_to)(x, y);
}

/// How wide a [`Dialog`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DialogWidth {
    /// [`theme::dialog_w`]: a dialog that asks a question or for one thing (a confirmation, a
    /// password).
    #[default]
    Message,
    /// [`theme::dialog_w_wide`]: a dialog with a form or a list.
    Form,
}

/// What a press on the veil runs (cancelling the dialog).
type DismissHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

/// A dialog: a veil over the whole window (or what the caller places it in) that takes every
/// press, and centered on it the panel: the title, a muted message, the content given with
/// `.child(...)`, and its buttons ([`super::DialogButtons`], whose buttons are Tab stops) at the
/// bottom. It fades in with its veil over [`motion::BASE`], without moving, and a dismissed one
/// ([`Self::leaving`]) fades out over [`motion::EXIT`].
///
/// The panel is the caller's for its keys: `.key_context(...)`, `.on_action(...)`,
/// `.track_focus(...)` and the other handlers go on the panel, and `.w(...)` and other styles
/// refine it. With [`Self::focus_scope`] Tab and Shift+Tab go round its controls (call
/// [`bind_keys`] once). Screen readers read it as a dialog (an alert dialog with
/// [`Self::alert`]) named by its title and described by its message.
#[derive(IntoElement)]
#[must_use]
pub struct Dialog {
    title: SharedString,
    alert: bool,
    message: Option<SharedString>,
    width: DialogWidth,
    scope: Option<FocusHandle>,
    panel: Stateful<gpui::Div>,
    children: Vec<AnyElement>,
    buttons: Option<AnyElement>,
    on_dismiss: Option<DismissHandler>,
    viewport: Option<Size<Pixels>>,
    leaving: Option<ElementId>,
    appear: bool,
    veil_id: ElementId,
}

impl Dialog {
    /// A dialog titled `title`. `id` is the panel's element id; the veil's is `"{id}-veil"`.
    pub fn new(id: &str, title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            alert: false,
            message: None,
            width: DialogWidth::default(),
            scope: None,
            panel: div().id(SharedString::from(id.to_owned())),
            children: Vec::new(),
            buttons: None,
            on_dismiss: None,
            viewport: None,
            leaving: None,
            appear: true,
            veil_id: SharedString::from(format!("{id}-veil")).into(),
        }
    }

    /// It asks before something that can't be undone: read as an alert dialog.
    pub fn alert(mut self, alert: bool) -> Self {
        self.alert = alert;
        self
    }

    /// The muted line under the title, which says what it asks; also its description for
    /// screen readers.
    pub fn message(mut self, message: impl Into<SharedString>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// How wide it is (a message's width by default).
    pub fn width(mut self, width: DialogWidth) -> Self {
        self.width = width;
        self
    }

    /// The focus the dialog keeps the keyboard in: the panel tracks it, and Tab and Shift+Tab go
    /// round the controls inside it.
    pub fn focus_scope(mut self, focus: &FocusHandle) -> Self {
        self.scope = Some(focus.clone());
        self.track_focus(focus)
    }

    /// Its buttons, at the bottom: a [`super::DialogButtons`].
    pub fn buttons(mut self, buttons: impl IntoElement) -> Self {
        self.buttons = Some(buttons.into_any_element());
        self
    }

    /// What a press on the veil, outside the panel, runs (usually what Cancel does). Without it,
    /// a press there does nothing (choices made in the dialog are worth keeping).
    pub fn on_dismiss(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_dismiss = Some(Box::new(handler));
        self
    }

    /// The veil's size, for a dialog drawn at the window's corner (`anchored`) rather than over
    /// a parent it fills.
    pub fn viewport(mut self, size: Size<Pixels>) -> Self {
        self.viewport = Some(size);
        self
    }

    /// The dialog was dismissed and is fading out (a [`motion::Leaving`] ghost, `id` its
    /// animation id): its veil lets presses through, and nothing in it can be used.
    pub fn leaving(mut self, id: Option<ElementId>) -> Self {
        self.leaving = id;
        self
    }

    /// Whether it fades in (on by default): off when it comes back at once, so it reads as the
    /// same dialog staying open (a wrong password asked again).
    pub fn appear(mut self, appear: bool) -> Self {
        self.appear = appear;
        self
    }
}

impl InteractiveElement for Dialog {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.panel.interactivity()
    }
}

impl StatefulInteractiveElement for Dialog {}

impl Styled for Dialog {
    fn style(&mut self) -> &mut StyleRefinement {
        self.panel.style()
    }
}

impl ParentElement for Dialog {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

/// `buttons` of a dialog that waits for an answer, moving the pointer to its default button as it
/// opens ([`SnapToDefault`]); one fading out (`out`) doesn't. The state lives as long as the
/// dialog is drawn.
fn snapping(buttons: AnyElement, out: bool, window: &mut Window, cx: &mut App) -> AnyElement {
    if out || !cx.has_global::<SnapToDefault>() {
        return buttons;
    }
    let opened = window.use_keyed_state("snap-to-default", cx, |_, _| false);
    div()
        .on_children_prepainted(move |_, window, cx| snap_once(&opened, window, cx))
        .child(buttons)
        .into_any_element()
}

impl RenderOnce for Dialog {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            title,
            alert,
            message,
            width,
            scope,
            mut panel,
            children,
            buttons,
            on_dismiss,
            viewport,
            leaving,
            appear,
            veil_id,
        } = self;
        let out = leaving.is_some();
        // The caller's styles refine the panel's own.
        let refine = std::mem::take(panel.style());
        let mut panel = panel
            .a11y(
                if alert { Role::AlertDialog } else { Role::Dialog },
                title.clone(),
            )
            .when_some(message.clone(), gpui::StatefulInteractiveElement::aria_description)
            .when_some(scope, |d, scope| {
                let back = scope.clone();
                d.on_action(move |_: &DialogNext, window, cx| {
                    crate::keynav::next_within(&scope, window, cx);
                })
                .on_action(move |_: &DialogPrev, window, cx| {
                    crate::keynav::prev_within(&back, window, cx);
                })
            })
            // A press on the panel isn't one on the veil.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .w(match width {
                DialogWidth::Message => theme::dialog_w(),
                DialogWidth::Form => theme::dialog_w_wide(),
            })
            .max_w_full()
            .p(theme::dialog_pad())
            .flex()
            .flex_col()
            .gap(theme::dialog_gap())
            .rounded(theme::r_12())
            .bg(theme::overlay())
            .shadow(theme::elev_3())
            .ui_font()
            .text_size(theme::fs_14())
            .text_color(theme::text())
            .child(theme::type_dialog_title(div().flex_none()).child(title))
            .children(message.map(|message| {
                div()
                    .flex_none()
                    .text_color(theme::text_muted())
                    .child(message)
            }))
            .children(children)
            .children(buttons.map(|buttons| snapping(buttons, out, window, cx)));
        panel.style().refine(&refine);
        let veil = div()
            .id(veil_id)
            .key_context(CONTEXT)
            .map(|d| match viewport {
                Some(size) => d.w(size.width).h(size.height),
                None => d.absolute().inset_0(),
            })
            .p(theme::s_16())
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::veil())
            .map(|d| {
                if out {
                    // Fading out, it lets presses through to what is under it, and its controls
                    // can't be used.
                    d.child(motion::inert(panel))
                } else {
                    // Open, it takes every press, hover and wheel turn, so nothing behind it can
                    // be clicked or changed.
                    d.occlude()
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .when_some(on_dismiss, |d, dismiss| {
                            d.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                                // The strip that moves the window, below.
                                let strip = viewport.is_some() && event.position.y < theme::h_bar();
                                (!strip).then(|| dismiss(event, window, cx));
                            })
                        })
                        // Over the whole window, its top still moves the window, so a dialog
                        // partly off the screen can be brought back (#996).
                        .when(viewport.is_some(), |d| d.child(window_drag_strip()))
                        .child(panel.occlude())
                }
            });
        if !motion::enabled() {
            return veil.into_any_element();
        }
        match leaving {
            Some(id) => veil
                .with_animation(id, motion::exit(), |el, t| motion::slide_out(el, t, 0., 0.))
                .into_any_element(),
            None if appear => veil
                .with_animation("dialog-appear", motion::enter(), |el, t| {
                    motion::slide_in(el, t, 0., 0.)
                })
                .into_any_element(),
            None => veil.into_any_element(),
        }
    }
}

/// The title bar's height across the top of a veil over the whole window, moving the window. Its
/// presses must go unhandled, or the system (or `caption_area` off Windows) doesn't start the
/// move: the veil leaves them alone.
fn window_drag_strip() -> gpui::Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(theme::h_bar())
        .caption_area(gpui::WindowControlArea::Drag)
}

/// A line saying what went wrong (a wrong password, a connection that failed): 12 px in the
/// danger color, after an icon in it. Danger text never stands alone: the icon says it is a
/// warning to anyone who doesn't tell the color apart.
pub fn error_line(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex()
        .items_start()
        .gap(theme::s_6())
        .text_size(theme::fs_12())
        .text_color(theme::danger())
        .child(
            svg()
                .path(Icon::Info.path())
                .flex_none()
                // Centered on the first line of the text beside it.
                .mt(theme::s_4())
                .size(theme::icon_sm())
                .text_color(theme::danger()),
        )
        .child(div().min_w_0().child(text.into()))
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;
    use crate::components::testing::{Count, aria, click, open, redraw};
    use crate::components::{Button, DialogButtons};

    /// A confirmation as the file list asks one: Cancel and Delete, a press outside cancels.
    fn ask(
        cancels: &Count,
        oks: &Count,
        focus: Option<FocusHandle>,
    ) -> impl Fn() -> AnyElement + 'static {
        let (cancels, oks) = (cancels.clone(), oks.clone());
        move || {
            let (cancel, ok, outside) = (cancels.clone(), oks.clone(), cancels.clone());
            Dialog::new("ask", "Delete permanently?")
                .alert(true)
                .message("a.txt will be deleted. This can't be undone.")
                .map(|d| match &focus {
                    Some(focus) => d.focus_scope(focus),
                    None => d,
                })
                .on_dismiss(move |_, _, _| outside.hit())
                .buttons(
                    DialogButtons::new(
                        Button::new("ask-cancel", "Cancel").on_click(move |_, _, _| cancel.hit()),
                        Button::new("ask-ok", "Delete").on_click(move |_, _, _| ok.hit()),
                    )
                    .danger(true),
                )
                .into_any_element()
        }
    }

    #[gpui::test]
    fn the_buttons_answer_and_a_press_outside_cancels(cx: &mut TestAppContext) {
        let (cancels, oks) = (Count::default(), Count::default());
        let cx = open(cx, ask(&cancels, &oks, None));
        click(cx, "ask-ok");
        assert_eq!((cancels.get(), oks.get()), (0, 1));
        // The window's corner is on the veil, outside the panel.
        cx.simulate_click(
            gpui::point(gpui::px(2.), gpui::px(2.)),
            gpui::Modifiers::none(),
        );
        redraw(cx);
        assert_eq!((cancels.get(), oks.get()), (1, 1));
    }

    #[gpui::test]
    fn screen_readers_read_an_alert_with_its_message(cx: &mut TestAppContext) {
        let (cancels, oks) = (Count::default(), Count::default());
        let cx = open(cx, ask(&cancels, &oks, None));
        let aria = aria(cx, "Delete permanently?");
        assert!(aria.contains("\"role\": \"AlertDialog\""), "{aria}");
        assert!(aria.contains("can't be undone"), "{aria}");
    }

    /// Tab goes from button to button and round, and Space presses the one it is on.
    #[gpui::test]
    fn tab_goes_round_the_buttons(cx: &mut TestAppContext) {
        let (cancels, oks) = (Count::default(), Count::default());
        cx.update(bind_keys);
        let focus = cx.update(|cx| cx.focus_handle());
        let cx: &mut VisualTestContext = open(cx, ask(&cancels, &oks, Some(focus.clone())));
        cx.update(|window, cx| window.focus(&focus, cx));
        redraw(cx);
        let press = |cx: &mut VisualTestContext| {
            cx.simulate_keystrokes("space");
            let keystroke = gpui::Keystroke::parse("space").unwrap();
            cx.update(|window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                    cx,
                );
            });
            redraw(cx);
        };
        cx.simulate_keystrokes("tab");
        redraw(cx);
        press(cx);
        assert_eq!((cancels.get(), oks.get()), (1, 0), "Tab lands on Cancel");
        cx.simulate_keystrokes("tab");
        redraw(cx);
        press(cx);
        assert_eq!((cancels.get(), oks.get()), (1, 1), "then on Delete");
        cx.simulate_keystrokes("tab");
        redraw(cx);
        press(cx);
        assert_eq!((cancels.get(), oks.get()), (2, 1), "and round to Cancel");
    }

    thread_local! {
        static SETTING_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
        static MOVES: std::cell::RefCell<Vec<(i32, i32)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn setting_on() -> bool {
        SETTING_ON.with(std::cell::Cell::get)
    }

    fn record_move(x: i32, y: i32) {
        MOVES.with(|moves| moves.borrow_mut().push((x, y)));
    }

    /// Opens the confirmation in an active window with the pointer hook installed, as the app does,
    /// once the window is up: what the hook was asked to move the pointer to.
    fn pointer_moves(cx: &mut TestAppContext, setting: bool, install: bool) -> Vec<(i32, i32)> {
        SETTING_ON.with(|on| on.set(setting));
        MOVES.with(|moves| moves.borrow_mut().clear());
        if install {
            cx.update(|cx| {
                set_snap_to_default(
                    cx,
                    SnapToDefault {
                        enabled: setting_on,
                        move_to: record_move,
                    },
                );
            });
        }
        let shown = std::rc::Rc::new(std::cell::Cell::new(false));
        let (cancels, oks) = (Count::default(), Count::default());
        let cx = open(cx, {
            let (shown, ask) = (std::rc::Rc::clone(&shown), ask(&cancels, &oks, None));
            move || {
                if shown.get() {
                    ask()
                } else {
                    div().into_any_element()
                }
            }
        });
        cx.update(|window, _| window.activate_window());
        // The test platform tells the window it is active on a task of its own.
        cx.run_until_parked();
        shown.set(true);
        redraw(cx);
        // Drawing it again, as it is every frame, doesn't move the pointer again.
        redraw(cx);
        let ok = cx.debug_bounds("ask-ok").expect("Delete is drawn");
        let at = cx.update(|window, _| crate::popup::to_screen(window, ok.center()));
        let moves = MOVES.with(|moves| moves.borrow().clone());
        assert!(moves.iter().all(|&to| to == at), "{moves:?} vs {at:?}");
        moves
    }

    /// With the Windows setting on, the pointer goes to the center of the default button once.
    #[gpui::test]
    fn the_pointer_moves_to_the_default_button_when_the_setting_is_on(cx: &mut TestAppContext) {
        assert_eq!(pointer_moves(cx, true, true).len(), 1);
    }

    #[gpui::test]
    fn the_pointer_stays_with_the_setting_off(cx: &mut TestAppContext) {
        assert!(pointer_moves(cx, false, true).is_empty());
    }

    #[gpui::test]
    fn the_pointer_stays_without_the_hook(cx: &mut TestAppContext) {
        assert!(pointer_moves(cx, true, false).is_empty());
    }

    gpui::actions!(dialog_test, [Confirm]);

    /// Enter on a focused Cancel cancels: the dialog's own Enter, its default button, is left
    /// out while one of its buttons has the keyboard.
    #[gpui::test]
    fn enter_presses_the_focused_button(cx: &mut TestAppContext) {
        let (cancels, oks) = (Count::default(), Count::default());
        cx.update(|cx| {
            bind_keys(cx);
            cx.bind_keys([KeyBinding::new("enter", Confirm, Some("Asking"))]);
        });
        let focus = cx.update(|cx| cx.focus_handle());
        let cx: &mut VisualTestContext = open(cx, {
            let (cancels, oks, focus) = (cancels.clone(), oks.clone(), focus.clone());
            move || {
                let (cancel, ok, enter) = (cancels.clone(), oks.clone(), oks.clone());
                Dialog::new("ask", "Delete permanently?")
                    .key_context("Asking")
                    .on_action(move |_: &Confirm, _, _| enter.hit())
                    .focus_scope(&focus)
                    .buttons(DialogButtons::new(
                        Button::new("ask-cancel", "Cancel").on_click(move |_, _, _| cancel.hit()),
                        Button::new("ask-ok", "Delete").on_click(move |_, _, _| ok.hit()),
                    ))
                    .into_any_element()
            }
        });
        cx.update(|window, cx| window.focus(&focus, cx));
        redraw(cx);
        cx.simulate_keystrokes("enter");
        redraw(cx);
        assert_eq!(
            (cancels.get(), oks.get()),
            (0, 1),
            "Enter on the dialog confirms"
        );
        cx.simulate_keystrokes("tab enter");
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                cx,
            );
        });
        redraw(cx);
        assert_eq!(
            (cancels.get(), oks.get()),
            (1, 1),
            "Enter on Cancel cancels"
        );
    }
}

}

pub mod dialog_buttons {
//! The row of buttons at the bottom of a dialog.

use gpui::{AnyElement, App, StyleRefinement, Window, div, prelude::*};

use super::{Button, ButtonSize, ButtonVariant};
use crate::theme;

/// A dialog's buttons, at its bottom right: Cancel outlined, then OK filled with the accent (or
/// the danger color for a dialog that deletes or removes), both at the dialog size and both Tab
/// stops, with the ring while one has the keyboard.
///
/// Children given with `.child(...)` go at the start of the row, on the left (a link to another
/// way of signing in).
#[derive(IntoElement)]
#[must_use]
pub struct DialogButtons {
    cancel: Button,
    between: Option<Button>,
    ok: Button,
    danger: bool,
    default_cancel: bool,
    leading: Vec<AnyElement>,
    refine: StyleRefinement,
}

impl DialogButtons {
    /// The row with `cancel` and `ok`, made with [`Button::new`] and their handlers; their
    /// variant and size are set here.
    pub fn new(cancel: Button, ok: Button) -> Self {
        Self {
            cancel,
            between: None,
            ok,
            danger: false,
            default_cancel: false,
            leading: Vec::new(),
            refine: StyleRefinement::default(),
        }
    }

    /// A third answer, outlined, between Cancel and OK. Where a language's three don't fit side by
    /// side, the last ones go on a line of their own instead of being cut off.
    pub fn between(mut self, button: Button) -> Self {
        self.between = Some(button);
        self
    }

    /// OK deletes or removes: filled in the danger color.
    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    /// Cancel is the default button, which the pointer goes to with Windows' "move the pointer to
    /// the default button" on ([`super::dialog::SnapToDefault`]): for a dialog where OK does what
    /// nobody should do by reflex.
    pub fn default_cancel(mut self, default_cancel: bool) -> Self {
        self.default_cancel = default_cancel;
        self
    }
}

impl Styled for DialogButtons {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl ParentElement for DialogButtons {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.leading.extend(elements);
    }
}

impl RenderOnce for DialogButtons {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            cancel,
            between,
            ok,
            danger,
            default_cancel,
            leading,
            refine,
        } = self;
        let outlined = |button: Button| {
            button
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Regular)
                .key_stop()
        };
        let three = between.is_some();
        let ok_variant = if danger {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        };
        // What leads stays on the left; the buttons go to the right either way.
        let spacer = (!leading.is_empty()).then(|| div().flex_1());
        let mut el = div()
            // Enter on a focused button presses that button, not the dialog's default one.
            .key_context(super::dialog::BUTTONS_CONTEXT)
            // Where the default button (OK, the last one, or Cancel, the first) is, for the dialog
            // that moves the pointer to it. Only noted when the app asked for that.
            .on_children_prepainted(move |bounds, _, cx| {
                if cx.has_global::<super::dialog::SnapToDefault>() {
                    let from_end = if default_cancel {
                        1 + usize::from(three)
                    } else {
                        0
                    };
                    let button = bounds.iter().rev().nth(from_end).copied();
                    cx.set_global(super::dialog::DefaultButton(button));
                }
            })
            .pt(theme::s_8())
            .flex()
            .when(three, gpui::Styled::flex_wrap)
            .items_center()
            .justify_end()
            .gap(theme::s_8())
            .children(leading)
            .children(spacer)
            .child(outlined(cancel))
            .children(between.map(outlined))
            .child(ok.variant(ok_variant).size(ButtonSize::Regular).key_stop());
        el.style().refine(&refine);
        el
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::dialog::{DefaultButton, SnapToDefault, set_snap_to_default};
    use crate::components::testing::{Count, click, open};

    /// What the dialog takes for its default button: OK, or Cancel where it was told so.
    #[gpui::test]
    fn cancel_can_be_the_default_button(cx: &mut TestAppContext) {
        cx.update(|cx| {
            set_snap_to_default(
                cx,
                SnapToDefault {
                    enabled: || false,
                    move_to: |_, _| {},
                },
            );
        });
        for (default_cancel, three, id) in [
            (false, false, "ask-ok"),
            (true, false, "ask-cancel"),
            (true, true, "ask-cancel"),
        ] {
            let cx = open(cx, move || {
                DialogButtons::new(
                    Button::new("ask-cancel", "Cancel"),
                    Button::new("ask-ok", "Delete"),
                )
                .when(three, |d| d.between(Button::new("ask-between", "Some")))
                .danger(true)
                .default_cancel(default_cancel)
                .into_any_element()
            });
            let noted = cx.update(|_, cx| cx.global::<DefaultButton>().0);
            let drawn = cx.debug_bounds(id);
            assert!(drawn.is_some(), "{id} is drawn");
            assert_eq!(noted, drawn, "{id}");
        }
    }

    /// Three answers with no room side by side: each is whole, inside the row, and OK comes under
    /// Cancel rather than past the edge.
    #[gpui::test]
    fn three_buttons_wrap_rather_than_being_cut(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            div()
                .debug_selector(|| "row".to_owned())
                .w(gpui::px(240.))
                .child(
                    DialogButtons::new(
                        Button::new("ask-cancel", "Cancel this"),
                        Button::new("ask-ok", "Delete everything"),
                    )
                    .between(Button::new("ask-between", "Delete some of it")),
                )
                .into_any_element()
        });
        let mut bounds = |id: &'static str| {
            cx.debug_bounds(id)
                .unwrap_or_else(|| panic!("{id} is drawn"))
        };
        let row = bounds("row");
        let [cancel, between, ok] = ["ask-cancel", "ask-between", "ask-ok"].map(&mut bounds);
        for button in [cancel, between, ok] {
            assert!(
                button.left() >= row.left() && button.right() <= row.right(),
                "{button:?} in {row:?}"
            );
        }
        assert!(ok.top() >= cancel.bottom(), "{ok:?} under {cancel:?}");
        assert!(
            (row.right() - ok.right()).abs() < gpui::px(0.5),
            "still at the right: {ok:?} in {row:?}"
        );
    }

    #[gpui::test]
    fn each_button_runs_its_own_handler(cx: &mut TestAppContext) {
        let (cancels, oks) = (Count::default(), Count::default());
        let cx = open(cx, {
            let (cancels, oks) = (cancels.clone(), oks.clone());
            move || {
                let (cancels, oks) = (cancels.clone(), oks.clone());
                DialogButtons::new(
                    Button::new("ask-cancel", "Cancel").on_click(move |_, _, _| cancels.hit()),
                    Button::new("ask-ok", "Delete").on_click(move |_, _, _| oks.hit()),
                )
                .danger(true)
                .into_any_element()
            }
        });
        click(cx, "ask-ok");
        assert_eq!((cancels.get(), oks.get()), (0, 1));
        click(cx, "ask-cancel");
        assert_eq!((cancels.get(), oks.get()), (1, 1));
    }
}

}

pub mod dropdown {
//! A dropdown (a select): its button, and the list it opens, with the chosen option checked in the
//! accent and the row the arrow keys are on.

use gpui::{
    AnimationExt as _, AnyElement, App, ClickEvent, Div, ElementId, Keystroke, Pixels, Role,
    SharedString, Stateful, StyleRefinement, Window, div, prelude::*, svg,
};

use super::ClickHandler;
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::keynav::KeyStop as _;
use crate::motion;
use crate::theme::{self, UiFont as _};

/// A dropdown's open list: a floating panel drawn as a menu ([`theme::r_12`], [`theme::elev_menu`],
/// no border, [`theme::menu_inset`] above and below), fading in where it is over
/// [`motion::MENU`]. Its options are [`DropdownOption`]s, given with `.child(...)`, or a caller's
/// own list of them (a `uniform_list` for a long one).
///
/// Screen readers read it as a list box named by its dropdown, with its number of options. Where
/// it is placed, what closes it and its keys are the caller's: [`step`] moves the cursor the way
/// every dropdown does.
#[derive(IntoElement)]
#[must_use]
pub struct Dropdown {
    id: ElementId,
    label: Option<SharedString>,
    count: usize,
    scrolls: bool,
    leaving: Option<ElementId>,
    children: Vec<AnyElement>,
    refine: StyleRefinement,
}

impl Dropdown {
    /// An empty list of `count` options. `id` is also the debug selector tests find it by.
    pub fn new(id: impl Into<ElementId>, count: usize) -> Self {
        Self {
            id: id.into(),
            label: None,
            count,
            scrolls: false,
            leaving: None,
            children: Vec::new(),
            refine: StyleRefinement::default(),
        }
    }

    /// The dropdown's name, for screen readers (the button's label: "Type", "Theme").
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// The list scrolls once its options are taller than its `max_h` (set with `.max_h(...)`).
    pub fn scrolls(mut self, scrolls: bool) -> Self {
        self.scrolls = scrolls;
        self
    }

    /// The list was dismissed and is fading out over [`motion::EXIT`] (a
    /// [`motion::Leaving`] ghost, `id` its animation id): drawn inert, without its entrance.
    pub fn leaving(mut self, id: Option<ElementId>) -> Self {
        self.leaving = id;
        self
    }

    /// The panel as the `div` it draws, without its motion, for what the app adds itself (a press
    /// outside that closes it).
    pub fn into_div(self) -> Stateful<Div> {
        let Self {
            id,
            label,
            count,
            scrolls,
            leaving: _,
            children,
            refine,
        } = self;
        let selector = id.to_string();
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .map(|d| match label {
                Some(label) => d.a11y(Role::ListBox, label),
                None => d.role(Role::ListBox),
            })
            .aria_size_of_set(count)
            .occlude()
            .py(theme::menu_inset())
            .flex()
            .flex_col()
            .rounded(theme::r_12())
            .bg(theme::overlay())
            .shadow(theme::elev_menu())
            .ui_font()
            .text_size(theme::fs_14())
            .text_color(theme::text())
            .when(scrolls, StatefulInteractiveElement::overflow_y_scroll)
            .children(children);
        el.style().refine(&refine);
        el
    }
}

impl Styled for Dropdown {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl ParentElement for Dropdown {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Dropdown {
    fn render(mut self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let leaving = self.leaving.take();
        let panel = self.into_div();
        if !motion::enabled() {
            return panel.into_any_element();
        }
        match leaving {
            Some(id) => motion::leave(panel, id, 0., 0.),
            None => panel
                .with_animation("dropdown-appear", motion::menu_enter(), motion::fade_in)
                .into_any_element(),
        }
    }
}

/// Narrowest a dropdown's button and its list are.
pub fn min_w() -> Pixels {
    theme::scaled_px(148.)
}

/// Tallest a dropdown's list is; a longer one scrolls.
pub fn max_h() -> Pixels {
    theme::scaled_px(340.)
}

/// The button of a dropdown in a row or a form, with the chosen option's text `value` on it (in
/// `font` when that option has its own); `open` while its list is. A Tab stop, read as a combo box
/// named by the row or the field's label ([`crate::a11y::label_scope`]). What opens the list is the
/// caller's: a click, [`opens`]'s keys and a screen reader's "expand". Made narrower than its text,
/// the text ends in "…"; a screen reader still reads it whole.
pub fn dropdown_button(
    id: &'static str,
    value: impl Into<SharedString>,
    font: Option<SharedString>,
    open: bool,
) -> Stateful<Div> {
    let value = value.into();
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .a11y_combo(value.clone(), open)
        .key_stop()
        .h(theme::h_ctl())
        .min_w(min_w())
        .pl(theme::s_12())
        .pr(theme::s_8())
        .flex()
        .items_center()
        .justify_between()
        .gap(theme::s_12())
        .rounded(theme::r_8())
        .border_1()
        .border_color(theme::line_strong())
        .cursor_pointer()
        .when(open, |d| d.bg(theme::wash_strong()))
        .when(!open, |d| {
            d.bg(theme::wash()).hover(|s| s.bg(theme::wash_strong()))
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .when_some(font, Styled::font_family)
                .child(value),
        )
        .child(
            svg()
                .path(Icon::ChevronRight.path())
                .flex_none()
                .size(theme::icon_sm())
                .text_color(theme::text_subtle())
                .with_transformation(gpui::Transformation::rotate(gpui::radians(
                    std::f32::consts::FRAC_PI_2,
                ))),
        )
}

/// Whether `stroke` opens a closed dropdown's list: Alt+Down or F4, as a Windows combo box.
pub fn opens(stroke: &Keystroke) -> bool {
    let mods = stroke.modifiers;
    match stroke.key.as_str() {
        "down" => mods.alt && !mods.control && !mods.shift && !mods.platform,
        "f4" => !mods.modified(),
        _ => false,
    }
}

/// Where the cursor of a list of `count` options goes from `at` on `key` ("up", "down", "home",
/// "end"), staying on the list; `None` for any other key. A closed dropdown's button moves its
/// choice the same way.
pub fn step(at: usize, count: usize, key: &str) -> Option<usize> {
    let last = count.saturating_sub(1);
    match key {
        "up" => Some(at.saturating_sub(1)),
        "down" => Some((at + 1).min(last)),
        "home" => Some(0),
        "end" => Some(last),
        _ => None,
    }
}

/// One option of a [`Dropdown`]: a check in the accent on the chosen one (in bold), a light wash
/// under the pointer, the strong one on the row the arrow keys are on and while pressed. Rows are
/// a menu's height ([`theme::h_ctl_md`]), inset from the list's sides with a menu row's corners.
///
/// Screen readers read it as an option named `label`, selected when chosen, with its place in the
/// list.
#[derive(IntoElement)]
#[must_use]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent states a row may be in"
)]
pub struct DropdownOption {
    id: ElementId,
    label: SharedString,
    content: Option<AnyElement>,
    selected: bool,
    highlighted: bool,
    focused: bool,
    disabled: bool,
    position: Option<(usize, usize)>,
    selector: Option<String>,
    on_click: Option<ClickHandler>,
    refine: StyleRefinement,
}

impl DropdownOption {
    /// An option reading `label`. `id` is also its debug selector unless [`Self::selector`] says
    /// otherwise.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            content: None,
            selected: false,
            highlighted: false,
            focused: false,
            disabled: false,
            position: None,
            selector: None,
            on_click: None,
            refine: StyleRefinement::default(),
        }
    }

    /// The chosen option: checked, in bold, and read as selected.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// The row the arrow keys are on: the strong wash.
    pub fn highlighted(mut self, highlighted: bool) -> Self {
        self.highlighted = highlighted;
        self
    }

    /// The row the arrow keys are on while the list has the keyboard: read as the focused one.
    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    /// It can't be chosen now: grey, its check too, and a click does nothing.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Its place in the list: `ix` of `count`.
    pub fn position(mut self, ix: usize, count: usize) -> Self {
        self.position = Some((ix, count));
        self
    }

    /// What the row shows after the check, when it is more than its label (a font's name and a
    /// sample, both in that font); `label` stays its name for screen readers.
    pub fn content(mut self, content: impl IntoElement) -> Self {
        self.content = Some(content.into_any_element());
        self
    }

    /// The debug selector tests find it by, when it isn't the id.
    pub fn selector(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// What a click runs (choosing the option; the caller closes the list).
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl Styled for DropdownOption {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for DropdownOption {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            id,
            label,
            content,
            selected,
            highlighted,
            focused,
            disabled,
            position,
            selector,
            on_click,
            refine,
        } = self;
        let on_click = on_click.filter(|_| !disabled);
        let selector = selector.unwrap_or_else(|| id.to_string());
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .a11y(Role::ListBoxOption, label.clone())
            .a11y_disabled(disabled)
            .aria_selected(selected)
            .when_some(position, |d, (ix, count)| {
                d.aria_position_in_set(ix).aria_size_of_set(count)
            })
            .when(focused, StatefulInteractiveElement::aria_active_descendant)
            // A fixed height, so a long list scrolls by whole rows.
            .flex_none()
            .h(theme::h_ctl_md())
            .mx(theme::menu_inset())
            .pl(theme::s_8())
            .pr(theme::s_16())
            .flex()
            .items_center()
            .gap(theme::s_8())
            .rounded(theme::r_8())
            .whitespace_nowrap()
            .when(selected, |d| d.font_weight(theme::FW_STRONG))
            .when(highlighted, |d| d.bg(theme::wash_strong()))
            .map(|d| {
                if disabled {
                    d.text_color(theme::text_disabled())
                } else {
                    d.cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .active(|s| s.bg(theme::wash_strong()))
                }
            })
            .child(
                // The column is kept on every row, so the labels line up.
                svg()
                    .path(Icon::Check.path())
                    .flex_none()
                    .size(theme::icon())
                    .text_color(match (selected, disabled) {
                        (true, false) => theme::signal(),
                        (true, true) => theme::text_disabled(),
                        (false, _) => theme::clear(),
                    }),
            )
            .map(|d| match content {
                Some(content) => d.child(content),
                None => d.child(div().min_w_0().truncate().child(label)),
            })
            .when_some(on_click, |d, handler| {
                d.on_click(move |event, window, cx| handler(event, window, cx))
            });
        el.style().refine(&refine);
        el
    }
}

/// The hairline between groups of a [`Dropdown`]'s options ("Any type" and the types).
pub fn dropdown_divider() -> Div {
    div()
        .flex_none()
        .h(gpui::px(1.))
        .my(theme::s_2())
        .mx(theme::s_12())
        .bg(theme::line())
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{Count, aria, click, open};

    fn list(count: &Count) -> impl Fn() -> AnyElement + 'static {
        let count = count.clone();
        move || {
            let count = count.clone();
            Dropdown::new("theme-list", 2)
                .label("Theme")
                .child(
                    DropdownOption::new("theme-light", "Light")
                        .position(0, 2)
                        .selected(true),
                )
                .child(
                    DropdownOption::new("theme-dark", "Dark")
                        .position(1, 2)
                        .highlighted(true)
                        .on_click(move |_, _, _| count.hit()),
                )
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_chooses_the_option(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, list(&count));
        click(cx, "theme-dark");
        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    fn screen_readers_read_the_options_and_the_chosen_one(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, list(&count));
        let light = aria(cx, "Light");
        assert!(light.contains("\"role\": \"ListBoxOption\""), "{light}");
        assert!(light.contains("\"selected\": true"), "{light}");
        let list = aria(cx, "Theme");
        assert!(list.contains("\"role\": \"ListBox\""), "{list}");
    }

    /// A greyed out option is still read, as disabled, and a click on it does nothing.
    #[gpui::test]
    fn a_disabled_option_cant_be_chosen(cx: &mut TestAppContext) {
        let count = Count::default();
        let clicked = count.clone();
        let cx = open(cx, move || {
            let clicked = clicked.clone();
            Dropdown::new("theme-list", 1)
                .child(
                    DropdownOption::new("theme-dark", "Dark")
                        .disabled(true)
                        .on_click(move |_, _, _| clicked.hit()),
                )
                .into_any_element()
        });
        click(cx, "theme-dark");
        assert_eq!(count.get(), 0);
        let dark = aria(cx, "Dark");
        assert!(dark.contains("\"disabled\": true"), "{dark}");
    }

    /// Options are a menu row's height, whatever they show.
    #[gpui::test]
    fn options_are_a_menu_rows_height(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, list(&count));
        for id in ["theme-light", "theme-dark"] {
            let h = cx.debug_bounds(id).unwrap().size.height;
            assert!(f32::from(h - theme::h_ctl_md()).abs() < 0.5, "{id}: {h:?}");
        }
    }

    #[test]
    fn the_arrows_stay_on_the_list() {
        assert_eq!(step(0, 3, "up"), Some(0));
        assert_eq!(step(0, 3, "down"), Some(1));
        assert_eq!(step(2, 3, "down"), Some(2));
        assert_eq!(step(1, 3, "home"), Some(0));
        assert_eq!(step(0, 3, "end"), Some(2));
        assert_eq!(step(0, 0, "end"), Some(0));
        assert_eq!(step(1, 3, "a"), None);
    }
}

}

pub mod field {
//! The frames text boxes sit in: a form's field and a search box.
//!
//! These return the styled `div`: the caller puts the [`TextInput`] (and a search box's icon and
//! ×, an [`super::IconButton`] of the small size) in it and sets its width.

use gpui::{App, Div, Entity, Focusable as _, Rgba, Window, div, prelude::*};

use crate::text_input::TextInput;
use crate::theme;

/// The frame of a text box: a regular button's height, a hairline around a light wash at rest,
/// the paper inside the accent's line while it has the focus. The caller puts the [`TextInput`]
/// in it (or uses [`field`]) and sets its width. The placeholder's color is the input's own.
pub fn field_frame(focused: bool) -> Div {
    div()
        .h(theme::h_ctl())
        .px(theme::s_8())
        .flex()
        .items_center()
        .rounded(theme::r_8())
        .border_1()
        .when(focused, |d| {
            d.bg(theme::surface()).border_color(theme::signal_line())
        })
        .when(!focused, |d| {
            d.bg(theme::wash()).border_color(theme::line())
        })
}

/// `input` in a [`field_frame`].
pub fn field(input: &Entity<TextInput>, window: &Window, cx: &App) -> Div {
    field_frame(input.focus_handle(cx).is_focused(window)).child(input.clone())
}

/// A search box's fill and line (drawn with `border_1`): the surface inside the accent's line
/// while it has the focus; at rest a light wash whose line shows only once something is `typed`,
/// so an empty box sits quietly in its bar. The path bar wears the same, so the two read as the
/// same kind of field.
pub fn search_field(focused: bool, typed: bool) -> (Rgba, Rgba) {
    if focused {
        (theme::surface(), theme::signal_line())
    } else if typed {
        (theme::wash(), theme::line_strong())
    } else {
        (theme::wash(), theme::clear())
    }
}

/// The frame of a search box (a magnifier, the input, and a small × [`super::IconButton`] once
/// something is typed): a [`field_frame`] colored as [`search_field`].
pub fn search_frame(focused: bool, typed: bool) -> Div {
    let (fill, line) = search_field(focused, typed);
    div()
        .h(theme::h_ctl())
        .pl(theme::s_12())
        .pr(theme::s_4())
        .flex()
        .items_center()
        .gap(theme::s_6())
        .rounded(theme::r_8())
        .border_1()
        .bg(fill)
        .border_color(line)
}

}

pub mod icon_button {
//! Icon-only buttons: the top bar's, the small ones beside a tab or a path segment or in a field
//! (the ×), and the quiet ones next to content.

use gpui::{
    AnyView, App, ClickEvent, Div, ElementId, Pixels, Rgba, SharedString, Stateful,
    StyleRefinement, Transformation, Window, div, prelude::*, radians, svg,
};

use super::{ClickHandler, TooltipBuilder};
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::keynav::KeyStop;
use crate::theme;

/// How big an [`IconButton`] is: a square, with the icon in its middle. Up to 24 px it has a small
/// radius ([`theme::r_4`]), from 26 px a button's ([`theme::r_8`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconButtonSize {
    /// 20 px with a 12 px icon: a tab's pin and close buttons, the path bar's chevrons, the ×
    /// that clears a field or takes an item off a list.
    Small,
    /// [`theme::h_ctl_xs`] (24 px) with a 16 px icon: the sidebar's section and tab buttons.
    Compact,
    /// A small control's height (26 px) with a 16 px icon: beside content (the preview pane's
    /// title row), a bar's actions at half width.
    Medium,
    /// A full control's height with a 16 px icon: the top bar.
    #[default]
    Large,
}

impl IconButtonSize {
    /// The square's side, its corner radius and the icon's size.
    fn metrics(self) -> (Pixels, Pixels, Pixels) {
        match self {
            Self::Small => (theme::s_20(), theme::r_4(), theme::icon_sm()),
            Self::Compact => (theme::h_ctl_xs(), theme::r_4(), theme::icon()),
            Self::Medium => (theme::h_ctl_sm(), theme::r_8(), theme::icon()),
            Self::Large => (theme::h_ctl(), theme::r_8(), theme::icon()),
        }
    }
}

/// A button showing only an icon. It has no text, so its `label` is what screen readers read (and
/// usually what its tooltip says).
///
/// By default it has no background until the pointer is on it (a strong wash, as the top bar's
/// buttons); [`Self::quiet`] is the lighter look of buttons beside content. Pressed, either keeps
/// the strong wash and lights its icon up to the text color.
#[derive(IntoElement)]
#[must_use]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent parts of its look and behavior, each set by its own builder"
)]
pub struct IconButton {
    id: ElementId,
    icon: Icon,
    label: SharedString,
    size: IconButtonSize,
    quiet: bool,
    danger: bool,
    selected: bool,
    expanded: Option<bool>,
    disabled: bool,
    key_stop: bool,
    turn: Option<f32>,
    icon_color: Option<Rgba>,
    selector: Option<String>,
    on_click: Option<ClickHandler>,
    tooltip: Option<TooltipBuilder>,
    refine: StyleRefinement,
}

impl IconButton {
    /// A button showing `icon`, read by screen readers as `label`.
    pub fn new(id: impl Into<ElementId>, icon: Icon, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            size: IconButtonSize::default(),
            quiet: false,
            danger: false,
            selected: false,
            expanded: None,
            disabled: false,
            key_stop: false,
            turn: None,
            icon_color: None,
            selector: None,
            on_click: None,
            tooltip: None,
            refine: StyleRefinement::default(),
        }
    }

    /// How big it is (a full control's height by default).
    pub fn size(mut self, size: IconButtonSize) -> Self {
        self.size = size;
        self
    }

    /// A light wash under the pointer, and the icon lights up to the text color: for buttons next
    /// to content, where the top bar's stronger wash would be heavy.
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// While `danger`, it deletes or removes something: its icon turns to the danger color under
    /// the pointer only, as a quiet [`super::ButtonVariant::QuietDanger`] button's text does.
    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    /// Drawn pressed: the strong wash stays and the icon takes the text color (a path bar chevron
    /// while its menu is open).
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// It opens something (a menu) that is now `open`, as screen readers are told.
    pub fn expanded(mut self, open: bool) -> Self {
        self.expanded = Some(open);
        self
    }

    /// Greyed out and inert: no hover, no click, not a Tab stop, and read as unavailable.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A stop of the page's Tab order ([`crate::keynav`]): Space and Enter press it.
    pub fn key_stop(mut self) -> Self {
        self.key_stop = true;
        self
    }

    /// Turns the icon by `radians` (a chevron pointing down or left).
    pub fn turn(mut self, radians: f32) -> Self {
        self.turn = Some(radians);
        self
    }

    /// The icon's color at rest, instead of the muted text color (a tab's subtler buttons, a
    /// status color).
    pub fn icon_color(mut self, color: Rgba) -> Self {
        self.icon_color = Some(color);
        self
    }

    /// The debug selector tests find it by, when it isn't the id.
    pub fn selector(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// What a click (or Space and Enter on a [`Self::key_stop`]) runs.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    /// The tooltip shown while the pointer rests on it, built by the caller.
    pub fn tooltip(mut self, build: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.tooltip = Some(Box::new(build));
        self
    }

    /// The button as the `div` it draws, for what the app adds itself (a tooltip below it, a
    /// toolbar's key handling). A click handler added to it runs even while disabled.
    pub fn into_div(self) -> Stateful<Div> {
        let Self {
            id,
            icon,
            label,
            size,
            quiet,
            danger,
            selected,
            expanded,
            disabled,
            key_stop,
            turn,
            icon_color,
            selector,
            on_click,
            tooltip,
            refine,
        } = self;
        let enabled = !disabled;
        let (side, radius, icon_size) = size.metrics();
        let selector = selector.unwrap_or_else(|| id.to_string());
        // The icon follows the button's pointer state: it lights up while the button is pressed,
        // and a quiet one's under the pointer too; a danger one's turns red instead.
        let group = enabled.then(|| SharedString::from(format!("icon-button-{selector}")));
        let lit = if danger {
            theme::danger()
        } else {
            theme::text()
        };
        let color = if disabled {
            theme::text_disabled()
        } else if selected {
            theme::text()
        } else {
            icon_color.unwrap_or_else(theme::text_muted)
        };
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .a11y_button(label)
            .a11y_disabled(disabled)
            .when_some(expanded, StatefulInteractiveElement::aria_expanded)
            .when(key_stop && enabled, KeyStop::key_stop)
            .when_some(group.clone(), InteractiveElement::group)
            .size(side)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(radius)
            .focus_visible(|s| s.shadow(theme::focus_ring()))
            .when(selected, |d| d.bg(theme::wash_strong()))
            .when(enabled, |d| {
                d.cursor_pointer()
                    .hover(move |s| {
                        s.bg(if quiet {
                            theme::wash()
                        } else {
                            theme::wash_strong()
                        })
                    })
                    .active(|s| s.bg(theme::wash_strong()))
                    .when_some(on_click, |d, handler| {
                        d.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
            .child(
                svg()
                    .path(icon.path())
                    .flex_none()
                    .size(icon_size)
                    .text_color(color)
                    .when_some(turn, |s, turn| {
                        s.with_transformation(Transformation::rotate(radians(turn)))
                    })
                    // An id, so the icon can tell its button is pressed (`group_active`).
                    .id("icon")
                    .when_some(group.clone().filter(|_| quiet || danger), |s, group| {
                        s.group_hover(group, move |s| s.text_color(lit))
                    })
                    .when_some(group, |s, group| {
                        s.group_active(group, move |s| s.text_color(lit))
                    }),
            )
            .when_some(tooltip, |d, build| {
                d.tooltip(move |window, cx| build(window, cx))
            });
        el.style().refine(&refine);
        el
    }
}

impl Styled for IconButton {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for IconButton {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{Count, aria, click, open};

    fn counted(count: &Count, disabled: bool) -> impl Fn() -> gpui::AnyElement + 'static {
        let count = count.clone();
        move || {
            let count = count.clone();
            IconButton::new("refresh", Icon::Refresh, "Refresh")
                .disabled(disabled)
                .on_click(move |_, _, _| count.hit())
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_runs_the_handler(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, false));
        click(cx, "refresh");
        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    fn a_disabled_icon_button_ignores_clicks(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, true));
        click(cx, "refresh");
        assert_eq!(count.get(), 0);
    }

    #[gpui::test]
    fn screen_readers_read_its_label_and_whether_it_is_open(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            IconButton::new("chevron", Icon::ChevronRight, "Subfolders of Users")
                .size(IconButtonSize::Small)
                .expanded(true)
                .into_any_element()
        });
        let aria = aria(cx, "Subfolders of Users");
        assert!(aria.contains("\"role\": \"Button\""), "{aria}");
        assert!(aria.contains("\"expanded\": true"), "{aria}");
    }
}

}

pub mod keycap {
//! A key shown as a label ("Ctrl", "Shift+F2").

use gpui::{App, SharedString, StyleRefinement, Window, div, prelude::*};

use crate::theme;

/// A key as a label: a subtle filled block, no outline, 12 px muted text. Everywhere a key is
/// shown on its own (Settings' shortcuts, View options, the hints along the palette's and Quick
/// Look's bottom edges); a menu's or the palette's shortcut column stays plain text, as in
/// Windows' menus.
#[derive(IntoElement)]
#[must_use]
pub struct Keycap {
    text: SharedString,
    refine: StyleRefinement,
}

impl Keycap {
    /// A keycap reading `text`.
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            refine: StyleRefinement::default(),
        }
    }
}

impl Styled for Keycap {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for Keycap {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self { text, refine } = self;
        let mut el = div()
            .flex_none()
            .px(theme::s_6())
            .rounded(theme::r_4())
            .bg(theme::wash_strong())
            .text_size(theme::fs_12())
            .text_color(theme::text_muted())
            .whitespace_nowrap()
            .child(text);
        el.style().refine(&refine);
        el
    }
}

}

pub mod link {
//! A link: a few words that open something (a page, a web site, another dialog), in the accent.

use gpui::{
    App, ClickEvent, Div, ElementId, Role, SharedString, Stateful, StyleRefinement, Window, div,
    prelude::*,
};

use super::ClickHandler;
use crate::a11y::A11yExt as _;
use crate::keynav::KeyStop;
use crate::theme;

/// A link: text in the accent ([`theme::signal`]), underlined under the pointer, in the size of
/// the text around it (set one with `.text_size(...)`). Screen readers read it as a link named
/// by its text.
///
/// For a command that acts on what is shown, use a [`super::Button`]: a link goes somewhere.
#[derive(IntoElement)]
#[must_use]
pub struct Link {
    id: ElementId,
    label: SharedString,
    key_stop: bool,
    on_click: Option<ClickHandler>,
    refine: StyleRefinement,
}

impl Link {
    /// A link reading `label`. `id` is also the debug selector tests find it by.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            key_stop: false,
            on_click: None,
            refine: StyleRefinement::default(),
        }
    }

    /// A stop of the page's Tab order ([`crate::keynav`]): Space and Enter open it, and the ring
    /// shows when it has the keyboard.
    pub fn key_stop(mut self) -> Self {
        self.key_stop = true;
        self
    }

    /// What a click (or Space and Enter on a [`Self::key_stop`]) runs.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    /// The link as the `div` it draws, for what the app adds itself (a tooltip).
    pub fn into_div(self) -> Stateful<Div> {
        let Self {
            id,
            label,
            key_stop,
            on_click,
            refine,
        } = self;
        let selector = id.to_string();
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .a11y(Role::Link, label.clone())
            .when(key_stop, KeyStop::key_stop)
            .flex_none()
            .cursor_pointer()
            .text_color(theme::signal())
            .hover(Styled::underline)
            .when_some(on_click, |d, handler| {
                d.on_click(move |event, window, cx| handler(event, window, cx))
            })
            .child(label);
        el.style().refine(&refine);
        el
    }
}

impl Styled for Link {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for Link {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{Count, aria, click, open, tab_and_press};

    fn counted(count: &Count) -> impl Fn() -> gpui::AnyElement + 'static {
        let count = count.clone();
        move || {
            let count = count.clone();
            Link::new("licenses", "Licenses")
                .key_stop()
                .on_click(move |_, _, _| count.hit())
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_opens_it(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count));
        click(cx, "licenses");
        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    fn enter_opens_a_key_stop(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count));
        tab_and_press(cx, "enter");
        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    fn screen_readers_read_a_link_by_its_text(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count));
        assert!(aria(cx, "Licenses").contains("\"role\": \"Link\""));
    }
}

}

pub mod menu_row {
//! A row of a popup or context menu: a mark (icon or check), the label, a detail, the shortcut
//! and a submenu arrow.

use gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, SharedString, Stateful, StyleRefinement,
    Transformation, Window, div, prelude::*, radians, svg,
};

use super::ClickHandler;
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::theme;

/// What a row runs when the pointer enters (`true`) or leaves it.
type HoverHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// A menu row, as the file list's context menu and the sidebar's menus draw them: rounded, inset
/// from the menu's edges, a wash under the pointer and a stronger one on the row the arrow keys
/// are on and while pressed. A disabled row is grey throughout, its mark and shortcut too.
///
/// Screen readers read it as a menu item named `label`, greyed out when disabled, with its check
/// state and shortcut. Children given with `.child(...)` go after the shortcut (a row's pin
/// button).
#[derive(IntoElement)]
#[must_use]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent parts a row may draw, each set by its own builder"
)]
pub struct MenuRow {
    id: ElementId,
    label: SharedString,
    label_element: Option<AnyElement>,
    icon: Option<Icon>,
    icon_element: Option<AnyElement>,
    marks: bool,
    checked: bool,
    bold: bool,
    danger: bool,
    disabled: bool,
    highlighted: bool,
    detail: Option<SharedString>,
    shortcut: Option<SharedString>,
    submenu: Option<bool>,
    selector: Option<String>,
    on_click: Option<ClickHandler>,
    on_hover: Option<HoverHandler>,
    trailing: Vec<AnyElement>,
    refine: StyleRefinement,
}

impl MenuRow {
    /// A row reading `label`. `id` is also the debug selector tests find it by.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            label_element: None,
            icon: None,
            icon_element: None,
            marks: true,
            checked: false,
            bold: false,
            danger: false,
            disabled: false,
            highlighted: false,
            detail: None,
            shortcut: None,
            submenu: None,
            selector: None,
            on_click: None,
            on_hover: None,
            trailing: Vec::new(),
            refine: StyleRefinement::default(),
        }
    }

    /// The label as drawn, when it is more than its text (a label with its access key
    /// underlined); `label` stays its name for screen readers.
    pub fn label_element(mut self, label: impl IntoElement) -> Self {
        self.label_element = Some(label.into_any_element());
        self
    }

    /// The command's icon in the mark column, muted.
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// A picture in the mark column instead (a program's icon, a folder).
    pub fn icon_element(mut self, icon: impl IntoElement) -> Self {
        self.icon_element = Some(icon.into_any_element());
        self
    }

    /// Whether the menu draws a mark column. On by default; a menu where no row has an icon or a
    /// check leaves it out, so the labels start at the edge.
    pub fn marks(mut self, marks: bool) -> Self {
        self.marks = marks;
        self
    }

    /// A check in the mark column (in place of its icon), and read as checked.
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    /// The label in bold: the default command, the current folder.
    pub fn bold(mut self, bold: bool) -> Self {
        self.bold = bold;
        self
    }

    /// The label in the danger color (Delete permanently).
    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    /// Greyed out and inert: no hover, no click, and read as unavailable.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// The row the arrow keys are on: the strong wash, and read as focused while its menu has
    /// the keyboard.
    pub fn highlighted(mut self, highlighted: bool) -> Self {
        self.highlighted = highlighted;
        self
    }

    /// Muted text after the label (where a history folder is), cut short when long.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// The keyboard shortcut, at the end of the row and told to screen readers.
    pub fn shortcut(mut self, shortcut: impl Into<SharedString>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    /// The row opens a submenu: an arrow at its end, pointing left when the submenu opens to the
    /// left (`opens_left`).
    pub fn submenu(mut self, opens_left: bool) -> Self {
        self.submenu = Some(opens_left);
        self
    }

    /// The debug selector tests find it by, when it isn't the id.
    pub fn selector(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// What a click runs (a popup's rows use [`crate::popup::listener_in`], to run it in the
    /// window that owns the menu).
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    /// What the pointer entering (`true`) or leaving the row runs (moving the highlight, opening
    /// a submenu after a pause).
    pub fn on_hover(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_hover = Some(Box::new(handler));
        self
    }

    /// The row as the `div` it draws, for what the app adds itself (where its submenu opens, the
    /// screen reader's open and close). A click handler added to it runs even while disabled.
    pub fn into_div(self) -> Stateful<Div> {
        let Self {
            id,
            label,
            label_element,
            icon,
            icon_element,
            marks,
            checked,
            bold,
            danger,
            disabled,
            highlighted,
            detail,
            shortcut,
            submenu,
            selector,
            on_click,
            on_hover,
            trailing,
            refine,
        } = self;
        let enabled = !disabled;
        let selector = selector.unwrap_or_else(|| id.to_string());
        let mark_column = marks.then(|| mark(checked, icon, icon_element, enabled));
        let has_detail = detail.is_some();
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .a11y_menu_item(label.clone(), enabled, checked, highlighted)
            .when_some(
                shortcut.clone(),
                StatefulInteractiveElement::aria_keyshortcuts,
            )
            .h(theme::h_ctl_md())
            .mx(theme::menu_inset())
            .px(theme::s_8())
            .flex()
            .flex_none()
            .items_center()
            .gap(theme::s_8())
            .rounded(theme::r_8())
            // A disabled row is grey even when it would delete: it can't.
            .when(disabled, |d| d.text_color(theme::text_disabled()))
            .when(danger && enabled, |d| d.text_color(theme::danger()))
            .when(enabled, |d| {
                d.cursor_pointer()
                    .when(highlighted, |d| d.bg(theme::wash_strong()))
                    .hover(|s| s.bg(theme::wash()))
                    .active(|s| s.bg(theme::wash_strong()))
                    .when_some(on_click, |d, handler| {
                        d.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
            .when_some(on_hover, |d, handler| {
                d.on_hover(move |hovered, window, cx| handler(hovered, window, cx))
            })
            .children(mark_column)
            .child(
                div()
                    // With a detail after it, the label keeps its width and the detail is cut.
                    .when(has_detail, Styled::flex_none)
                    .when(!has_detail, |d| d.flex_1().min_w_0().truncate())
                    .when(bold, |d| d.font_weight(theme::FW_STRONG))
                    .map(|d| match label_element {
                        Some(label) => d.child(label),
                        None => d.child(label),
                    }),
            )
            .children(detail.map(|detail| detail_text(detail, enabled)))
            .children(shortcut.map(|shortcut| shortcut_text(shortcut, enabled)))
            .children(trailing)
            .children(submenu.map(|left| submenu_arrow(left, enabled)));
        el.style().refine(&refine);
        el
    }
}

/// The mark column: a check, or the row's icon.
fn mark(checked: bool, icon: Option<Icon>, icon_element: Option<AnyElement>, enabled: bool) -> Div {
    let glyph = move |icon: Icon| mark_glyph(icon, enabled);
    div()
        .size(theme::icon())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .map(|d| {
            if checked {
                d.child(glyph(Icon::Check))
            } else {
                d.children(icon_element).children(icon.map(glyph))
            }
        })
}

/// A quieter part of a row (its mark, detail, shortcut and arrow) in `color`, or grey with the
/// rest of a disabled row.
fn quieter(color: gpui::Rgba, enabled: bool) -> gpui::Rgba {
    if enabled {
        color
    } else {
        theme::text_disabled()
    }
}

/// An icon in the mark column.
fn mark_glyph(icon: Icon, enabled: bool) -> gpui::Svg {
    svg()
        .path(icon.path())
        .size(theme::icon())
        .text_color(quieter(theme::text_muted(), enabled))
}

fn detail_text(detail: SharedString, enabled: bool) -> Div {
    div()
        .min_w_0()
        .max_w(theme::scaled_px(320.))
        .truncate()
        .text_size(theme::fs_12())
        .text_color(quieter(theme::text_muted(), enabled))
        .child(detail)
}

fn shortcut_text(shortcut: SharedString, enabled: bool) -> Div {
    div()
        .flex_none()
        .pl(theme::s_16())
        .text_size(theme::fs_12())
        .text_color(quieter(theme::text_subtle(), enabled))
        .child(shortcut)
}

/// The arrow of a row that opens a submenu, pointing left when it opens to the left.
fn submenu_arrow(left: bool, enabled: bool) -> gpui::Svg {
    svg()
        .path(Icon::ChevronRight.path())
        .size(theme::icon())
        .flex_none()
        .text_color(quieter(theme::text_subtle(), enabled))
        .when(left, |s| {
            s.with_transformation(Transformation::rotate(radians(std::f32::consts::PI)))
        })
}

impl Styled for MenuRow {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl ParentElement for MenuRow {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.trailing.extend(elements);
    }
}

impl RenderOnce for MenuRow {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{Count, aria, click, open};

    fn counted(count: &Count, disabled: bool) -> impl Fn() -> AnyElement + 'static {
        let count = count.clone();
        move || {
            let count = count.clone();
            MenuRow::new("copy", "Copy")
                .icon(Icon::Copy)
                .shortcut("Ctrl+C")
                .disabled(disabled)
                .on_click(move |_, _, _| count.hit())
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_runs_the_command(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, false));
        click(cx, "copy");
        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    fn a_disabled_row_ignores_clicks(cx: &mut TestAppContext) {
        let count = Count::default();
        let cx = open(cx, counted(&count, true));
        click(cx, "copy");
        assert_eq!(count.get(), 0);
    }

    #[gpui::test]
    fn screen_readers_read_a_menu_item_with_its_check_and_shortcut(cx: &mut TestAppContext) {
        let cx = open(cx, || {
            MenuRow::new("hidden", "Hidden items")
                .checked(true)
                .shortcut("Ctrl+H")
                .into_any_element()
        });
        let aria = aria(cx, "Hidden items");
        assert!(aria.contains("\"role\": \"MenuItem\""), "{aria}");
        assert!(aria.contains("\"toggled\": \"True\""), "{aria}");
        assert!(aria.contains("\"keyboard_shortcut\": \"Ctrl+H\""), "{aria}");
    }
}

}

pub mod segmented {
//! The segmented control: a recessed track with its choices side by side, the chosen one raised
//! (the view switcher, the search scope, View options' layouts and density, a conflict's choices).

use gpui::{AnyElement, App, Div, Hsla, Pixels, StyleRefinement, Window, div, prelude::*};

use crate::theme;

/// A segmented control's track: the recessed groove its segments sit in, a little apart.
///
/// The segments are the caller's own elements (their size, content, what a click does and how a
/// screen reader reads them differ from place to place), each styled with [`segment`] and given
/// with `.child(...)`.
#[derive(IntoElement, Default)]
#[must_use]
pub struct Segmented {
    children: Vec<AnyElement>,
    refine: StyleRefinement,
}

impl Segmented {
    /// An empty track.
    pub fn new() -> Self {
        Self::default()
    }

    /// The track as the `div` it draws, for what the app adds itself (an id, a group's role, a
    /// debug selector).
    pub fn into_div(self) -> Div {
        let Self { children, refine } = self;
        let mut el = div()
            .flex()
            .gap(theme::s_2())
            .p(theme::s_2())
            .rounded(theme::r_8())
            .bg(theme::segment_track())
            .children(children);
        el.style().refine(&refine);
        el
    }
}

impl Styled for Segmented {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl ParentElement for Segmented {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Segmented {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

/// A segment's corner radius: the track's less its padding, so the raised segment's corners run
/// parallel to the track's (outer - padding = inner). 6 px at 100%.
pub fn segment_radius() -> Pixels {
    theme::r_8() - theme::s_2()
}

/// Styles `el` as one segment of a [`Segmented`] track: rounded inside the track, raised with the
/// text color while `on` (in the regular weight: the lift says which one it is), otherwise in
/// `idle` text with a wash and the text color under the pointer and the strong wash while pressed.
/// The caller sets its size and content, and adds no hover of its own (it would replace this
/// one).
pub fn segment<E: Styled + StatefulInteractiveElement>(
    el: E,
    on: bool,
    idle: impl Into<Hsla>,
) -> E {
    let el = el.rounded(segment_radius());
    if on {
        el.bg(theme::segment_thumb())
            .shadow(theme::elev_thumb())
            .text_color(theme::text())
    } else {
        el.text_color(idle)
            .hover(|s| s.bg(theme::wash()).text_color(theme::text()))
            .active(|s| s.bg(theme::wash_strong()))
    }
}

}

pub mod switch {
//! The on/off switch of settings rows and option flyouts.

use std::cell::RefCell;

use gpui::{
    AnimationExt as _, AnyElement, App, Div, ElementId, Rgba, Role, SharedString, Stateful,
    StyleRefinement, Window, div, prelude::*,
};

use super::ToggleHandler;
use crate::a11y::{self, A11yExt as _};
use crate::keynav::KeyStop;
use crate::{motion, theme};

thread_local! {
    /// The switch that was just clicked (and a serial per click). Only it animates; the rest draw
    /// in place, so a page drawn again doesn't replay every switch.
    static LAST_TOGGLE: RefCell<Option<(ElementId, usize)>> = const { RefCell::new(None) };
}

/// The track's inner width (40 less the border and padding) less the thumb: how far the thumb
/// moves, at 100%.
const TRAVEL: f32 = 18.;

/// A switch: an accent track with the thumb on the right while on. The one just clicked slides
/// its thumb and fades its color. Pressed, an accent track deepens and an off thumb darkens; one
/// that can't be used turns gray (see [`track_color`]).
///
/// Screen readers read it as a switch with its state. Settings rows name it themselves: by
/// default its name is the row's title, from [`crate::a11y::label_scope`]; elsewhere give it one
/// with [`Self::label`].
#[derive(IntoElement)]
#[must_use]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent parts of its state and behavior, each set by its own builder"
)]
pub struct Switch {
    id: ElementId,
    on: bool,
    label: Option<SharedString>,
    disabled: bool,
    key_stop: bool,
    claim: bool,
    on_toggle: Option<ToggleHandler>,
    refine: StyleRefinement,
}

impl Switch {
    /// A switch, now `on` or off. `id` is also the debug selector tests find it by.
    pub fn new(id: impl Into<ElementId>, on: bool) -> Self {
        Self {
            id: id.into(),
            on,
            label: None,
            disabled: false,
            key_stop: false,
            claim: false,
            on_toggle: None,
            refine: StyleRefinement::default(),
        }
    }

    /// Its name for screen readers, where no settings row names it.
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Grey and inert: no click, not a Tab stop, and read as unavailable (content search where
    /// it can't be used).
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A stop of the page's Tab order ([`crate::keynav`]): Space and Enter flip it. Settings rows
    /// use this; a flyout over the folder doesn't, so the keys stay with the folder.
    pub fn key_stop(mut self) -> Self {
        self.key_stop = true;
        self
    }

    /// Read as focused: the flyout it sits in has the keyboard on it.
    pub fn claim(mut self, claim: bool) -> Self {
        self.claim = claim;
        self
    }

    /// What a click (or Space and Enter on a [`Self::key_stop`]) runs, with the state asked for.
    pub fn on_toggle(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }

    /// Forgets the switch that was just clicked, so none animates when a page is drawn anew (a
    /// settings category opened). Another page's switch could have the same id.
    pub fn settle() {
        LAST_TOGGLE.set(None);
    }

    /// Just the drawing, for a row that takes the click and tells screen readers about the switch
    /// itself (the search panel's content search). `usable` false greys it.
    pub fn look(on: bool, usable: bool) -> Div {
        track(on, usable).bg(track_color(on, usable)).child(
            thumb()
                .ml(travel(if on { 1. } else { 0. }))
                .bg(thumb_color(on, usable)),
        )
    }
}

/// The track, without its fill.
fn track(on: bool, enabled: bool) -> Div {
    div()
        .flex_none()
        .w(theme::scaled_px(40.))
        .h(theme::scaled_px(20.))
        .flex()
        .items_center()
        .px(theme::scaled_px(3.))
        .rounded(theme::R_FULL)
        .border_1()
        .border_color(match (on, enabled) {
            (true, _) => theme::clear(),
            (false, true) => theme::line_strong(),
            (false, false) => theme::line(),
        })
}

/// The thumb, without its place and fill.
fn thumb() -> Div {
    div().size(theme::scaled_px(14.)).rounded(theme::R_FULL)
}

/// How far the thumb is from the left, `at` 0 (off) to 1 (on).
fn travel(at: f32) -> gpui::Pixels {
    theme::scaled_px(TRAVEL * at)
}

/// The track's fill. One that can't be used is gray, not a faded accent: under Mica a faded
/// track lets the desktop show through.
fn track_color(on: bool, enabled: bool) -> Rgba {
    match (on, enabled) {
        (true, true) => theme::signal(),
        (false, true) => theme::wash_strong(),
        (true, false) => theme::fill_disabled(),
        (false, false) => theme::wash(),
    }
}

fn thumb_color(on: bool, enabled: bool) -> Rgba {
    match (on, enabled) {
        (true, true) => theme::on_signal(),
        (false, true) => theme::text_muted(),
        (true, false) => theme::text_on_disabled(),
        (false, false) => theme::text_disabled(),
    }
}

/// `thumb` with an id, so it can darken while the switch (the `group`) is pressed.
fn pressable(thumb: Div, group: Option<SharedString>) -> Stateful<Div> {
    thumb.id("thumb").when_some(group, |d, group| {
        d.group_active(group, |s| s.bg(theme::text()))
    })
}

impl Styled for Switch {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for Switch {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            id,
            on,
            label,
            disabled,
            key_stop,
            claim,
            on_toggle,
            refine,
        } = self;
        let enabled = !disabled;
        let playing = LAST_TOGGLE.with_borrow(|last| {
            last.as_ref()
                .filter(|(last, _)| *last == id && motion::enabled())
                .map(|(_, serial)| *serial)
        });
        // Animation progress 0 to 1: on moves right (0 to 1), off moves left (1 to 0).
        let place = move |t: f32| if on { t } else { 1. - t };
        // Pressed, an off switch darkens its thumb (an on one deepens its track, below).
        let press = (enabled && !on).then(|| SharedString::from(format!("switch-{id}")));
        let thumb: AnyElement = match playing {
            Some(serial) => pressable(thumb(), press.clone())
                .with_animation(("switch-thumb", serial), motion::fast(), move |el, t| {
                    let at = place(t);
                    el.ml(travel(at)).bg(theme::blend(
                        thumb_color(false, enabled),
                        thumb_color(true, enabled),
                        at,
                    ))
                })
                .into_any_element(),
            None => pressable(thumb(), press.clone())
                .ml(travel(if on { 1. } else { 0. }))
                .bg(thumb_color(on, enabled))
                .into_any_element(),
        };
        let selector = id.to_string();
        let clicked = id.clone();
        let el = track(on, enabled)
            .id(id)
            .debug_selector(move || selector)
            .role(Role::Switch)
            .aria_toggled(a11y::toggled(on));
        // One node edit per element (see `a11y`): the row's name and the disabled state in one.
        let el = match label {
            Some(label) => el.a11y(Role::Switch, label).a11y_disabled(disabled),
            None => el.a11y_node(move |node| {
                a11y::name_from_scope(node);
                if disabled {
                    node.set_disabled();
                }
            }),
        };
        let mut el = el
            .when(key_stop && enabled, KeyStop::key_stop)
            .when(claim, StatefulInteractiveElement::aria_active_descendant)
            .child(thumb)
            .when(enabled, |d| {
                d.cursor_pointer()
                    .when_some(press, InteractiveElement::group)
                    // Only pressed: under the pointer the track keeps its color, so the fade of
                    // the switch just clicked (the pointer is still on it) shows.
                    .when(on, |d| d.active(|s| s.bg(theme::accent_pressed())))
                    .when_some(on_toggle, |d, handler| {
                    d.on_click(move |_, window, cx| {
                        let serial = LAST_TOGGLE
                            .with_borrow(|last| last.as_ref().map_or(0, |(_, serial)| serial + 1));
                        LAST_TOGGLE.set(Some((clicked.clone(), serial)));
                        handler(!on, window, cx);
                    })
                })
            });
        el.style().refine(&refine);
        match playing {
            Some(serial) => el
                .with_animation(("switch-track", serial), motion::fast(), move |el, t| {
                    el.bg(theme::blend(
                        track_color(false, enabled),
                        track_color(true, enabled),
                        place(t),
                    ))
                })
                .into_any_element(),
            None => el.bg(track_color(on, enabled)).into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{aria, click, open, tab_and_press};

    /// A settings row's switch, named by the row, that turns `on` to what it is asked for.
    fn row(on: &Rc<Cell<bool>>, disabled: bool) -> impl Fn() -> gpui::AnyElement + 'static {
        let on = Rc::clone(on);
        move || {
            let set = Rc::clone(&on);
            div()
                .child(crate::a11y::label_scope("Show hidden files".into()))
                .child(
                    Switch::new("hidden", on.get())
                        .disabled(disabled)
                        .key_stop()
                        .on_toggle(move |want, _, _| set.set(want)),
                )
                .child(crate::a11y::end_label_scope())
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_flips_it(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, row(&on, false));
        click(cx, "hidden");
        assert!(on.get());
        click(cx, "hidden");
        assert!(!on.get());
    }

    #[gpui::test]
    fn space_flips_a_key_stop(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, row(&on, false));
        tab_and_press(cx, "space");
        assert!(on.get());
    }

    #[gpui::test]
    fn a_disabled_switch_stays_as_it_is(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(true));
        let cx = open(cx, row(&on, true));
        click(cx, "hidden");
        tab_and_press(cx, "space");
        assert!(on.get());
    }

    #[gpui::test]
    fn screen_readers_read_the_row_title_and_the_state(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(true));
        let cx = open(cx, row(&on, false));
        let aria = aria(cx, "Show hidden files");
        assert!(aria.contains("\"role\": \"Switch\""), "{aria}");
        assert!(aria.contains("\"toggled\": \"True\""), "{aria}");
    }
}

}

pub mod toggle {
//! An icon button that stays pressed while its setting is on: the top bar's preview pane, split
//! view, synchronized browsing and compare buttons.

use gpui::{
    AnyView, App, Div, ElementId, SharedString, Stateful, StyleRefinement, Window, div, prelude::*,
    svg,
};

use super::{ToggleHandler, TooltipBuilder};
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::keynav::KeyStop;
use crate::theme;

/// An icon button that is off or on: a wash and the text color while on, a subtle icon while off
/// (a light wash under the pointer, the strong one while pressed). Screen readers read it as a
/// toggle button named `label`, with its state.
#[derive(IntoElement)]
#[must_use]
pub struct Toggle {
    id: ElementId,
    icon: Icon,
    label: SharedString,
    on: bool,
    disabled: bool,
    key_stop: bool,
    selector: Option<String>,
    handler: Option<ToggleHandler>,
    tooltip: Option<TooltipBuilder>,
    refine: StyleRefinement,
}

impl Toggle {
    /// A toggle showing `icon`, read as `label`, now `on` or off.
    pub fn new(
        id: impl Into<ElementId>,
        icon: Icon,
        label: impl Into<SharedString>,
        on: bool,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            on,
            disabled: false,
            key_stop: false,
            selector: None,
            handler: None,
            tooltip: None,
            refine: StyleRefinement::default(),
        }
    }

    /// Greyed out and inert: no hover, no click, not a Tab stop, and read as unavailable.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A stop of the page's Tab order ([`crate::keynav`]): Space and Enter toggle it.
    pub fn key_stop(mut self) -> Self {
        self.key_stop = true;
        self
    }

    /// The debug selector tests find it by, when it isn't the id.
    pub fn selector(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// What a click (or Space and Enter on a [`Self::key_stop`]) runs, with the state asked for.
    pub fn on_toggle(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.handler = Some(Box::new(handler));
        self
    }

    /// The tooltip shown while the pointer rests on it, built by the caller.
    pub fn tooltip(mut self, build: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.tooltip = Some(Box::new(build));
        self
    }

    /// The toggle as the `div` it draws, for what the app adds itself (a tooltip below it, a
    /// toolbar's key handling). A click handler added to it runs even while disabled.
    pub fn into_div(self) -> Stateful<Div> {
        let Self {
            id,
            icon,
            label,
            on,
            disabled,
            key_stop,
            selector,
            handler,
            tooltip,
            refine,
        } = self;
        let enabled = !disabled;
        let selector = selector.unwrap_or_else(|| id.to_string());
        let mut el = div()
            .id(id)
            .debug_selector(move || selector)
            .a11y_toggle(label, on)
            .a11y_disabled(disabled)
            .when(key_stop && enabled, KeyStop::key_stop)
            .h(theme::h_ctl_sm())
            .px(theme::s_6())
            .flex()
            .flex_none()
            .items_center()
            .rounded(theme::r_8())
            .when(on, |d| d.bg(theme::wash_strong()))
            .when(enabled, |d| {
                d.cursor_pointer()
                    // Pressed, it shows the wash it will keep once on.
                    .when(!on, |d| {
                        d.hover(|s| s.bg(theme::wash()))
                            .active(|s| s.bg(theme::wash_strong()))
                    })
                    .when_some(handler, |d, handler| {
                        d.on_click(move |_, window, cx| handler(!on, window, cx))
                    })
            })
            .child(
                svg()
                    .path(icon.path())
                    .flex_none()
                    .size(theme::icon())
                    .text_color(if disabled {
                        theme::text_disabled()
                    } else if on {
                        theme::text()
                    } else {
                        theme::text_subtle()
                    }),
            )
            .when_some(tooltip, |d, build| {
                d.tooltip(move |window, cx| build(window, cx))
            });
        el.style().refine(&refine);
        el
    }
}

impl Styled for Toggle {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.refine
    }
}

impl RenderOnce for Toggle {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.into_div()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::components::testing::{aria, click, open};

    /// A toggle that turns `on` to what it is asked for, unless `disabled`.
    fn toggle(on: &Rc<Cell<bool>>, disabled: bool) -> impl Fn() -> gpui::AnyElement + 'static {
        let on = Rc::clone(on);
        move || {
            let set = Rc::clone(&on);
            Toggle::new("split", Icon::Split, "Split view", on.get())
                .disabled(disabled)
                .on_toggle(move |want, _, _| set.set(want))
                .into_any_element()
        }
    }

    #[gpui::test]
    fn a_click_asks_for_the_other_state(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, toggle(&on, false));
        click(cx, "split");
        assert!(on.get());
        click(cx, "split");
        assert!(!on.get());
    }

    #[gpui::test]
    fn a_disabled_toggle_ignores_clicks(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(false));
        let cx = open(cx, toggle(&on, true));
        click(cx, "split");
        assert!(!on.get());
    }

    #[gpui::test]
    fn screen_readers_read_it_as_a_pressed_button(cx: &mut TestAppContext) {
        let on = Rc::new(Cell::new(true));
        let cx = open(cx, toggle(&on, false));
        let aria = aria(cx, "Split view");
        assert!(aria.contains("\"role\": \"Button\""), "{aria}");
        assert!(aria.contains("\"toggled\": \"True\""), "{aria}");
    }
}

}


pub use button::{Button, ButtonSize, ButtonVariant, uac_shield};
pub use card::Card;
pub use checkbox::{CheckState, Checkbox};
pub use dialog::{Dialog, DialogWidth, SnapToDefault, error_line, set_snap_to_default};
pub use dialog_buttons::DialogButtons;
pub use dropdown::{Dropdown, DropdownOption, dropdown_button, dropdown_divider};
pub use field::{field, field_frame, search_field, search_frame};
pub use icon_button::{IconButton, IconButtonSize};
pub use keycap::Keycap;
pub use link::Link;
pub use menu_row::MenuRow;
pub use segmented::{Segmented, segment, segment_radius};
pub use switch::Switch;
pub use toggle::Toggle;

use gpui::{AnyView, App, ClickEvent, Window};

/// What a control runs when it is clicked or pressed from the keyboard.
pub(crate) type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// What a control runs when it is turned on or off: the state asked for.
pub(crate) type ToggleHandler = Box<dyn Fn(bool, &mut Window, &mut App) + 'static>;

/// Builds a control's tooltip (the app's tooltip view: arke-ui has none of its own).
pub(crate) type TooltipBuilder = Box<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>;

/// A window that draws one control, for the components' tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::{
        AnyElement, Context, IntoElement, KeyUpEvent, Keystroke, Modifiers, ParentElement as _,
        PlatformInput, Render, Styled as _, TestAppContext, VisualTestContext, Window, div,
    };

    /// Draws what `build` makes, every frame, as the app's root view does: accessibility synced
    /// first.
    struct Host(Box<dyn Fn() -> AnyElement>);

    impl Render for Host {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            crate::a11y::sync(window);
            div().size_full().child((self.0)())
        }
    }

    /// Opens a window drawing `build`'s element.
    pub(crate) fn open(
        cx: &mut TestAppContext,
        build: impl Fn() -> AnyElement + 'static,
    ) -> &mut VisualTestContext {
        let (_, cx) = cx.add_window_view(|_, _| Host(Box::new(build)));
        redraw(cx);
        cx
    }

    /// Draws the window again, until nothing more changes.
    pub(crate) fn redraw(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
    }

    /// Clicks the middle of the element drawn with the debug selector `selector`.
    pub(crate) fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} should be drawn"));
        cx.simulate_click(bounds.center(), Modifiers::none());
        redraw(cx);
    }

    /// Tab to the next control, then press and release `key` on it: GPUI presses the focused
    /// control on the release of Space or Enter.
    pub(crate) fn tab_and_press(cx: &mut VisualTestContext, key: &'static str) {
        cx.update(crate::keynav::next);
        redraw(cx);
        cx.simulate_keystrokes(key);
        let keystroke = Keystroke::parse(key).unwrap();
        cx.update(|window, cx| {
            window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        });
        redraw(cx);
    }

    /// What a screen reader is told about the control named `label`: its `"aria"` part of the
    /// window's accessibility tree, as GPUI prints it.
    pub(crate) fn aria(cx: &mut VisualTestContext, label: &str) -> String {
        cx.simulate_a11y_activation();
        redraw(cx);
        let json = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("the tree is built once a screen reader is connected");
        let at = json
            .find(&format!("\"label\": \"{label}\""))
            .unwrap_or_else(|| panic!("no control named {label:?} in {json}"));
        let start = json[..at].rfind("\"aria\": {").unwrap();
        let end = at + json[at..].find('}').unwrap();
        json[start..end].to_owned()
    }

    /// Counts the times a handler ran.
    #[derive(Clone, Default)]
    pub(crate) struct Count(Rc<Cell<usize>>);

    impl Count {
        pub(crate) fn hit(&self) {
            self.0.set(self.0.get() + 1);
        }

        pub(crate) fn get(&self) -> usize {
            self.0.get()
        }
    }
}
