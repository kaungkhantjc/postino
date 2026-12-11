//! [`UrlBar`]: the method selector plus URL field joined in one bordered box.
//!
//! Variable chips in a single-line input need a fallback (see `docs/gpui-notes.md`): gpui-component's `Input`/`InputState` cannot style byte ranges (only its
//! multi-line, language-aware `Editor` can), so `UrlBar` renders a row of plain text and
//! [`VariableChip`] spans while the field is not focused, and swaps to a live `Input` bound to
//! the caller's own `Entity<InputState>` once it is. Wiring `UrlBar` into the real request
//! editor (creating that entity, subscribing to its change events, calling
//! `postino_runner::preview` on every edit) is the request editor's job; this component only renders and
//! forwards clicks.

use std::rc::Rc;
use telaio_ui::components::OpenOnClickExt as _;
use telaio_ui::components::input_halo;

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rust_i18n::t;

use postino_core::{KeyValue, Method, PathSpan, VariableSpan, path_spans};

use super::NeutralButtonExt;
use super::no_input_menu;
use super::variable_chip::VariableChip;
use super::variable_line::{RequestHistory, TextHandler, marker_children, variable_menu_area};
use crate::state::variable_hint::VariableContext;
use crate::theme::metrics::{RADIUS_MD, URL_BAR_HEIGHT};
use crate::theme::{PaletteExt, PostinoColors};

/// Line height of the focused URL `Input`, which is also the height of its selection highlight.
const URL_LINE_HEIGHT: f32 = 22.0;

/// The row that holds a focused URL or custom method `Input` inside its menu area. The area lays
/// its children out as blocks, where `h_full` does not fill the bar and the input's taller line
/// sits higher: the URL moved up on focus (#272). A flex row keeps it where the line of chips has
/// it.
fn url_input_row() -> Div {
    h_flex().size_full()
}

/// The standard methods offered by the selector, before the trailing "Custom..." entry.
const STANDARD_METHODS: [Method; 7] = [
    Method::Get,
    Method::Post,
    Method::Put,
    Method::Patch,
    Method::Delete,
    Method::Head,
    Method::Options,
];

/// The method selector joined to a URL field, with variable chips styled as
/// described in `docs/design-system.md`: `accent` for a defined `{{var}}`, `danger` with a wavy
/// underline for an unknown one.
#[derive(IntoElement)]
pub struct UrlBar {
    method: Method,
    text: SharedString,
    /// Every `{{ }}` marker in `text` (`postino_core::variable_spans`), for styling.
    spans: Vec<VariableSpan>,
    /// What each marker in `spans` resolves to: it decides the chip color and the tooltip.
    context: Rc<VariableContext>,
    /// The request's `::: path` parameters, used to highlight `:name` path segments.
    path_params: Vec<KeyValue>,
    input_state: Entity<InputState>,
    /// When set, replaces the method dropdown with a live `Input` bound to this entity, for typing
    /// a custom method token.
    editing_method: Option<Entity<InputState>>,
    on_method_change: Option<MethodHandler>,
    on_chip_click: Option<TextHandler>,
    on_path_chip_click: Option<TextHandler>,
    /// The request's undo state for the fields' menus, see [`variable_menu_area`].
    history: Option<RequestHistory>,
    /// Fired when the URL text changes. `UrlBar` is a `RenderOnce` (no `Context<Self>`), so it
    /// cannot subscribe to `input_state`'s own change events itself; the owning view would need
    /// to do that subscription and call this callback from there. The request editor (`views/request_editor.rs`)
    /// does not use this: it already subscribes to the URL `InputState` directly (as it
    /// does for its other inputs) to write edits back into the request, and recomputes the live
    /// variable preview from scratch on every render instead, which is simpler and gives the
    /// same result. Kept on the builder in case a future caller needs the narrower callback.
    #[allow(dead_code)] // no caller needs the narrower callback; see the comment above
    on_text_change: Option<TextHandler>,
    /// Called when Escape blurs the field (see [`Self::on_escape`]'s doc comment).
    on_escape: Option<VoidHandler>,
}

/// A method change handler, factored out because clippy's `type_complexity` flags the inline
/// form.
type MethodHandler = Rc<dyn Fn(Method, &mut Window, &mut App)>;
/// A handler with no payload (Escape), see [`MethodHandler`].
type VoidHandler = Rc<dyn Fn(&mut Window, &mut App)>;

