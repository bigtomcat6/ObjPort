// SPDX-License-Identifier: Apache-2.0
//! Object table and the folder/ favourites/ fragments centre pages.

use std::rc::Rc;

use gpui::{
    div, prelude::*, px, uniform_list, ClickEvent, Div, ExternalPaths, InteractiveElement,
    SharedString, Window,
};
use gpui_component::input::Input;
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::{h_flex, v_flex};

use crate::browser_state::{ObjectRow, RowId};
use crate::ui::shell::ObjPortApp;
use crate::ui::theme::{
    hairline, ShellColors, PANEL_HEADER_HEIGHT, RADIUS, RADIUS_SMALL, ROW_HEIGHT,
};
use crate::ui::widgets::{action_button, dash, pill, truncating};
use crate::{tr, Locale};
use objport_core::browser::RestoreState as CoreRestore;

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
        let selection_can_restore = rows.iter().any(|row| {
            row.selected
                && (row.folder.is_some()
                    || (row.storage_class.is_some_and(is_archive_class)
                        && !matches!(row.restore, Some(CoreRestore::Ready { .. }))))
        });
        let has_provider = active_folder
            .as_ref()
            .and_then(|folder| self.browse_for(folder.bucket()))
            .is_some();
        let can_new_folder = has_provider;
        let can_delete = has_provider && selected > 0;
        let can_restore = has_provider && selection_can_restore;
        let can_change = has_provider && selected > 0;
        let can_copy = selected > 0;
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
                            tr(locale, "objects.copyLink"),
                            can_copy,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                if let Some(folder) = this.browser.active_folder().cloned() {
                                    let path = folder.to_string();
                                    this.copy_text(cx, path);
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
                            tr(locale, "objects.emptyHint").to_owned(),
                            colors,
                            cx,
                            false,
                        ))
                    })
                    .when(tab_error.is_some(), |this| {
                        this.child(self.render_center_error(
                            tab_error.clone().unwrap_or_default(),
                            colors,
                            cx,
                        ))
                    })
                    .when(active_folder.is_some() && loading && count == 0, |this| {
                        this.child(self.render_center_loading(colors))
                    })
                    .when(active_folder.is_some() && !loading && count == 0, |this| {
                        this.child(self.render_center_empty(
                            if self.browser.filter().is_empty() {
                                tr(locale, "objects.empty").to_owned()
                            } else {
                                tr(locale, "objects.emptyFiltered").to_owned()
                            },
                            tr(locale, "objects.emptyFilterHint").to_owned(),
                            colors,
                            cx,
                            has_more,
                        ))
                    })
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
        h_flex()
            .h(px(30.0))
            .px(px(12.0))
            .gap(px(12.0))
            .items_center()
            .bg(colors.head)
            .border_b(hairline())
            .border_color(colors.border)
            .text_size(px(12.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(colors.muted)
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .child(tr(locale, "objects.name")),
            )
            .child(
                div()
                    .w(px(84.0))
                    .flex_none()
                    .child(tr(locale, "objects.size")),
            )
            .child(
                div()
                    .w(px(150.0))
                    .flex_none()
                    .child(tr(locale, "objects.class")),
            )
            .child(
                div()
                    .w(px(140.0))
                    .flex_none()
                    .child(tr(locale, "objects.modified")),
            )
    }

    fn render_center_with_action(
        &mut self,
        message: String,
        hint: String,
        action: Option<(&'static str, gpui::AnyElement)>,
        colors: ShellColors,
    ) -> Div {
        let _ = action;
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
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(colors.muted)
                            .child(hint),
                    ),
            )
    }

    fn render_center_empty(
        &mut self,
        message: String,
        hint: String,
        colors: ShellColors,
        cx: &mut gpui::Context<Self>,
        has_more: bool,
    ) -> Div {
        let has_connection = self
            .browser
            .tree_rows()
            .iter()
            .any(|row| matches!(row.id, crate::browser_state::TreeNodeId::Connection(_)));
        let mut view = self.render_center_with_action(message, hint, None, colors);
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
        self.render_center_with_action(
            tr(self.locale, "objects.error").to_owned(),
            error,
            None,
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
        .map(crate::estimate::format_bytes)
        .unwrap_or_else(|| "—".to_owned());
    let modified = row.last_modified.clone().unwrap_or_else(|| "—".to_owned());
    let class = row.storage_class;
    let restore = row.restore.clone();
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

    let binding = div()
        .id(gpui::SharedString::from(format!(
            "object-row:{}:{index}",
            row.id.label()
        )))
        .flex()
        .items_center()
        .gap(px(12.0))
        .h(px(ROW_HEIGHT))
        .px(px(12.0))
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
        .child(
            h_flex()
                .flex_1()
                .min_w(px(200.0))
                .gap(px(8.0))
                .min_w_0()
                .child(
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
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .when(row.folder.is_some(), |this| this.child(format!("{name}/")))
                        .when(row.folder.is_none(), |this| this.child(name.clone())),
                ),
        )
        .child(
            div()
                .w(px(84.0))
                .flex_none()
                .text_color(colors.muted)
                .text_size(px(12.0))
                .child(size),
        )
        .child(
            v_flex()
                .w(px(150.0))
                .flex_none()
                .gap(px(1.0))
                .items_start()
                .when_some(class, |this, class| {
                    this.child(class_pill(class, locale, colors))
                })
                .when(class.is_none(), |this| this.child(dash(colors)))
                .when(file, |this| {
                    if let Some(restore) = restore.clone() {
                        this.child(restore_note(restore, locale, colors))
                    } else {
                        this
                    }
                }),
        )
        .child(
            div()
                .w(px(140.0))
                .flex_none()
                .text_color(colors.muted)
                .text_size(px(12.0))
                .child(modified),
        );
    binding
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

fn restore_note(restore: CoreRestore, locale: Locale, colors: ShellColors) -> impl IntoElement {
    let (text, color) = match restore {
        CoreRestore::Pending => (tr(locale, "restore.inProgress").to_owned(), colors.warn),
        CoreRestore::Ready { expiry } => (
            format!("{} · {expiry}", tr(locale, "restore.restored")),
            colors.ok,
        ),
        CoreRestore::Unrestored => (tr(locale, "restore.unrestored").to_owned(), colors.muted),
    };
    div()
        .text_size(px(10.0))
        .text_color(color)
        .truncate()
        .child(text)
}

fn object_menu(
    menu: PopupMenu,
    weak: gpui::WeakEntity<ObjPortApp>,
    row: &ObjectRow,
    locale: Locale,
    colors: ShellColors,
) -> PopupMenu {
    let _row_id = row.id.clone();
    let key = row.object_key.as_ref().map(|key| key.as_str().to_owned());
    let folder = row.folder.clone();
    let folder_row_id = row.id.clone();
    let file_row_id = row.id.clone();
    let mut menu = menu.min_w(px(190.0));
    if let Some(folder) = folder {
        let target = folder.clone();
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
        let copy_path = key.clone();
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

fn is_archive_class(class: objport_core::StorageClass) -> bool {
    matches!(
        class,
        objport_core::StorageClass::Archive
            | objport_core::StorageClass::ColdArchive
            | objport_core::StorageClass::DeepColdArchive
    )
}

impl ObjPortApp {
    pub(crate) fn select_row_by_id(&mut self, row: &RowId) {
        self.browser
            .select_row(row, crate::browser_state::SelectMode::Replace);
    }
}
