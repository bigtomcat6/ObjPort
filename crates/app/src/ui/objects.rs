// SPDX-License-Identifier: Apache-2.0
//! Object table and the folder/ favourites/ fragments centre pages.

use std::rc::Rc;

use gpui::{
    div, prelude::*, px, uniform_list, ClickEvent, Div, ExternalPaths, InteractiveElement,
    SharedString, Window,
};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::tooltip::Tooltip;
use gpui_component::{h_flex, v_flex};

use crate::browser_state::{FolderId, InspectorRestoreState, ObjectRow, RowId};
use crate::ui::shell::ObjPortApp;
use crate::ui::theme::{
    hairline, ShellColors, OBJECT_CLASS_COLUMN, OBJECT_MODIFIED_COLUMN, OBJECT_SIZE_COLUMN,
    PANEL_HEADER_HEIGHT, RADIUS, RADIUS_SMALL, ROW_HEIGHT,
};
use crate::ui::widgets::{action_button, dash, pill, truncating};
use crate::{tr, Locale};
use objport_core::browser::RestoreState as CoreRestore;

use super::inspector::{effective_restore_state, expiry_parts, local_utc_offset};
use super::strings::restore_label;

struct ObjectViewport {
    shell: gpui::WeakEntity<ObjPortApp>,
    tab: Option<crate::browser_state::TabId>,
    filter: String,
}

impl gpui::UniformListDecoration for ObjectViewport {
    fn compute(
        &self,
        visible: std::ops::Range<usize>,
        _: gpui::Bounds<gpui::Pixels>,
        _: gpui::Point<gpui::Pixels>,
        _: gpui::Pixels,
        _: usize,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> gpui::AnyElement {
        let (shell, tab, filter) = (self.shell.clone(), self.tab, self.filter.clone());
        window.defer(cx, move |_, cx| {
            let _ = shell.update(cx, |this, cx| {
                if this.browser.active_tab() == tab && this.browser.filter() == filter {
                    this.schedule_visible_heads(visible, cx);
                }
            });
        });
        div().into_any_element()
    }
}

impl ObjPortApp {
    pub(crate) fn render_center(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        if self.show_fragments {
            return self.render_fragments(window, cx).into_any_element();
        }
        if self.favorites_view {
            return self.render_favorites(window, cx).into_any_element();
        }
        self.render_objects(window, cx).into_any_element()
    }