impl UrlBar {
    /// A bar showing `method` and `text`, with `spans` (`postino_core::variable_spans(text)`)
    /// and `context` (how each marker resolves) driving chip colors and tooltips. `input_state`
    /// backs the live `Input` shown once the bar is focused.
    pub fn new(
        method: Method,
        text: impl Into<SharedString>,
        spans: Vec<VariableSpan>,
        context: Rc<VariableContext>,
        input_state: Entity<InputState>,
    ) -> Self {
        Self {
            method,
            text: text.into(),
            spans,
            context,
            path_params: Vec::new(),
            input_state,
            editing_method: None,
            on_method_change: None,
            on_chip_click: None,
            on_path_chip_click: None,
            history: None,
            on_text_change: None,
            on_escape: None,
        }
    }

    /// Replaces the method dropdown with a live `Input` bound to `input_state`, for typing a
    /// custom method token. `None` (the default) shows the normal dropdown.
    pub fn editing_method(mut self, input_state: Option<Entity<InputState>>) -> Self {
        self.editing_method = input_state;
        self
    }

    /// Sets the handler for picking a different method.
    pub fn on_method_change(
        mut self,
        handler: impl Fn(Method, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_method_change = Some(Rc::new(handler));
        self
    }

    /// Sets the request's `::: path` parameters for `:name` segment highlighting and tooltips.
    pub fn path_params(mut self, path_params: Vec<KeyValue>) -> Self {
        self.path_params = path_params;
        self
    }

    /// Sets the handler for clicking a variable chip, called with the variable's name.
    /// `views/request_editor.rs` only acts on a danger (undefined) chip, opening the Define
    /// dialog.
    pub fn on_chip_click(
        mut self,
        handler: impl Fn(String, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_chip_click = Some(Rc::new(handler));
        self
    }

    /// Sets the handler for clicking a `:name` path variable chip, called with the variable's
    /// name.
    pub fn on_path_chip_click(
        mut self,
        handler: impl Fn(String, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_path_chip_click = Some(Rc::new(handler));
        self
    }

    /// Makes the menus' Undo and Redo the request's, see [`variable_menu_area`].
    pub fn history(mut self, history: RequestHistory) -> Self {
        self.history = Some(history);
        self
    }

    /// Sets the URL text change handler (see the field's own doc comment for how it is
    /// actually invoked).
    #[allow(dead_code)] // no caller needs the narrower callback; see the field's doc comment
    pub fn on_text_change(
        mut self,
        handler: impl Fn(String, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_text_change = Some(Rc::new(handler));
        self
    }

    /// Sets the handler run when Escape blurs the field (GitHub #19): the caller is expected to
    /// move focus somewhere the app's own keyboard shortcuts still reach, since a plain
    /// `window.blur` leaves nothing focused and `AppView`'s `Ctrl ,`/`Ctrl S`/... `on_action`
    /// handlers only fire while a descendant of its own tracked focus is focused. Falls back to
    /// `window.blur` when unset (the components gallery's demo `UrlBar` has no `AppView` focus
    /// handle to return to).
    pub fn on_escape(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_escape = Some(Rc::new(handler));
        self
    }

    /// Renders the method selector: while [`Self::editing_method`] is set, a small live `Input`
    /// for typing a custom method token; otherwise the method's label in its own color, with a
    /// dropdown of the standard methods plus "Custom..." (which prefills the current custom
    /// token, if the method is already one, instead of always starting empty, so re-opening it
    /// edits rather than resets).
    fn render_method(&self, cx: &mut App) -> AnyElement {
        let palette = cx.palette();

        if let Some(input) = &self.editing_method {
            return h_flex()
                .h(px(URL_BAR_HEIGHT))
                .w(px(80.0))
                .flex_none()
                .items_center()
                .border_r_1()
                .border_color(palette.border)
                .child(
                    // Same sizing as the focused URL field, see `RenderOnce for UrlBar`.
                    variable_menu_area(
                        input,
                        self.context.clone(),
                        false,
                        None,
                        self.history.clone(),
                    )
                    .size_full()
                    .child(
                        url_input_row().child(
                            Input::new(input)
                                .context_menu(no_input_menu())
                                .h_full()
                                .px_2()
                                .py_0()
                                .line_height(px(URL_LINE_HEIGHT))
                                .bordered(false),
                        ),
                    ),
                )
                .into_any_element();
        }

        let mono_font = cx.theme().mono_font_family.clone();
        let color = palette.method_color(&self.method);
        let label = self.method.to_string();
        let handler = self.on_method_change.clone();
        let current_custom = match &self.method {
            Method::Custom(text) => text.clone(),
            _ => String::new(),
        };

        Button::new("url-bar-method")
            .neutral_ghost(cx, palette.fg_muted)
            .h(px(URL_BAR_HEIGHT))
            .px_3()
            .border_r_1()
            .border_color(palette.border)
            .dropdown_caret(true)
            .child(
                div()
                    .font_family(mono_font)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.0))
                    .text_color(color)
                    .child(label),
            )
            .open_on_click()
            .dropdown_menu(move |mut menu, _, _| {
                for method in STANDARD_METHODS {
                    let handler = handler.clone();
                    menu = menu.item(PopupMenuItem::new(method.to_string()).on_click(
                        move |_, window, cx| {
                            if let Some(handler) = &handler {
                                handler(method.clone(), window, cx);
                            }
                        },
                    ));
                }
                menu = menu.separator();
                let handler = handler.clone();
                let current_custom = current_custom.clone();
                menu = menu.item(
                    PopupMenuItem::new(t!("request.url_bar.custom_method")).on_click(
                        move |_, window, cx| {
                            if let Some(handler) = &handler {
                                handler(Method::Custom(current_custom.clone()), window, cx);
                            }
                        },
                    ),
                );
                menu
            })
            .into_any_element()
    }

    /// Renders the not-focused URL line: plain text segments and [`VariableChip`]s, each chip
    /// wrapped in its own clickable `div` (see this module's doc comment for why, instead of a
    /// single [`gpui::StyledText`] with highlight runs, which cannot carry a per-range click
    /// handler on its own). Clicking anywhere on the row focuses [`Self::input_state`] and moves
    /// the caret to the end, which swaps this line for the live `Input` on the next render. A
    /// chip whose handler acts on the click stops it before it reaches the row.
    fn render_line(&self, cx: &mut App) -> AnyElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let input_state = self.input_state.clone();
        let mut row = h_flex()
            .id("url-bar-line")
            .flex_1()
            .h_full()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .cursor_text()
            .font_family(mono_font)
            .text_size(px(12.5))
            .px_2()
            .on_click(move |_, window, cx| {
                // `character: u32::MAX` clamps to the line's actual length
                // (`gpui_kit::base::input::rope_ext`'s `position_to_offset`), so this reaches the
                // end of the URL without having to compute its UTF-16 length here.
                let end = gpui_kit::base::input::Position::new(0, u32::MAX);
                input_state.update(cx, |state, cx| state.set_cursor_position(end, window, cx));
            });
        let path_spans = path_spans(&self.text);
        if path_spans.is_empty() {
            row = row.children(marker_children(
                &SharedString::from("url-bar-chip"),
                &self.text,
                &self.spans,
                &self.context,
                false,
                self.on_chip_click.as_ref(),
            ));
        } else {
            let mut children = Vec::new();
            let mut cursor = 0;
            for path_span in &path_spans {
                if path_span.range.start > cursor {
                    children.extend(self.render_marker_slice(cursor, path_span.range.start));
                }
                children.push(self.render_path_chip(path_span));
                cursor = path_span.range.end;
            }
            if cursor < self.text.len() {
                children.extend(self.render_marker_slice(cursor, self.text.len()));
            }
            row = row.children(children);
        }
        row.into_any_element()
    }

    /// Renders `self.text[start..end]` with any `{{ }}` markers inside that slice.
    fn render_marker_slice(&self, start: usize, end: usize) -> Vec<AnyElement> {
        let slice_spans: Vec<VariableSpan> = self
            .spans
            .iter()
            .filter(|span| span.range.start >= start && span.range.end <= end)
            .map(|span| VariableSpan {
                range: (span.range.start - start)..(span.range.end - start),
                name: span.name.clone(),
                kind: span.kind,
            })
            .collect();
        let id = SharedString::from(format!("url-bar-chip-{start}"));
        marker_children(
            &id,
            &self.text[start..end],
            &slice_spans,
            &self.context,
            false,
            self.on_chip_click.as_ref(),
        )
    }

    /// Renders one `:name` path variable chip, highlighted in accent when it has a non-empty
    /// value and in danger otherwise.
    fn render_path_chip(&self, span: &PathSpan) -> AnyElement {
        let value = self
            .path_params
            .iter()
            .find(|entry| entry.enabled && entry.key == span.name && !entry.value.is_empty())
            .map(|entry| self.context.resolve_text(&entry.value));
        let defined = value.is_some();
        let label = self.text[span.range.clone()].to_string();
        let tooltip = SharedString::from(match value {
            Some(resolved) => {
                format!(
                    "{} = {resolved}\n{}",
                    span.name,
                    t!("request.path_variable.origin")
                )
            }
            None => format!("{label}\n{}", t!("request.path_variable.empty")),
        });
        let mut chip = div()
            .id(("url-bar-path-chip", span.range.start))
            .cursor_pointer()
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(VariableChip::new(label, defined));
        if let Some(handler) = &self.on_path_chip_click {
            let handler = handler.clone();
            let name = span.name.clone();
            chip = chip.on_click(move |_, window, cx| {
                cx.stop_propagation();
                handler(name.clone(), window, cx);
            });
        }
        chip.into_any_element()
    }
}

impl RenderOnce for UrlBar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let palette = cx.palette();
        let mono_font = cx.theme().mono_font_family.clone();
        // A field whose right-click menu is open keeps its selection focus and stays the field: the
        // menu is anchored to it and would close if the field turned back into its line of chips.
        let focused = {
            let state = self.input_state.read(cx);
            state.focus_handle(cx).is_focused(window) || state.has_selection_focus(window, cx)
        };

