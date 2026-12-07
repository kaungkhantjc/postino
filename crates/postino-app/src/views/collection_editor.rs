//! The Collection Settings editor tab (`TabKind::Collection`): edits a subfolder's
//! `.collection.postino` file across five sub-tabs (Headers, Variables, Auth, Pre-request,
//! Post-response).
//!
//! Input entities are rebuilt only when the tab's shape changes ([`CollectionBuildKey`]), never on
//! keystrokes or idle frames.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use postino_core::{ApiKeyLocation, Auth, CollectionSettings, KeyValue};
use rust_i18n::t;
use telaio_editor::{EditorDisplay, EditorEvent, EditorState, EditorView, Language, line_entries};
use telaio_ui::components::ScrollbarOverlay;

use crate::state::auth_edit::{self, AuthField, AuthKind};
use crate::state::collection_edit::{
    self, CollectionEditTab, CollectionTab, resolve_inherited_auth,
};
use crate::state::script_completion::ScriptKind;
use crate::state::script_heuristics;
use crate::state::variable_hint::VariableContext;
use crate::state::workspace_log::log_workspace_error;
use crate::theme::PaletteExt;
use crate::theme::metrics::{AUTH_FORM_MAX_WIDTH, AUTH_LABEL_WIDTH, RADIUS_MD};
use crate::views::components::{
    HoverInput, IconButton, KeyValueRow, KeyValueTable, NeutralButtonExt, PrimaryButton,
    SecondaryButton, SegmentedControl, SegmentedItem, UnderlineTabItem, UnderlineTabs,
};
use crate::views::script_completion::{ScriptCompletionData, script_items, script_trigger};

const MASK_TOGGLE_SIZE: f32 = 20.0;

use super::request_editor::render_boxed_editor;
use super::root::AppView;

/// Which key-value list in the collection editor a row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollectionRowKind {
    Headers,
    Vars,
}

/// Which script editor in the collection editor an input belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollectionScriptKind {
    Pre,
    Post,
}

/// Shape key deciding when [`CollectionEditorEntities`] must be rebuilt.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CollectionBuildKey {
    tab_id: String,
    headers_len: usize,
    vars_len: usize,
    auth_kind: AuthKind,
}

impl CollectionBuildKey {
    fn of(tab_id: &str, settings: &CollectionSettings) -> Self {
        Self {
            tab_id: tab_id.to_string(),
            headers_len: settings.headers.len(),
            vars_len: settings.vars.len(),
            auth_kind: AuthKind::of(&settings.auth),
        }
    }
}

/// Live `gpui` entities for the active Collection Settings tab.
#[derive(Default)]
pub(crate) struct CollectionEditorEntities {
    built_for: Option<CollectionBuildKey>,
    headers: Vec<(Entity<InputState>, Entity<InputState>)>,
    vars: Vec<(Entity<InputState>, Entity<InputState>)>,
    auth: Vec<(AuthField, Entity<InputState>)>,
    pre_editor: Option<Entity<EditorView>>,
    post_editor: Option<Entity<EditorView>>,
    variable_context: Rc<VariableContext>,
    script_completion: Rc<RefCell<ScriptCompletionData>>,
    scroll: ScrollHandle,
}

impl CollectionEditorEntities {
    /// Drops cached entities so the next render rebuilds them from state.
    pub(crate) fn invalidate(&mut self) {
        self.built_for = None;
    }
}