    pub(crate) fn render_objects(
        &mut self,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let rows = self.browser.rows();
        let active_folder = self.browser.active_folder().cloned();
        let loading = self
            .browser
            .active_tab()
            .and_then(|tab| self.browser.tabs().into_iter().find(|view| view.id == tab))
            .is_some_and(|tab| tab.loading);
        let tab_error = self
            .browser
            .active_tab()
            .and_then(|tab| self.browser.tabs().into_iter().find(|view| view.id == tab))
            .and_then(|tab| tab.error);
        let filter = self.filter_input.clone();
        let weak = cx.entity().downgrade();
        let selected = self.browser.selection_count();
        let now = crate::ui::strings::unix_now();
        let selection_can_restore = selection_has_restorable_row(&rows, now);
        let has_provider = active_folder
            .as_ref()
            .and_then(|folder| self.browse_for(folder.bucket()))
            .is_some();
        let can_new_folder = has_provider;
        let can_delete = has_provider && selected > 0;
        let can_restore = has_provider && selection_can_restore;
        let can_change = has_provider && selected > 0;
        let can_copy = active_folder.is_some();
        let count = rows.len();
        let has_more = active_folder
            .as_ref()
            .is_some_and(|folder| self.browser.folder_has_more(folder));
        let row_list = Rc::new(rows);
        let list_rows = row_list.clone();
        let _filter_placeholder = tr(locale, "objects.filter");

        v_flex()
            .id("center-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(colors.bg)
            .child(
                h_flex()
                    .px(px(12.0))
                    .py(px(8.0))
                    .gap(px(6.0))
                    .flex_wrap()
                    .child(
                        action_button(
                            "objects-new-folder",
                            "icons/folder.svg",
                            tr(locale, "objects.newFolder"),
                            can_new_folder,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                if can_new_folder {
                                    this.begin_new_folder(cx);
                                    cx.notify();
                                }
                            },
                        )),
                    )
                    .child(
                        action_button(
                            "objects-delete",
                            "icons/trash.svg",
                            tr(locale, "objects.delete"),
                            can_delete,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                if can_delete {
                                    this.begin_delete_selection(cx);
                                }
                            },
                        )),
                    )
                    .child(
                        action_button(
                            "objects-restore",
                            "icons/restore.svg",
                            tr(locale, "objects.restore"),
                            can_restore,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                if can_restore {
                                    this.begin_restore_selection(cx);
                                }
                            },
                        )),
                    )
                    .child(
                        action_button(
                            "objects-class",
                            "icons/transfer.svg",
                            tr(locale, "objects.changeClass"),
                            can_change,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                this.begin_change_class(window, cx);
                            },
                        )),
                    )
                    .child(
                        action_button(
                            "objects-copy",
                            "icons/link.svg",
                            tr(locale, "objects.copyPath"),
                            can_copy,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                if let Some(folder) = this.browser.active_folder() {
                                    let paths =
                                        copy_paths(folder, this.browser.selected_rows().iter());
                                    this.copy_text(cx, paths);
                                    cx.notify();
                                }
                            },
                        )),
                    )
                    .child(div().flex_1())
                    .when(selected > 0, |this| {
                        this.child(
                            div()
                                .h(px(30.0))
                                .flex()
                                .items_center()
                                .text_size(px(12.0))
                                .text_color(colors.accent)
                                .child(format!("{} {}", selected, tr(locale, "objects.selected"))),
                        )
                    })
                    .child(
                        h_flex()
                            .w(px(200.0))
                            .h(px(30.0))
                            .px(px(8.0))
                            .gap(px(6.0))
                            .rounded(px(RADIUS))
                            .border(hairline())
                            .border_color(colors.input_border)
                            .bg(colors.input)
                            .text_color(colors.muted)
                            .child(
                                gpui::svg()
                                    .path("icons/filter.svg")
                                    .flex_none()
                                    .size(px(14.0))
                                    .text_color(colors.muted),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&filter)
                                        .appearance(false)
                                        .h(px(26.0))
                                        .text_size(px(12.0)),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .when(active_folder.is_none(), |this| {
                        this.child(self.render_center_empty(
                            tr(locale, "objects.noTab").to_owned(),
                            Some(tr(locale, "objects.emptyHint").to_owned()),
                            colors,
                            cx,
                            false,
                        ))
                    })
                    .when_some(tab_error.clone(), |this, failure| {
                        let text = crate::ui::chrome::listing_failure_text(locale, &failure);
                        this.child(self.render_center_error(text, colors, cx))
                    })
                    .when(
                        tab_error.is_none() && active_folder.is_some() && loading && count == 0,
                        |this| this.child(self.render_center_loading(colors)),
                    )
                    .when(
                        tab_error.is_none() && active_folder.is_some() && !loading && count == 0,
                        |this| {
                            let (title, hint) = empty_folder_text(locale, self.browser.filter());
                            this.child(self.render_center_empty(
                                title.to_owned(),
                                hint.map(str::to_owned),
                                colors,
                                cx,
                                has_more,
                            ))
                        },
                    )
                    .when(count > 0, |this| {
                        this.child(
                            v_flex()
                                .size_full()
                                .child(self.render_object_header(colors))
                                .child(
                                    uniform_list(
                                        "object-rows",
                                        count,
                                        move |range, _window, _cx| {
                                            let colors = colors;
                                            range
                                                .map(|index| {
                                                    render_object_row(
                                                        &list_rows[index],
                                                        index,
                                                        weak.clone(),
                                                        colors,
                                                        locale,
                                                    )
                                                })
                                                .collect::<Vec<_>>()
                                        },
                                    )
                                    .track_scroll(self.object_scroll.clone())
                                    .with_decoration(ObjectViewport {
                                        shell: cx.entity().downgrade(),
                                        tab: self.browser.active_tab(),
                                        filter: self.browser.filter().to_owned(),
                                    })
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .on_drop::<ExternalPaths>(cx.listener(
                                        |this: &mut ObjPortApp,
                                         paths: &ExternalPaths,
                                         window,
                                         cx| {
                                            this.handle_file_drop(paths, window, cx);
                                        },
                                    )),
                                ),
                        )
                    }),
            )
            .when(count > 0 && has_more, |this| {
                this.child(
                    div()
                        .id("objects-load-more")
                        .h(px(30.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_t(hairline())
                        .border_color(colors.border)
                        .text_size(px(12.0))
                        .text_color(colors.accent)
                        .cursor_pointer()
                        .child(tr(locale, "objects.loadMore"))
                        .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                            this.load_more_objects(cx);
                        })),
                )
            })
            .when(self.demo_notice.is_some(), |this| {
                this.child(
                    div()
                        .h(px(20.0))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .border_t(hairline())
                        .border_color(colors.border)
                        .text_size(px(10.0))
                        .text_color(colors.muted)
                        .child(self.demo_notice.clone().unwrap_or_default()),
                )
            })
    }

    fn render_object_header(&self, colors: ShellColors) -> impl IntoElement {
        let locale = self.locale;
        object_row_layout()
            .h(px(30.0))
            .bg(colors.head)
            .border_b(hairline())
            .border_color(colors.border)
            .text_size(px(12.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(colors.muted)
            .child(object_name_cell(
                div().flex_none().size(px(16.0)),
                tr(locale, "objects.name"),
            ))
            .child(
                object_column(OBJECT_SIZE_COLUMN)
                    .truncate()
                    .child(tr(locale, "objects.size")),
            )
            .child(
                object_class_column()
                    .truncate()
                    .child(tr(locale, "objects.class")),
            )
            .child(
                object_column(OBJECT_MODIFIED_COLUMN)
                    .truncate()
                    .child(tr(locale, "objects.modified")),
            )
    }

    fn render_center_message(
        &mut self,
        message: String,
        hint: Option<String>,
        colors: ShellColors,
    ) -> Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(
                v_flex()
                    .items_center()
                    .gap(px(8.0))
                    .max_w(px(420.0))
                    .text_center()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(message),
                    )
                    .when_some(hint, |this, hint| {
                        this.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(colors.muted)
                                .child(hint),
                        )
                    }),
            )
    }

    fn render_center_empty(
        &mut self,
        message: String,
        hint: Option<String>,
        colors: ShellColors,
        cx: &mut gpui::Context<Self>,
        has_more: bool,
    ) -> Div {
        let has_connection = self
            .browser
            .tree_rows()
            .iter()
            .any(|row| matches!(row.id, crate::browser_state::TreeNodeId::Connection(_)));
        let mut view = self.render_center_message(message, hint, colors);
        if has_more {
            view = view.child(
                div()
                    .id("objects-empty-load-more")
                    .mt(px(6.0))
                    .h(px(28.0))
                    .px(px(12.0))
                    .rounded(px(RADIUS_SMALL))
                    .border_1()
                    .border_color(colors.button_border)
                    .bg(colors.button)
                    .text_size(px(12.0))
                    .text_color(colors.accent)
                    .cursor_pointer()
                    .child(tr(self.locale, "objects.loadMore"))
                    .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                        this.load_more_objects(cx);
                    })),
            );
        }
        if !has_connection {
            let connect = div().mt(px(6.0)).child(
                div()
                    .id("empty-connect")
                    .h(px(30.0))
                    .px(px(14.0))
                    .rounded(px(RADIUS))
                    .bg(colors.accent)
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(gpui::white())
                    .cursor_pointer()
                    .child(tr(self.locale, "toolbar.connect"))
                    .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                        this.connect_first(cx);
                    })),
            );
            view = view.child(connect);
        }
        view
    }

    fn render_center_error(
        &mut self,
        error: String,
        colors: ShellColors,
        cx: &mut gpui::Context<Self>,
    ) -> Div {
        self.render_center_message(
            tr(self.locale, "objects.error").to_owned(),
            Some(error),
            colors,
        )
        .child(
            div()
                .mt(px(10.0))
                .id("objects-retry")
                .h(px(30.0))
                .px(px(14.0))
                .rounded(px(RADIUS))
                .border_1()
                .border_color(colors.button_border)
                .bg(colors.button)
                .text_size(px(13.0))
                .text_color(colors.text)
                .cursor_pointer()
                .child(tr(self.locale, "objects.retry"))
                .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                    this.retry_tab(cx);
                })),
        )
    }

    fn render_center_loading(&mut self, colors: ShellColors) -> impl IntoElement {
        let _ = self;
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(
                gpui::svg()
                    .path("icons/loader.svg")
                    .flex_none()
                    .size(px(16.0))
                    .text_color(colors.muted),
            )
            .child(tr(self.locale, "objects.loading"))
    }

    pub(crate) fn render_fragments(
        &mut self,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let rows = self.fragments.rows.clone();
        v_flex()
            .id("fragments-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(colors.bg)
            .child(
                h_flex()
                    .h(px(PANEL_HEADER_HEIGHT))
                    .px(px(12.0))
                    .gap(px(8.0))
                    .border_b(hairline())
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(tr(locale, "tree.fragments")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(format!(
                                "{} {}",
                                rows.len(),
                                tr(locale, "objects.objectCount")
                            )),
                    )
                    .child(
                        action_button(
                            "fragments-refresh",
                            "icons/refresh.svg",
                            tr(locale, "menu.refresh"),
                            true,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _, _, cx| {
                                this.refresh_fragments(cx);
                            },
                        )),
                    ),
            )
            .when(self.fragments.loading, |this| {
                this.child(
                    div()
                        .p(px(24.0))
                        .text_size(px(12.0))
                        .text_color(colors.muted)
                        .child(tr(locale, "objects.loading")),
                )
            })
            .when_some(self.fragments.error.clone(), |this, error| {
                this.child(
                    div()
                        .p(px(24.0))
                        .text_size(px(12.0))
                        .text_color(colors.error)
                        .child(error),
                )
            })
            .when(
                !self.fragments.loading && self.fragments.error.is_none(),
                |this| {
                    this.child(
                        div()
                            .id("fragments-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .when(rows.is_empty(), |this| {
                                this.child(
                                    div()
                                        .p(px(24.0))
                                        .text_size(px(12.0))
                                        .text_color(colors.muted)
                                        .child(tr(locale, "panel.emptyTransfers")),
                                )
                            })
                            .children(rows.into_iter().map(|row| {
                                let weak = cx.entity().downgrade();
                                h_flex()
                                    .h(px(34.0))
                                    .px(px(12.0))
                                    .gap(px(12.0))
                                    .items_center()
                                    .border_b(hairline())
                                    .border_color(colors.row_border)
                                    .text_size(px(12.0))
                                    .child(truncating(row.key.clone()))
                                    .child(
                                        div()
                                            .w(px(120.0))
                                            .flex_none()
                                            .text_color(colors.muted)
                                            .child(row.upload_id.clone()),
                                    )
                                    .child(
                                        div()
                                            .w(px(120.0))
                                            .flex_none()
                                            .text_color(colors.muted)
                                            .child(
                                                row.class.clone().unwrap_or_else(|| "—".to_owned()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w(px(150.0))
                                            .flex_none()
                                            .text_color(colors.muted)
                                            .child(
                                                row.initiated
                                                    .clone()
                                                    .unwrap_or_else(|| "—".to_owned()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w(px(90.0))
                                            .flex_none()
                                            .text_color(colors.muted)
                                            .child(match (row.parts, row.bytes) {
                                                (Some(parts), Some(bytes)) => format!(
                                                    "{parts} · {}",
                                                    crate::ui::strings::bytes(bytes)
                                                ),
                                                (Some(parts), None) => parts.to_string(),
                                                (None, Some(bytes)) => {
                                                    crate::ui::strings::bytes(bytes)
                                                }
                                                (None, None) => "—".to_owned(),
                                            }),
                                    )
                                    .child(div().flex_1())
                                    .child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "abort-fragment:{}",
                                                row.upload_id.clone()
                                            )))
                                            .h(px(24.0))
                                            .px(px(8.0))
                                            .rounded(px(RADIUS_SMALL))
                                            .text_color(colors.error)
                                            .cursor_pointer()
                                            .hover(|style| style.bg(colors.crumb_hover))
                                            .child(tr(locale, "menu.deleteSelection"))
                                            .on_click(move |_, _, cx| {
                                                if let Some(this) = weak.upgrade() {
                                                    this.update(cx, |this, cx| {
                                                        this.abort_fragment(row.clone(), cx);
                                                    });
                                                }
                                            }),
                                    )
                            })),
                    )
                },
            )
    }

    pub(crate) fn render_favorites(
        &mut self,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let favorites: Vec<_> = self
            .connections
            .favorites()
            .iter()
            .map(|favorite| {
                let connection = self
                    .connections
                    .connection(&favorite.connection_id)
                    .map(|connection| connection.label.clone())
                    .unwrap_or_else(|| favorite.connection_id.as_str().to_owned());
                (
                    favorite.connection_id.as_str().to_owned(),
                    favorite.bucket.clone(),
                    favorite.prefix.clone(),
                    connection,
                )
            })
            .collect();
        let count = favorites.len();
        v_flex()
            .id("favorites-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(colors.bg)
            .child(
                h_flex()
                    .h(px(PANEL_HEADER_HEIGHT))
                    .px(px(12.0))
                    .gap(px(8.0))
                    .border_b(hairline())
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(tr(locale, "tree.favorites")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(crate::ui::strings::count(count)),
                    ),
            )
            .child(
                div()
                    .id("favorites-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(favorites.is_empty(), |this| {
                        this.child(
                            div()
                                .p(px(24.0))
                                .text_size(px(12.0))
                                .text_color(colors.muted)
                                .child(tr(locale, "crumb.noSiblings")),
                        )
                    })
                    .children(
                        favorites
                            .into_iter()
                            .map(|(connection, bucket, prefix, label)| {
                                let weak = cx.entity().downgrade();
                                let bucket_display = bucket.clone();
                                let prefix_display = prefix.clone();
                                div()
                                    .id(SharedString::from(format!(
                                        "favorite:{connection}:{bucket}:{prefix}"
                                    )))
                                    .flex()
                                    .items_center()
                                    .h(px(34.0))
                                    .px(px(12.0))
                                    .gap(px(10.0))
                                    .border_b(hairline())
                                    .border_color(colors.row_border)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.crumb_hover))
                                    .on_click(move |_, _, cx| {
                                        if let Some(this) = weak.upgrade() {
                                            this.update(cx, |this, cx| {
                                                this.open_favorite(
                                                    &connection,
                                                    &bucket,
                                                    &prefix,
                                                    cx,
                                                );
                                            });
                                        }
                                    })
                                    .child(
                                        gpui::svg()
                                            .path("icons/star.svg")
                                            .flex_none()
                                            .size(px(14.0))
                                            .text_color(colors.folder_stroke),
                                    )
                                    .child(div().w(px(160.0)).flex_none().truncate().child(label))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(colors.text)
                                            .child(format!("{bucket_display}/{prefix_display}")),
                                    )
                            }),
                    ),
            )
    }

    pub(crate) fn refresh_fragments(&mut self, cx: &mut gpui::Context<Self>) {
        self.fragments.loaded = false;
        self.fragments.rows.clear();
        self.load_fragments(cx);
        cx.notify();
    }
}