        let on_escape = self.on_escape.clone();
        let field: AnyElement = if focused {
            // Same mono family, size and horizontal padding as `render_line` below, so focusing
            // the field does not move or restyle the URL (GitHub #16 follow-up): `Input` defaults
            // to the UI sans font. `h_full` plus no vertical padding keeps the line inside the
            // bar's border (a fixed `URL_BAR_HEIGHT` overflowed it by the border's 2px and
            // clipped descenders), and the taller line height gives a selection some room above
            // and below the glyphs. Transparent, so the bar's own background shows through.
            variable_menu_area(
                &self.input_state,
                self.context.clone(),
                false,
                self.on_chip_click.clone(),
                self.history.clone(),
            )
            .h_full()
            .flex_1()
            .min_w_0()
            .child(
                url_input_row().child(
                    Input::new(&self.input_state)
                        .context_menu(no_input_menu())
                        .h_full()
                        .flex_1()
                        .px_2()
                        .py_0()
                        .line_height(px(URL_LINE_HEIGHT))
                        .bordered(false)
                        .bg(palette.raised.opacity(0.0))
                        .font_family(mono_font)
                        .text_size(px(12.5)),
                ),
            )
            .into_any_element()
        } else {
            self.render_line(cx)
        };

        h_flex()
            // An id keeps the hover state, so entering and leaving renders again.
            .id("url-bar")
            .h(px(URL_BAR_HEIGHT))
            .items_center()
            .rounded(px(RADIUS_MD))
            .border_1()
            // The `Input`'s own `Escape` handling only clears an in-progress selection or IME
            // composition and otherwise propagates (`gpui-base-0.6.6/src/input/base/state.rs`'s
            // `escape`); catching the propagated action here is what makes Escape blur the field
            // and swap back to the chip line, matching a plain click elsewhere. `on_escape`
            // (GitHub #19) moves focus back to the app's own tracked focus handle instead of a
            // plain `window.blur`, which left nothing focused and no keyboard shortcut reachable.
            .on_action::<gpui_kit::base::input::Escape>(move |_, window, cx| match &on_escape {
                Some(handler) => handler(window, cx),
                None => window.blur(cx),
            })
            // The "Contrast" inputs of telaio's `HoverInput`: `border_strong` at rest,
            // `border_hover` under the pointer, `accent` and the focus halo when focused.
            .border_color(if focused {
                palette.accent
            } else {
                palette.border_strong
            })
            .when(!focused, |bar| {
                let border_hover = palette.border_hover;
                bar.hover(move |style| style.border_color(border_hover))
            })
            .when(focused, |bar| bar.shadow(input_halo(palette.focus_halo)))
            .bg(palette.raised)
            .overflow_hidden()
            .child(self.render_method(cx))
            .child(field)
    }
}