impl AppView {
    /// Opens the Collection Settings tab for `folder_id`, or activates it if already open.
    pub(crate) fn open_collection_tab(&mut self, folder_id: String, cx: &mut Context<Self>) {
        if folder_id.is_empty() {
            return;
        }
        let tab_id = collection_edit::tab_id(&folder_id);
        if let Some(index) = self.state.tabs.index_of(&tab_id) {
            self.state.tabs.set_active(index);
            cx.notify();
            return;
        }
        let Some(workspace) = self.state.workspace.as_ref() else {
            return;
        };
        match workspace.load_collection(&folder_id) {
            Ok(settings) => {
                self.state
                    .tabs
                    .open_collection(CollectionEditTab::new(folder_id, settings));
                self.collection_editor.invalidate();
                self.workspace_error = None;
            }
            Err(error) => {
                log_workspace_error(&format!("open collection {folder_id}"), &error);
                self.workspace_error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// Saves the collection settings tab at `index` to disk, updating the in-memory cache.
    pub(crate) fn save_collection_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some((folder_id, settings)) = self
            .state
            .tabs
            .get(index)
            .and_then(|tab| tab.collection())
            .map(|edit| (edit.folder_id.clone(), edit.settings.clone()))
        else {
            return;
        };
        let Some(workspace) = self.state.workspace.as_mut() else {
            return;
        };
        match workspace.save_collection(&folder_id, &settings) {
            Ok(()) => {
                log::debug!("saved collection settings for {folder_id}");
                self.state.update_cached_collection(&folder_id, settings);
                self.state.tabs.mark_saved(index);
                self.workspace_error = None;
                self.refresh_tree(cx);
            }
            Err(error) => {
                log_workspace_error(&format!("save collection {folder_id}"), &error);
                self.workspace_error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// Applies `edit` to the open collection tab `tab_id`, updating its dirty flag.
    fn edit_collection_tab(
        &mut self,
        tab_id: &str,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut CollectionEditTab),
    ) {
        let Some(index) = self.state.tabs.index_of(tab_id) else {
            return;
        };
        let Some(tab) = self.state.tabs.get_mut(index) else {
            return;
        };
        let Some(collection) = tab.collection_mut() else {
            return;
        };
        edit(collection);
        let dirty = collection.is_dirty();
        tab.dirty = dirty;
        cx.notify();
    }

    /// Flips secret masking for the active collection tab's Auth inputs.
    fn toggle_collection_auth_secrets(
        &mut self,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.state.tabs.index_of(tab_id) else {
            return;
        };
        let Some(tab) = self.state.tabs.get_mut(index) else {
            return;
        };
        tab.show_auth_secrets = !tab.show_auth_secrets;
        let masked = !tab.show_auth_secrets;
        for (field, input) in &self.collection_editor.auth {
            if field.is_secret() {
                input.update(cx, |state, cx| state.set_masked(masked, window, cx));
            }
        }
        cx.notify();
    }

    /// Ensures `self.collection_editor` matches the active collection tab's shape.
    fn sync_collection_editor(
        &mut self,
        tab_id: &str,
        settings: &CollectionSettings,
        show_secrets: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = CollectionBuildKey::of(tab_id, settings);
        if self.collection_editor.built_for.as_ref() == Some(&key) {
            return;
        }
        let tab_changed = self
            .collection_editor
            .built_for
            .as_ref()
            .is_none_or(|prev| prev.tab_id != key.tab_id);

        if tab_changed
            || self
                .collection_editor
                .built_for
                .as_ref()
                .is_none_or(|prev| prev.headers_len != key.headers_len)
        {
            self.collection_editor.headers = build_kv_rows(
                tab_id,
                CollectionRowKind::Headers,
                &settings.headers,
                window,
                cx,
            );
        }
        if tab_changed
            || self
                .collection_editor
                .built_for
                .as_ref()
                .is_none_or(|prev| prev.vars_len != key.vars_len)
        {
            self.collection_editor.vars =
                build_kv_rows(tab_id, CollectionRowKind::Vars, &settings.vars, window, cx);
        }
        if tab_changed
            || self
                .collection_editor
                .built_for
                .as_ref()
                .is_none_or(|prev| prev.auth_kind != key.auth_kind)
        {
            self.collection_editor.auth =
                build_auth_inputs(tab_id, &settings.auth, show_secrets, window, cx);
        }
        if tab_changed || self.collection_editor.pre_editor.is_none() {
            self.collection_editor.pre_editor = Some(build_script_editor(
                tab_id,
                CollectionScriptKind::Pre,
                &settings.pre_script,
                &self.collection_editor.script_completion,
                cx,
            ));
        }
        if tab_changed || self.collection_editor.post_editor.is_none() {
            self.collection_editor.post_editor = Some(build_script_editor(
                tab_id,
                CollectionScriptKind::Post,
                &settings.post_script,
                &self.collection_editor.script_completion,
                cx,
            ));
        }
        self.collection_editor.built_for = Some(key);
    }

    /// Renders the active `TabKind::Collection` editor tab.
    pub(crate) fn render_collection_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((tab_id, tab_index, dirty, show_secrets, edit)) =
            self.state.tabs.active_index().and_then(|ix| {
                let tab = self.state.tabs.get(ix)?;
                let edit = tab.collection()?.clone();
                Some((tab.id.clone(), ix, tab.dirty, tab.show_auth_secrets, edit))
            })
        else {
            return div().into_any_element();
        };
        self.sync_collection_editor(&tab_id, &edit.settings, show_secrets, window, cx);
        self.sync_collection_script_completion(&edit);

        let palette = cx.palette();
        let weak = cx.weak_entity();
        let save_weak = weak.clone();
        let revert_weak = weak.clone();
        let revert_tab_id = tab_id.clone();

        let header = h_flex()
            .items_center()
            .justify_between()
            .px(px(16.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(palette.border)
            .child(
                v_flex()
                    .gap(px(2.0))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::FolderCog)
                                    .small()
                                    .text_color(palette.accent_text),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.fg)
                                    .child(collection_edit::tab_label(&edit.folder_id)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.fg_subtle)
                            .child(collection_edit::status_path(&edit.folder_id)),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(dirty, |row| {
                        row.child(
                            SecondaryButton::new("collection-revert", t!("collection.revert"))
                                .on_click(move |_, _, cx| {
                                    let _ = revert_weak.update(cx, |view, cx| {
                                        view.edit_collection_tab(&revert_tab_id, cx, |col| {
                                            col.revert();
                                        });
                                        view.collection_editor.invalidate();
                                    });
                                }),
                        )
                    })
                    .child(
                        PrimaryButton::new("collection-save", t!("common.save"))
                            .disabled(!dirty)
                            .on_click(move |_, _, cx| {
                                let _ = save_weak.update(cx, |view, cx| {
                                    view.save_collection_tab(tab_index, cx);
                                });
                            }),
                    ),
            );

        let enabled_headers = edit.settings.headers.iter().filter(|r| r.enabled).count();
        let enabled_vars = edit.settings.vars.iter().filter(|r| r.enabled).count();
        let mut tab_bar = UnderlineTabs::new("collection-subtabs");
        for subtab in CollectionTab::ALL {
            let select_weak = weak.clone();
            let tab_id_owned = tab_id.clone();
            let mut item =
                UnderlineTabItem::new(subtab.label()).selected(subtab == edit.active_tab);
            match subtab {
                CollectionTab::Headers if enabled_headers > 0 => {
                    item = item.count(enabled_headers.to_string());
                }
                CollectionTab::Vars if enabled_vars > 0 => {
                    item = item.count(enabled_vars.to_string());
                }
                _ => {}
            }
            item = item.on_click(move |_, cx| {
                let _ = select_weak.update(cx, |view, cx| {
                    view.edit_collection_tab(&tab_id_owned, cx, |col| {
                        col.active_tab = subtab;
                    });
                });
            });
            tab_bar = tab_bar.item(item);
        }

        let body = match edit.active_tab {
            CollectionTab::Headers => self.render_collection_kv(
                &tab_id,
                CollectionRowKind::Headers,
                &edit.settings.headers,
                &self.collection_editor.headers,
                cx,
            ),
            CollectionTab::Vars => self.render_collection_kv(
                &tab_id,
                CollectionRowKind::Vars,
                &edit.settings.vars,
                &self.collection_editor.vars,
                cx,
            ),
            CollectionTab::Auth => self.render_collection_auth(&tab_id, &edit, show_secrets, cx),
            CollectionTab::PreScript => render_boxed_editor(&self.collection_editor.pre_editor, cx),
            CollectionTab::PostScript => {
                render_boxed_editor(&self.collection_editor.post_editor, cx)
            }
        };

        let is_script_tab = matches!(
            edit.active_tab,
            CollectionTab::PreScript | CollectionTab::PostScript
        );
        let content_area = if is_script_tab {
            div()
                .flex_1()
                .min_h_0()
                .p_2()
                .child(body)
                .into_any_element()
        } else {
            let scroll = self.collection_editor.scroll.clone();
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .id("collection-editor-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        .p_2()
                        .child(body),
                )
                .child(ScrollbarOverlay::new(&scroll))
                .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(palette.bg)
            .child(header)
            .child(div().px(px(14.0)).child(tab_bar))
            .child(content_area)
            .into_any_element()
    }

    /// Renders the Headers or Vars key-value table of a collection tab.
    fn render_collection_kv(
        &self,
        tab_id: &str,
        kind: CollectionRowKind,
        rows: &[KeyValue],
        inputs: &[(Entity<InputState>, Entity<InputState>)],
        cx: &Context<Self>,
    ) -> AnyElement {
        let weak = cx.weak_entity();
        let mut table = KeyValueTable::new(("collection-kv", kind as u8 as usize));
        for (index, (row, (key_input, value_input))) in rows.iter().zip(inputs.iter()).enumerate() {
            let toggle_weak = weak.clone();
            let toggle_tab = tab_id.to_string();
            let remove_weak = weak.clone();
            let remove_tab = tab_id.to_string();
            let key_el = HoverInput::new(
                ("col-kv-key", (kind as u8 as usize) * 10000 + index),
                key_input,
                Input::new(key_input).small().bordered(true),
            )
            .into_any_element();
            let value_el = HoverInput::new(
                ("col-kv-val", (kind as u8 as usize) * 10000 + index),
                value_input,
                Input::new(value_input).small().bordered(true),
            )
            .into_any_element();
            table = table.row(
                KeyValueRow::with_elements(key_el, value_el)
                    .enabled(row.enabled)
                    .on_toggle(move |enabled, _, cx| {
                        let _ = toggle_weak.update(cx, |view, cx| {
                            view.edit_collection_tab(&toggle_tab, cx, |col| {
                                let list = collection_rows_mut(&mut col.settings, kind);
                                if let Some(entry) = list.get_mut(index) {
                                    entry.enabled = enabled;
                                }
                            });
                        });
                    })
                    .on_delete(move |_, cx| {
                        let _ = remove_weak.update(cx, |view, cx| {
                            view.edit_collection_tab(&remove_tab, cx, |col| {
                                let list = collection_rows_mut(&mut col.settings, kind);
                                if index < list.len() {
                                    list.remove(index);
                                }
                            });
                        });
                    }),
            );
        }

        let add_weak = weak;
        let add_tab = tab_id.to_string();
        let add_label = match kind {
            CollectionRowKind::Headers => t!("collection.headers.add"),
            CollectionRowKind::Vars => t!("collection.vars.add"),
        };
        table = table.add_label(add_label).on_add(move |_, cx| {
            let _ = add_weak.update(cx, |view, cx| {
                view.edit_collection_tab(&add_tab, cx, |col| {
                    collection_rows_mut(&mut col.settings, kind).push(KeyValue::default());
                });
            });
        });
        table.into_any_element()
    }

    /// Renders the Auth sub-tab of a collection tab.
    fn render_collection_auth(
        &self,
        tab_id: &str,
        edit: &CollectionEditTab,
        show_secrets: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let weak = cx.weak_entity();
        let palette = cx.palette();
        let current_kind = AuthKind::of(&edit.settings.auth);

        let mut type_selector = SegmentedControl::new("collection-auth-type");
        for kind in AuthKind::ALL {
            let select_weak = weak.clone();
            let tab_id_owned = tab_id.to_string();
            type_selector = type_selector.item(
                SegmentedItem::new(kind.label())
                    .selected(kind == current_kind)
                    .on_click(move |_, cx| {
                        let _ = select_weak.update(cx, |view, cx| {
                            if let Some(ix) = view.state.tabs.index_of(&tab_id_owned)
                                && let Some(tab) = view.state.tabs.get_mut(ix)
                            {
                                tab.set_auth_kind(kind);
                                cx.notify();
                            }
                        });
                    }),
            );
        }

        let label = |text: String| {
            div()
                .w(px(AUTH_LABEL_WIDTH))
                .flex_shrink_0()
                .text_color(palette.fg_muted)
                .child(text)
        };
        let row = |text: String, field: AnyElement| {
            h_flex()
                .gap_3()
                .items_center()
                .child(label(text))
                .child(div().flex_1().min_w_0().child(field))
        };

        let mut content = v_flex().gap_2();
        match current_kind {
            AuthKind::Inherit => {
                let parent_chain = self.state.collection_chain(&edit.folder_id);
                let summary = inherited_auth_summary(&parent_chain);
                content = content.child(
                    div()
                        .p_3()
                        .rounded(px(RADIUS_MD))
                        .bg(palette.surface)
                        .border_1()
                        .border_color(palette.border)
                        .text_sm()
                        .text_color(palette.fg_muted)
                        .child(summary),
                );
            }
            AuthKind::None => {
                content = content.child(
                    div()
                        .p_2()
                        .text_center()
                        .text_color(palette.fg_muted)
                        .child(t!("collection.auth.none_hint")),
                );
            }
            AuthKind::OAuth2 => {
                let current_profile = match &edit.settings.auth {
                    Auth::OAuth2 { profile, .. } => profile.clone(),
                    _ => String::new(),
                };
                let profiles = self.state.oauth_profiles.clone();
                let picker_label = if current_profile.is_empty() {
                    t!("oauth.choose_profile").into_owned()
                } else {
                    current_profile.clone()
                };
                let picker_weak = weak.clone();
                let picker_tab = tab_id.to_string();
                let picker = Button::new("collection-oauth-profile")
                    .neutral_bordered(cx, palette.raised, palette.border_strong, palette.fg)
                    .small()
                    .label(picker_label)
                    .dropdown_menu(move |mut menu, _window, _cx| {
                        for profile in profiles.iter() {
                            let name = profile.name.clone();
                            let w = picker_weak.clone();
                            let tid = picker_tab.clone();
                            menu = menu.item(PopupMenuItem::new(name.clone()).on_click(
                                move |_, _, cx| {
                                    let _ = w.update(cx, |view, cx| {
                                        view.edit_collection_tab(&tid, cx, |col| {
                                            auth_edit::set_oauth_profile(
                                                &mut col.settings.auth,
                                                &name,
                                            );
                                        });
                                    });
                                },
                            ));
                        }
                        menu
                    });
                content = content.child(row(
                    t!("oauth.profile").into_owned(),
                    h_flex().child(picker).into_any_element(),
                ));
                for (field, input) in &self.collection_editor.auth {
                    let el = HoverInput::new(
                        format!("col-auth-oauth-{field:?}"),
                        input,
                        Input::new(input).small().bordered(true),
                    )
                    .into_any_element();
                    content = content.child(row(field.label(), el));
                }
            }
            AuthKind::Basic | AuthKind::Bearer | AuthKind::ApiKey => {
                for (field, input) in &self.collection_editor.auth {
                    let mut field_input = Input::new(input).small().bordered(true);
                    if field.is_secret() {
                        let (icon, tooltip) = if show_secrets {
                            (IconName::EyeOff, t!("request.auth.hide_secret"))
                        } else {
                            (IconName::Eye, t!("request.auth.show_secret"))
                        };
                        let toggle_weak = weak.clone();
                        let toggle_tab_id = tab_id.to_string();
                        field_input = field_input.suffix(
                            IconButton::new(format!("col-auth-{field:?}-mask"), icon)
                                .box_size(MASK_TOGGLE_SIZE)
                                .tooltip(tooltip.into_owned())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    let _ = toggle_weak.update(cx, |view, cx| {
                                        view.toggle_collection_auth_secrets(
                                            &toggle_tab_id,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        );
                    }
                    let el = HoverInput::new(format!("col-auth-{field:?}"), input, field_input)
                        .into_any_element();
                    content = content.child(row(field.label(), el));
                }
                if let Auth::ApiKey { location, .. } = &edit.settings.auth {
                    let mut selector = SegmentedControl::new("collection-apikey-location");
                    for (option, text) in [
                        (ApiKeyLocation::Header, t!("request.auth.in_header")),
                        (ApiKeyLocation::Query, t!("request.auth.in_query")),
                    ] {
                        let select_weak = weak.clone();
                        let tab_id_owned = tab_id.to_string();
                        selector = selector.item(
                            SegmentedItem::new(text.into_owned())
                                .selected(option == *location)
                                .on_click(move |_, cx| {
                                    let _ = select_weak.update(cx, |view, cx| {
                                        view.edit_collection_tab(&tab_id_owned, cx, |col| {
                                            auth_edit::set_api_key_location(
                                                &mut col.settings.auth,
                                                option,
                                            );
                                        });
                                    });
                                }),
                        );
                    }
                    content = content.child(row(
                        t!("request.auth.add_to").into_owned(),
                        h_flex().child(selector).into_any_element(),
                    ));
                }
            }
        }

        h_flex()
            .w_full()
            .justify_center()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(AUTH_FORM_MAX_WIDTH))
                    .gap_2()
                    .child(h_flex().justify_center().py(px(8.0)).child(type_selector))
                    .child(content),
            )
            .into_any_element()
    }

    /// Refreshes [`ScriptCompletionData`] for the collection's Pre-request and Post-response
    /// editors with the active environment, session overrides, ancestor + live collection
    /// variables, `vars.set()` names, and the most recent JSON response shape under this folder.
    fn sync_collection_script_completion(&mut self, edit: &CollectionEditTab) {
        let environment = self.active_environment();
        let chain = self.state.collection_chain(&edit.folder_id);
        let mut script_names = script_heuristics::vars_set_names(&edit.settings.pre_script);
        for (_, ancestor) in &chain {
            script_names.extend(script_heuristics::vars_set_names(&ancestor.pre_script));
        }
        let mut collection_vars = self.state.collection_vars_for(&edit.folder_id);
        for entry in edit.settings.vars.iter().filter(|entry| entry.enabled) {
            match collection_vars
                .iter_mut()
                .find(|existing| existing.key == entry.key)
            {
                Some(existing) => existing.value.clone_from(&entry.value),
                None => collection_vars.push(entry.clone()),
            }
        }
        let context = VariableContext::new(
            self.state.active_environment.clone(),
            &environment.variables,
            self.state.session_env.as_slice(),
            script_names,
        )
        .with_collection_vars(collection_vars);
        if *self.collection_editor.variable_context != context {
            self.collection_editor.variable_context = Rc::new(context);
        }

        let folder_prefix = format!("{}/", edit.folder_id);
        let latest_shape = self
            .response_shapes
            .iter()
            .filter(|(req_id, _)| req_id.starts_with(&folder_prefix))
            .max_by_key(|(req_id, _)| self.responses.get(*req_id).map(|res| res.finished_at))
            .map(|(_, shape)| shape.clone());

        let mut data = self.collection_editor.script_completion.borrow_mut();
        data.variables = self.collection_editor.variable_context.clone();
        data.response = latest_shape;
    }
}

/// Human-readable summary of what `Auth::Inherit` resolves to for a given ancestor chain.
pub(crate) fn inherited_auth_summary(chain: &[(String, CollectionSettings)]) -> String {
    match resolve_inherited_auth(chain) {
        Some((folder_id, auth)) => {
            let folder_name = folder_id.rsplit('/').next().unwrap_or(folder_id);
            let auth_name = AuthKind::of(auth).label();
            t!(
                "request.auth.inherited_from",
                folder = folder_name,
                auth = auth_name
            )
            .into_owned()
        }
        None => t!("request.auth.inherited_none").into_owned(),
    }
}

fn collection_rows_mut(
    settings: &mut CollectionSettings,
    kind: CollectionRowKind,
) -> &mut Vec<KeyValue> {
    match kind {
        CollectionRowKind::Headers => &mut settings.headers,
        CollectionRowKind::Vars => &mut settings.vars,
    }
}

fn build_kv_rows(
    tab_id: &str,
    kind: CollectionRowKind,
    rows: &[KeyValue],
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Vec<(Entity<InputState>, Entity<InputState>)> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let key = cx.new(|cx| InputState::new(window, cx).placeholder(t!("request.kv.key")));
            key.update(cx, |state, cx| state.set_value(row.key.clone(), window, cx));
            {
                let tid = tab_id.to_string();
                cx.subscribe(&key, move |view, entity, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = entity.read(cx).value().to_string();
                        view.edit_collection_tab(&tid, cx, |col| {
                            if let Some(entry) =
                                collection_rows_mut(&mut col.settings, kind).get_mut(index)
                            {
                                entry.key = text;
                            }
                        });
                    }
                })
                .detach();
            }

            let value = cx.new(|cx| InputState::new(window, cx).placeholder(t!("common.value")));
            value.update(cx, |state, cx| {
                state.set_value(row.value.clone(), window, cx);
            });
            {
                let tid = tab_id.to_string();
                cx.subscribe(&value, move |view, entity, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = entity.read(cx).value().to_string();
                        view.edit_collection_tab(&tid, cx, |col| {
                            if let Some(entry) =
                                collection_rows_mut(&mut col.settings, kind).get_mut(index)
                            {
                                entry.value = text;
                            }
                        });
                    }
                })
                .detach();
            }

            (key, value)
        })
        .collect()
}