fn object_row_layout() -> Div {
    h_flex().w_full().min_w_0().px(px(12.0)).gap(px(12.0))
}

fn object_name_cell(icon: impl IntoElement, name: impl Into<SharedString>) -> Div {
    h_flex()
        .flex_1()
        .min_w(px(48.0))
        .gap(px(8.0))
        .child(icon)
        .child(truncating(name).flex_1())
}

fn object_column(width: f32) -> Div {
    div().w(px(width)).min_w_0().flex_shrink().overflow_hidden()
}

fn object_class_column() -> Div {
    object_column(OBJECT_CLASS_COLUMN).flex_shrink_0()
}

fn empty_folder_text(locale: Locale, filter: &str) -> (&'static str, Option<&'static str>) {
    if filter.is_empty() {
        (tr(locale, "objects.empty"), None)
    } else {
        (
            tr(locale, "objects.emptyFiltered"),
            Some(tr(locale, "objects.emptyFilterHint")),
        )
    }
}

pub(super) fn copy_reference(bucket: &str, key: &str) -> String {
    // Keep the OSS key verbatim, including a leading slash if present.
    crate::ui::strings::object_reference(bucket, "") + key
}

fn copy_paths<'a>(folder: &FolderId, selection: impl Iterator<Item = &'a RowId>) -> String {
    let bucket = folder.bucket().name();
    let paths = selection
        .map(|row| match row {
            RowId::Object(key) | RowId::Folder(key) => copy_reference(bucket, key),
        })
        .collect::<Vec<_>>();
    if paths.is_empty() {
        copy_reference(bucket, folder.prefix())
    } else {
        paths.join("\n")
    }
}

fn render_object_row(
    row: &ObjectRow,
    index: usize,
    weak: gpui::WeakEntity<ObjPortApp>,
    colors: ShellColors,
    locale: Locale,
) -> impl IntoElement {
    let row_id = row.id.clone();
    let folder = row.folder.clone();
    let selected = row.selected;
    let name = row.name.clone();
    let size = row
        .size
        .map(crate::ui::strings::bytes)
        .unwrap_or_else(|| "—".to_owned());
    let modified = row.last_modified.clone().unwrap_or_else(|| "—".to_owned());
    let class = row.storage_class;
    let restore = row.restore.as_ref();
    let click_weak = weak.clone();
    let menu_weak = weak.clone();
    let row_for_menu = row.clone();
    let selected_bg = if selected {
        colors.row_selection
    } else {
        colors.bg
    };
    let hover_bg = if selected {
        colors.row_selection
    } else {
        colors.crumb_hover
    };
    let file = row.object_key.is_some();

    object_row_layout()
        .id(gpui::SharedString::from(format!(
            "object-row:{}:{index}",
            row.id
                .as_object_key()
                .or_else(|| row.id.as_folder_prefix())
                .unwrap_or_default(),
        )))
        .h(px(ROW_HEIGHT))
        .border_b(hairline())
        .border_color(colors.row_border)
        .bg(selected_bg)
        .text_size(px(13.0))
        .text_color(colors.text)
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(move |event: &ClickEvent, _, cx| {
            if let Some(this) = click_weak.upgrade() {
                this.update(cx, |this, cx| {
                    if event.click_count() >= 2 {
                        if let Some(folder) = folder.clone() {
                            this.activate_folder(folder, cx);
                            return;
                        }
                    }
                    this.select_object_row(&row_id, event, cx);
                });
            }
        })
        .context_menu(move |menu, _window, _cx| {
            object_menu(menu, menu_weak.clone(), &row_for_menu, locale, colors)
        })
        .child(object_name_cell(
            gpui::svg()
                .path(if row.folder.is_some() {
                    "icons/folder.svg"
                } else {
                    "icons/file.svg"
                })
                .flex_none()
                .size(px(16.0))
                .text_color(if row.folder.is_some() {
                    colors.folder_stroke
                } else {
                    colors.muted
                }),
            if row.folder.is_some() {
                format!("{name}/")
            } else {
                name
            },
        ))
        .child(
            object_column(OBJECT_SIZE_COLUMN)
                .truncate()
                .text_color(colors.muted)
                .text_size(px(12.0))
                .child(size),
        )
        .child(
            object_class_column()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .items_start()
                .when_some(class, |this, class| {
                    this.child(class_pill(class, locale, colors))
                })
                .when(class.is_none(), |this| this.child(dash(colors)))
                .when_some(restore.filter(|_| file), |this, restore| {
                    this.child(restore_note(restore, locale, colors))
                }),
        )
        .child(
            object_column(OBJECT_MODIFIED_COLUMN)
                .truncate()
                .text_color(colors.muted)
                .text_size(px(12.0))
                .child(modified),
        )
}