fn build_auth_inputs(
    tab_id: &str,
    auth: &Auth,
    show_secrets: bool,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Vec<(AuthField, Entity<InputState>)> {
    AuthKind::of(auth)
        .fields()
        .iter()
        .copied()
        .map(|field| {
            let input =
                cx.new(|cx| InputState::new(window, cx).masked(field.is_secret() && !show_secrets));
            let initial = auth_edit::field_value(auth, field).to_string();
            input.update(cx, |state, cx| state.set_value(initial, window, cx));
            let tid = tab_id.to_string();
            cx.subscribe(&input, move |view, entity, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = entity.read(cx).value().to_string();
                    view.edit_collection_tab(&tid, cx, |col| {
                        auth_edit::set_field(&mut col.settings.auth, field, text);
                    });
                }
            })
            .detach();
            (field, input)
        })
        .collect()
}

fn build_script_editor(
    tab_id: &str,
    kind: CollectionScriptKind,
    initial: &str,
    completion_data: &Rc<RefCell<ScriptCompletionData>>,
    cx: &mut Context<AppView>,
) -> Entity<EditorView> {
    let script_kind = match kind {
        CollectionScriptKind::Pre => ScriptKind::Pre,
        CollectionScriptKind::Post => ScriptKind::Post,
    };
    let initial = initial.to_string();
    let data = completion_data.clone();
    let editor = cx.new(|cx| {
        let state = EditorState::with_text(&initial, Language::JavaScript);
        let mut view = EditorView::new(state, cx);
        view.set_display(
            EditorDisplay {
                minimap: false,
                ..EditorDisplay::default()
            },
            cx,
        );
        view.set_context_menu(|entries, edit, _, _| entries.section(line_entries(edit)));
        view.set_completion(
            move |text, offset, explicit, _| {
                script_items(script_kind, &data.borrow(), text, offset, explicit)
            },
            script_trigger,
        );
        view
    });
    let tid = tab_id.to_string();
    cx.subscribe(&editor, move |view, entity, _: &EditorEvent, cx| {
        let text = entity.read(cx).text();
        view.edit_collection_tab(&tid, cx, |col| match kind {
            CollectionScriptKind::Pre => col.settings.pre_script = text,
            CollectionScriptKind::Post => col.settings.post_script = text,
        });
    })
    .detach();
    editor
}