fn class_pill(
    class: objport_core::StorageClass,
    locale: Locale,
    colors: ShellColors,
) -> impl IntoElement {
    match class {
        objport_core::StorageClass::Standard => pill(
            crate::ui::strings::class_label(locale, class),
            colors.std_bg,
            colors.std_text,
        ),
        objport_core::StorageClass::Ia => pill(
            crate::ui::strings::class_label(locale, class),
            colors.std_bg,
            colors.std_text,
        ),
        objport_core::StorageClass::Archive
        | objport_core::StorageClass::ColdArchive
        | objport_core::StorageClass::DeepColdArchive => pill(
            crate::ui::strings::class_label(locale, class),
            colors.deep_bg,
            colors.deep_text,
        ),
    }
}

fn row_restore_text(
    restore: &CoreRestore,
    locale: Locale,
    now: i64,
    offset_at: impl FnOnce(i64) -> Option<i64>,
) -> (InspectorRestoreState, String, Option<String>) {
    let effective = effective_row_restore(Some(restore), now);
    let label = restore_label(locale, &effective);
    let (text, tooltip) = match restore {
        CoreRestore::Ready { expiry } => match expiry_parts(expiry, locale, now, offset_at) {
            Some((date, remaining))
                if matches!(effective, InspectorRestoreState::Restored { .. }) =>
            {
                (
                    format!("{label} · {remaining}"),
                    Some(format!("{label} · {date} · {remaining}")),
                )
            }
            // Retain the lapsed expiry without an active Restored label.
            Some((date, remaining)) => (label.to_owned(), Some(format!("{date} · {remaining}"))),
            None => (label.to_owned(), Some(expiry.clone())),
        },
        _ => (label.to_owned(), None),
    };
    (effective, text, tooltip)
}

fn restore_note(restore: &CoreRestore, locale: Locale, colors: ShellColors) -> impl IntoElement {
    let (state, text, tooltip) = row_restore_text(
        restore,
        locale,
        crate::ui::strings::unix_now(),
        local_utc_offset,
    );
    let color = match state {
        InspectorRestoreState::InProgress => colors.warn,
        InspectorRestoreState::Restored { .. } => colors.ok,
        _ => colors.muted,
    };
    div()
        .id("restore-expiry")
        .whitespace_nowrap()
        .text_size(px(10.0))
        .text_color(color)
        .child(text)
        .when_some(tooltip, |this, tooltip| {
            this.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        })
}

fn object_menu(
    menu: PopupMenu,
    weak: gpui::WeakEntity<ObjPortApp>,
    row: &ObjectRow,
    locale: Locale,
    colors: ShellColors,
) -> PopupMenu {
    let key = row.object_key.as_ref().map(|key| key.as_str().to_owned());
    let folder = row.folder.clone();
    let bucket_name = row.bucket.name().to_owned();
    let folder_row_id = row.id.clone();
    let file_row_id = row.id.clone();
    let mut menu = menu.min_w(px(190.0));
    if let Some(folder) = folder {
        let target = folder.clone();
        let copy_path = copy_reference(&bucket_name, folder.prefix());
        menu = menu
            .item(PopupMenuItem::new(tr(locale, "menu.openFolder")).on_click({
                let weak = weak.clone();
                move |_, _, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.activate_folder(target.clone(), cx);
                        });
                    }
                }
            }))
            .item(PopupMenuItem::new(tr(locale, "menu.newFolder")).on_click({
                let weak = weak.clone();
                move |_, _, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.begin_new_folder(cx);
                            cx.notify();
                        });
                    }
                }
            }))
            .separator()
            .item(PopupMenuItem::new(tr(locale, "menu.copyPath")).on_click({
                let weak = weak.clone();
                move |_, _, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.copy_text(cx, copy_path.clone());
                            cx.notify();
                        });
                    }
                }
            }))
            .separator()
            .item(
                PopupMenuItem::new(tr(locale, "menu.deleteSelection")).on_click({
                    let weak = weak.clone();
                    let folder_row_id = folder_row_id.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.select_row_by_id(&folder_row_id);
                                this.begin_delete_selection(cx);
                            });
                        }
                    }
                }),
            );
    } else if let Some(key) = key {
        let download_key = key.clone();
        let copy_path = copy_reference(&bucket_name, &key);
        menu = menu
            .item(PopupMenuItem::new(tr(locale, "menu.download")).on_click({
                let weak = weak.clone();
                let file_row_id = file_row_id.clone();
                move |_, window, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.select_row_by_id(&file_row_id);
                            this.download_selection(window, cx);
                        });
                    }
                }
            }))
            .item(PopupMenuItem::new(tr(locale, "menu.restore")).on_click({
                let weak = weak.clone();
                let file_row_id = file_row_id.clone();
                move |_, _, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.select_row_by_id(&file_row_id);
                            this.begin_restore_selection(cx);
                        });
                    }
                }
            }))
            .item(
                PopupMenuItem::new(tr(locale, "menu.changeClass")).on_click({
                    let weak = weak.clone();
                    let file_row_id = file_row_id.clone();
                    move |_, window, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.select_row_by_id(&file_row_id);
                                this.begin_change_class(window, cx);
                            });
                        }
                    }
                }),
            )
            .separator()
            .item(PopupMenuItem::new(tr(locale, "menu.copyPath")).on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            this.copy_text(cx, copy_path.clone());
                            cx.notify();
                        });
                    }
                }
            }))
            .item(
                PopupMenuItem::new(tr(locale, "menu.addFavorite")).on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.toggle_favorite_current(cx);
                                cx.notify();
                            });
                        }
                    }
                }),
            )
            .separator()
            .item(
                PopupMenuItem::new(tr(locale, "menu.deleteSelection")).on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.select_row_by_id(&RowId::Object(download_key.clone()));
                                this.begin_delete_selection(cx);
                            });
                        }
                    }
                }),
            );
    }
    let _ = colors;
    menu
}

/// Whether the current selection has any row the Restore toolbar action may
/// target. An archive row whose cached `Ready` expiry has passed is included
/// again; a future or unknown expiry stays blocked exactly as before.
fn selection_has_restorable_row(rows: &[ObjectRow], now: i64) -> bool {
    rows.iter().any(|row| {
        row.selected
            && (row.folder.is_some()
                || (row.storage_class.is_some_and(is_archive_class)
                    && !matches!(
                        effective_row_restore(row.restore.as_ref(), now),
                        InspectorRestoreState::Restored { .. }
                    )))
    })
}

fn is_archive_class(class: objport_core::StorageClass) -> bool {
    matches!(
        class,
        objport_core::StorageClass::Archive
            | objport_core::StorageClass::ColdArchive
            | objport_core::StorageClass::DeepColdArchive
    )
}

/// The row's restore state after applying the same expiry rule as the
/// inspector. A provider `Ready` copy whose parsed expiry has passed is
/// effectively `Unrestored`, so the row/gate offers Restore again. An unknown
/// or malformed expiry stays `Restored` because it cannot prove the copy is
/// gone.
fn effective_row_restore(restore: Option<&CoreRestore>, now: i64) -> InspectorRestoreState {
    let reported = match restore {
        Some(CoreRestore::Pending) => InspectorRestoreState::InProgress,
        Some(CoreRestore::Ready { expiry }) => InspectorRestoreState::Restored {
            expiry: expiry.clone(),
        },
        Some(CoreRestore::Unrestored) | None => InspectorRestoreState::Unrestored,
    };
    effective_restore_state(reported, now)
}

impl ObjPortApp {
    pub(crate) fn select_row_by_id(&mut self, row: &RowId) {
        self.browser
            .select_row(row, crate::browser_state::SelectMode::Replace);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_state::{BucketId, ConnectionId};

    #[test]
    fn empty_folder_only_suggests_clearing_an_active_prefix() {
        for locale in [Locale::En, Locale::Zh] {
            assert_eq!(
                empty_folder_text(locale, ""),
                (tr(locale, "objects.empty"), None)
            );
            assert_eq!(
                empty_folder_text(locale, "unmatched"),
                (
                    tr(locale, "objects.emptyFiltered"),
                    Some(tr(locale, "objects.emptyFilterHint")),
                )
            );
        }
    }

    #[test]
    fn copy_path_uses_selected_rows_or_the_current_directory() {
        let bucket = BucketId::new(ConnectionId::new("demo"), "test-bucket", "oss-cn-hangzhou");
        let folder = FolderId::new(bucket, "drafts/");
        assert_eq!(copy_paths(&folder, [].iter()), "oss://test-bucket/drafts/");
        let selection = [
            RowId::Object("drafts/a b.txt".into()),
            RowId::Folder("drafts/b/".into()),
        ];
        assert_eq!(
            copy_paths(&folder, selection.iter()),
            "oss://test-bucket/drafts/a b.txt\noss://test-bucket/drafts/b/"
        );
        assert_eq!(
            copy_reference("test-bucket", "/leading.txt"),
            "oss://test-bucket//leading.txt"
        );
    }

    #[test]
    fn object_row_restore_text_shows_all_three_states_in_both_locales() {
        let expiry = CoreRestore::Ready {
            expiry: "Wed, 09 Dec 2026 18:00:00 GMT".into(),
        };
        let now = 1_796_839_200 - 86_401;
        for (locale, unrestored, restoring, restored, hover) in [
            (
                Locale::En,
                "Not restored",
                "Restoring",
                "Restored · 2 days left",
                "Restored · 2026-12-10 02:00 · 2 days left",
            ),
            (
                Locale::Zh,
                "未解冻",
                "解冻中",
                "已解冻 · 剩余 2 天",
                "已解冻 · 2026-12-10 02:00 · 剩余 2 天",
            ),
        ] {
            for (state, label, tooltip) in [
                (&CoreRestore::Unrestored, unrestored, None),
                (&CoreRestore::Pending, restoring, None),
                (&expiry, restored, Some(hover)),
            ] {
                let (_, text, hover) = row_restore_text(state, locale, now, |_| Some(8 * 3600));
                assert_eq!(text, label);
                assert_eq!(hover.as_deref(), tooltip);
            }
        }
    }

    #[test]
    fn object_row_restore_text_keeps_expired_and_unparseable_expiry_distinct() {
        let now = 1_796_839_200;
        let expired = CoreRestore::Ready {
            expiry: "2026-12-09T18:00:00Z".into(),
        };
        let unknown = CoreRestore::Ready {
            expiry: "not a date".into(),
        };
        let (_, text, hover) = row_restore_text(&expired, Locale::En, now, |_| Some(8 * 3600));
        assert_eq!(text, "Not restored");
        assert_eq!(hover.as_deref(), Some("2026-12-10 02:00 · Expired"));
        let (_, text, hover) = row_restore_text(&unknown, Locale::En, now, |_| Some(8 * 3600));
        assert_eq!(text, "Restored");
        assert_eq!(hover.as_deref(), Some("not a date"));
    }

    #[test]
    fn expired_cached_restore_rows_are_effectively_unrestored() {
        let now = 1_797_000_000; // About 2026-12-11 UTC.
        let expired = CoreRestore::Ready {
            expiry: "2026-12-09T18:00:00Z".into(),
        };
        assert_eq!(
            effective_row_restore(Some(&expired), now),
            InspectorRestoreState::Unrestored,
            "a known past expiry re-enables Restore instead of blocking it"
        );
        let active = CoreRestore::Ready {
            expiry: "2026-12-20T18:00:00Z".into(),
        };
        assert!(matches!(
            effective_row_restore(Some(&active), now),
            InspectorRestoreState::Restored { .. }
        ));
        let unknown = CoreRestore::Ready {
            expiry: "provider did not send an HTTP-date".into(),
        };
        assert!(
            matches!(
                effective_row_restore(Some(&unknown), now),
                InspectorRestoreState::Restored { .. }
            ),
            "unknown or malformed expiry keeps the provider state"
        );
        assert_eq!(
            effective_row_restore(Some(&CoreRestore::Pending), now),
            InspectorRestoreState::InProgress
        );
        assert_eq!(
            effective_row_restore(None, now),
            InspectorRestoreState::Unrestored
        );
    }

    fn archive_row(restore: Option<CoreRestore>, selected: bool) -> ObjectRow {
        ObjectRow {
            id: RowId::Object("IMG_1.ARW".into()),
            bucket: BucketId::new(ConnectionId::new("demo"), "photo", "cn-hangzhou"),
            name: "IMG_1.ARW".into(),
            object_key: Some(objport_core::ObjectKey::new("IMG_1.ARW").unwrap()),
            folder: None,
            size: Some(1),
            last_modified: None,
            etag: Some("etag".into()),
            storage_class: Some(objport_core::StorageClass::Archive),
            restore,
            selected,
        }
    }

    #[test]
    fn restore_toolbar_gate_offers_an_expired_cached_copy_again() {
        let now = 1_797_000_000;
        let expired = CoreRestore::Ready {
            expiry: "2026-12-09T18:00:00Z".into(),
        };
        let active = CoreRestore::Ready {
            expiry: "2026-12-20T18:00:00Z".into(),
        };
        assert!(selection_has_restorable_row(
            &[archive_row(Some(expired), true)],
            now
        ));
        assert!(selection_has_restorable_row(
            &[archive_row(None, true)],
            now
        ));
        assert!(selection_has_restorable_row(
            &[archive_row(Some(CoreRestore::Unrestored), true)],
            now
        ));
        assert!(
            !selection_has_restorable_row(&[archive_row(Some(active), true)], now),
            "an unexpired temporary copy still blocks Restore"
        );
        let unknown = CoreRestore::Ready {
            expiry: "provider did not send an HTTP-date".into(),
        };
        assert!(
            !selection_has_restorable_row(&[archive_row(Some(unknown), true)], now),
            "unknown expiry keeps the current gate"
        );
        assert!(
            !selection_has_restorable_row(&[archive_row(None, false)], now),
            "an unselected row cannot enable the toolbar"
        );
    }
}
