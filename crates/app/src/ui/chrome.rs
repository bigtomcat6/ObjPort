// SPDX-License-Identifier: Apache-2.0
//! Toolbar, connection tree, tabs, breadcrumb and status chrome.

use gpui::{
    deferred, div, prelude::*, px, ClickEvent, Div, InteractiveElement, SharedString, Window,
};
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::tooltip::Tooltip;
use gpui_component::{h_flex, v_flex, StyledExt};

use crate::browser_state::{
    ConnectionId, Crumb, DiscoveryFailure, DiscoveryStatus, TreeNodeId, TreeRow, TreeRowError,
    TreeRowKind,
};
use crate::ui::shell::ObjPortApp;
use crate::ui::strings::bytes;
use crate::ui::theme::{
    hairline, ShellColors, PANEL_HEADER_HEIGHT, RADIUS, RADIUS_SMALL, STATUS_HEIGHT, TAB_HEIGHT,
    TOOLBAR_HEIGHT,
};
use crate::ui::widgets::{fit_with_ellipsis, icon_button, toolbar_button, truncating};
use crate::{tr, Locale};
use objport_core::browser::BrowseErrorKind;

/// The fixed slot reserved for the provider/region subtitle on a tree row.
const TREE_SUBTITLE_WIDTH: f32 = 72.0;
/// The subtitle's rendered font size.
const TREE_SUBTITLE_TEXT_SIZE: f32 = 11.0;

impl ObjPortApp {
    pub(crate) fn render_header(&mut self, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let live = self.live_transfer_count();
        let bucket = self.active_bucket().cloned();
        let status = self.header_connection_status();
        let _has_workspace = self
            .browser
            .tree_rows()
            .iter()
            .any(|row| matches!(row.id, TreeNodeId::Bucket(_)));
        let has_connection = self
            .browser
            .tree_rows()
            .iter()
            .any(|row| matches!(row.id, TreeNodeId::Connection(_)));
        let has_provider = bucket
            .as_ref()
            .and_then(|bucket| self.browse_for(bucket))
            .is_some();
        let can_upload = has_provider;
        let can_download = has_provider && self.browser.selection_count() > 0;
        let can_fragments = has_provider;
        let can_add_bucket = has_connection;
        let reason = self.toolbar_reason(cx);

        v_flex()
            .id("header")
            .w_full()
            .bg(colors.bar)
            .border_b(hairline())
            .border_color(colors.border)
            .child(
                h_flex()
                    .h(px(TOOLBAR_HEIGHT))
                    .px(px(10.0))
                    .gap(px(2.0))
                    .items_center()
                    .child(
                        h_flex()
                            .gap(px(8.0))
                            .px(px(8.0))
                            .items_center()
                            .text_size(px(14.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.strong)
                            .child(
                                gpui::svg()
                                    .path("icons/objport.svg")
                                    .flex_none()
                                    .size(px(18.0))
                                    .text_color(colors.accent),
                            )
                            .child(tr(locale, "app.title")),
                    )
                    .child(div().w(px(1.0)).h(px(36.0)).bg(colors.border).mx(px(6.0)))
                    .child(
                        toolbar_button(
                            "tb-connect",
                            "icons/connect.svg",
                            tr(locale, "toolbar.connect").into(),
                            None,
                            true,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                this.open_connection_dialog(window, cx, None);
                            },
                        )),
                    )
                    .child(
                        toolbar_button(
                            "tb-add-bucket",
                            "icons/plus.svg",
                            tr(locale, "toolbar.addBucket").into(),
                            None,
                            can_add_bucket,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                if can_add_bucket {
                                    this.open_manual_bucket_dialog(window, cx);
                                }
                            },
                        )),
                    )
                    .child(div().w(px(1.0)).h(px(36.0)).bg(colors.border).mx(px(6.0)))
                    .child(
                        toolbar_button(
                            "tb-upload",
                            "icons/upload.svg",
                            tr(locale, "toolbar.upload").into(),
                            None,
                            can_upload,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                if can_upload {
                                    this.request_upload(window, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        toolbar_button(
                            "tb-download",
                            "icons/download.svg",
                            tr(locale, "toolbar.download").into(),
                            None,
                            can_download,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                if can_download {
                                    this.download_selection(window, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        toolbar_button(
                            "tb-transfers",
                            "icons/transfer.svg",
                            tr(locale, "toolbar.transfers").into(),
                            Some(live),
                            true,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                this.panel.open = true;
                                this.panel.tab = crate::ui::shell::PanelTab::Transfers;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        toolbar_button(
                            "tb-fragments",
                            "icons/fragments.svg",
                            tr(locale, "toolbar.fragments").into(),
                            None,
                            can_fragments,
                            colors,
                        )
                        .on_click(cx.listener(
                            move |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                if can_fragments {
                                    this.open_fragments(cx);
                                }
                            },
                        )),
                    )
                    .child(
                        toolbar_button(
                            "tb-favorites",
                            "icons/star.svg",
                            tr(locale, "toolbar.favorites").into(),
                            None,
                            true,
                            colors,
                        )
                        .on_click(cx.listener(
                            |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                this.open_favorites(cx);
                            },
                        )),
                    )
                    .child(div().flex_1())
                    .child(self.render_search_box(cx, colors))
                    .child(
                        icon_button("tb-settings", "icons/settings.svg", true, colors).on_click(
                            cx.listener(|this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                this.settings_open = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .ml(px(8.0))
                            .gap(px(2.0))
                            .text_size(px(10.0))
                            .text_color(colors.muted)
                            .child(
                                h_flex()
                                    .gap(px(5.0))
                                    .child(div().size(px(7.0)).rounded_full().bg(match status.1 {
                                        StatusTone::Ok => colors.ok,
                                        StatusTone::Warn => colors.warn,
                                        StatusTone::Error => colors.error,
                                        StatusTone::Muted => colors.muted,
                                    }))
                                    .child(tr(locale, status.0)),
                            )
                            .child(div().child(bucket.map_or_else(
                                || tr(locale, "status.noBucket").to_owned(),
                                |bucket| bucket.name().to_owned(),
                            ))),
                    ),
            )
            .when_some(reason, |this, reason| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(22.0))
                        .px(px(12.0))
                        .border_t(hairline())
                        .border_color(colors.border)
                        .text_size(px(11.0))
                        .text_color(colors.muted)
                        .child(reason),
                )
            })
    }

    fn render_search_box(
        &self,
        cx: &mut gpui::Context<Self>,
        colors: ShellColors,
    ) -> impl IntoElement {
        let weak = cx.entity().downgrade();
        let placeholder = tr(self.locale, "search.placeholder");
        h_flex()
            .id("toolbar-search")
            .flex_none()
            .flex_basis(px(300.0))
            .min_w(px(200.0))
            .h(px(30.0))
            .px(px(10.0))
            .gap(px(8.0))
            .rounded(px(RADIUS))
            .border(hairline())
            .border_color(colors.input_border)
            .bg(colors.input)
            .text_size(px(12.0))
            .text_color(colors.muted)
            .cursor_pointer()
            .hover(|style| style.border_color(colors.accent))
            .on_click(move |_, window, cx| {
                if let Some(this) = weak.upgrade() {
                    this.update(cx, |this, cx| {
                        this.palette_open = true;
                        cx.notify();
                        let input = this.palette_input.clone();
                        input.update(cx, |state, cx| state.focus(window, cx));
                    });
                }
            })
            .child(
                gpui::svg()
                    .path("icons/search.svg")
                    .flex_none()
                    .size(px(14.0))
                    .text_color(colors.muted),
            )
            .child(div().flex_1().truncate().child(placeholder))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(colors.muted)
                    .child("⌘P"),
            )
    }

    /// Status of the connection that owns the active tab, or of the first
    /// connection when no tab is open. It follows that connection's bucket
    /// discovery, which is the request that proves its credentials work.
    fn header_connection_status(&self) -> (&'static str, StatusTone) {
        let connection = self
            .active_bucket()
            .map(|bucket| bucket.connection().clone())
            .or_else(|| {
                self.browser
                    .tree_rows()
                    .into_iter()
                    .find_map(|row| match row.id {
                        crate::browser_state::TreeNodeId::Connection(id) => Some(id),
                        _ => None,
                    })
            });
        connection_status(
            connection
                .as_ref()
                .and_then(|connection| self.browser.discovery_status(connection)),
        )
    }

    pub(crate) fn toolbar_reason(&self, cx: &mut gpui::Context<Self>) -> Option<String> {
        let has_connection = self
            .browser
            .tree_rows()
            .iter()
            .any(|row| matches!(row.id, TreeNodeId::Connection(_)));
        if !has_connection {
            return Some(tr(self.locale, "toolbar.reason.noWorkspace").to_owned());
        }
        let Some(bucket) = self.active_bucket() else {
            return Some(tr(self.locale, "toolbar.reason.noSelection").to_owned());
        };
        if self.browse_for(bucket).is_none() {
            return Some(tr(self.locale, "toolbar.reason.noBackend").to_owned());
        }
        if self.browser.selected_rows().is_empty() {
            return Some(tr(self.locale, "toolbar.reason.folder").to_owned());
        }
        let _ = cx;
        None
    }

    pub(crate) fn render_tree(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let colors = self.colors(cx);
        let rows = self.browser.tree_rows();
        let locale = self.locale;
        let weak = cx.entity().downgrade();

        v_flex()
            .id("tree-pane")
            .h_full()
            .bg(colors.sidebar)
            .border_r(hairline())
            .border_color(colors.border)
            .child(
                h_flex()
                    .h(px(PANEL_HEADER_HEIGHT))
                    .px(px(12.0))
                    .gap(px(4.0))
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors.muted)
                            .child(tr(locale, "tree.title")),
                    )
                    .child(
                        icon_button("tree-new", "icons/plus.svg", true, colors).on_click(
                            cx.listener(|this: &mut ObjPortApp, _: &ClickEvent, window, cx| {
                                this.open_connection_dialog(window, cx, None);
                            }),
                        ),
                    )
                    .child(
                        icon_button("tree-refresh", "icons/refresh.svg", true, colors).on_click(
                            cx.listener(|this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                this.refresh_buckets(cx);
                            }),
                        ),
                    )
                    .child(
                        icon_button("tree-collapse", "icons/collapse-all.svg", true, colors)
                            .on_click(cx.listener(
                                |this: &mut ObjPortApp, _: &ClickEvent, _, cx| {
                                    this.collapse_all(cx);
                                },
                            )),
                    ),
            )
            .child(div().h(hairline()).w_full().bg(colors.border))
            .child(
                div()
                    .id("tree-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.tree_scroll)
                    .pb(px(8.0))
                    .when(rows.is_empty(), |this| {
                        this.child(self.render_tree_empty(cx, colors))
                    })
                    .children(
                        rows.into_iter()
                            .map(|row| self.render_tree_row(row, colors, weak.clone(), window, cx)),
                    ),
            )
    }

    fn render_tree_empty(&mut self, _cx: &mut gpui::Context<Self>, colors: ShellColors) -> Div {
        div()
            .p(px(16.0))
            .v_flex()
            .gap(px(8.0))
            .text_size(px(12.0))
            .text_color(colors.muted)
            .child(tr(self.locale, "tree.empty"))
            .child(tr(self.locale, "tree.emptyHint"))
    }

    fn render_tree_row(
        &mut self,
        row: TreeRow,
        colors: ShellColors,
        weak: gpui::WeakEntity<ObjPortApp>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let locale = self.locale;
        let indent = 10.0 + (row.depth as f32) * 14.0;
        let row_id = row.id.clone();
        let selected = row.selected;
        let expanded = row.expanded;
        let expandable = row.expandable;
        let icon_path = match row.kind {
            TreeRowKind::Connection => "icons/connect.svg",
            TreeRowKind::Bucket => "icons/objport.svg",
            TreeRowKind::Folder => {
                if expanded {
                    "icons/folder-open.svg"
                } else {
                    "icons/folder.svg"
                }
            }
        };
        let icon_color = if matches!(row.kind, TreeRowKind::Connection) {
            if self
                .browser
                .connection_label(match &row.id {
                    TreeNodeId::Connection(id) => id,
                    _ => unreachable!(),
                })
                .is_some()
            {
                colors.connection
            } else {
                colors.connection_off
            }
        } else {
            colors.text
        };
        let sub_hint = self.tree_sub(&row).filter(|value| !value.is_empty());
        let loading = row.loading;
        let error = row.error.clone();
        let error_text = error.as_ref().map(|error| tree_error_text(locale, error));
        let sub_color = if selected {
            colors.selection_text
        } else {
            colors.muted
        };
        // GPUI's container-level `text_ellipsis` clips a nested text node
        // without painting its suffix. Measure the exact 11 px subtitle string
        // with the render font up front, so a real U+2026 is part of the text
        // and is never lost to the row's fixed-width clip.
        let subtitle = sub_hint.as_deref().map(|sub| {
            let text_system = window.text_system();
            let run_style = window.text_style();
            fit_with_ellipsis(sub, TREE_SUBTITLE_WIDTH, |candidate| {
                let run = run_style.to_run(candidate.len());
                f32::from(
                    text_system
                        .shape_line(
                            SharedString::new(candidate.to_owned()),
                            px(TREE_SUBTITLE_TEXT_SIZE),
                            &[run],
                            None,
                        )
                        .width,
                )
            })
        });
        let menu_weak = weak.clone();
        let hover_bg = colors.crumb_hover;
        let selected_bg = colors.selection;

        let base = div()
            .id(SharedString::from(format!(
                "tree-row:{}",
                node_key(&row.id)
            )))
            .flex()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .h(px(26.0))
            .pl(px(indent))
            .pr(px(10.0))
            .bg(if selected {
                selected_bg
            } else {
                colors.sidebar
            })
            .text_size(px(13.0))
            .text_color(if selected {
                colors.selection_text
            } else {
                colors.text
            })
            .cursor_pointer()
            .hover(move |style| style.bg(if selected { selected_bg } else { hover_bg }))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.click_count() >= 1 {
                    if let Some(row) = this
                        .browser
                        .tree_rows()
                        .into_iter()
                        .find(|candidate| candidate.id == row_id)
                    {
                        this.open_tree_row(&row, cx);
                    }
                }
            }))
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(expandable, |this| {
                        let weak = weak.clone();
                        let row_id = row.id.clone();
                        this.child(
                            div()
                                .id(SharedString::from(format!(
                                    "tree-chevron:{}",
                                    node_key(&row.id)
                                )))
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(12.0))
                                .rounded(px(2.0))
                                .hover(|style| style.bg(colors.crumb_hover))
                                .child(
                                    gpui::svg()
                                        .path(if expanded {
                                            "icons/chevron-down.svg"
                                        } else {
                                            "icons/chevron-right.svg"
                                        })
                                        .flex_none()
                                        .size(px(12.0))
                                        .text_color(colors.muted),
                                )
                                .on_click(move |_, _, cx| {
                                    if let Some(this) = weak.upgrade() {
                                        this.update(cx, |this, cx| {
                                            if let Some(row) = this
                                                .browser
                                                .tree_rows()
                                                .into_iter()
                                                .find(|candidate| candidate.id == row_id)
                                            {
                                                this.toggle_tree_row(&row, cx);
                                            }
                                        });
                                    }
                                    cx.stop_propagation();
                                }),
                        )
                    })
                    .when(!expandable, |this| {
                        this.child(
                            gpui::svg()
                                .path("icons/fragments.svg")
                                .flex_none()
                                .size(px(12.0))
                                .text_color(colors.muted),
                        )
                    }),
            )
            .child(
                gpui::svg()
                    .path(icon_path)
                    .flex_none()
                    .size(px(16.0))
                    .text_color(icon_color),
            )
            .child(truncating(row.label.clone()).flex_1())
            .tooltip({
                let name = row.label.clone();
                let sub_hint = sub_hint.clone();
                let error_text = error_text.clone();
                move |window, cx| {
                    Tooltip::new(tree_row_tooltip_text(
                        &name,
                        sub_hint.as_deref(),
                        error_text.as_deref(),
                    ))
                    .max_w(px(420.0))
                    .build(window, cx)
                }
            })
            .when(loading, |this| {
                this.child(
                    gpui::svg()
                        .path("icons/loader.svg")
                        .flex_none()
                        .size(px(12.0))
                        .text_color(colors.muted),
                )
            })
            .when_some(subtitle, |this, sub| {
                // Provider/region sub-labels are secondary. The fitted string
                // already carries U+2026 when shortened; keep the fixed slot so
                // row alignment does not move, with clipping only as a final
                // guard against sub-pixel rounding. The tooltip keeps the full
                // subtitle.
                this.child(
                    div()
                        .flex_none()
                        .w(px(TREE_SUBTITLE_WIDTH))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(TREE_SUBTITLE_TEXT_SIZE))
                        .text_color(if selected {
                            colors.selection_text
                        } else {
                            sub_color
                        })
                        .child(sub),
                )
            });

        v_flex()
            .w_full()
            .min_w_0()
            .child(base.context_menu(move |menu, window, cx| {
                tree_menu(menu, window, cx, menu_weak.clone(), &row, locale, colors)
            }))
            .when_some(error_text, |this, error| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pl(px(indent + 40.0))
                        .pr(px(10.0))
                        .pb(px(3.0))
                        .text_size(px(11.0))
                        .text_color(colors.error)
                        .child(error),
                )
            })
    }

    fn tree_sub(&self, row: &TreeRow) -> Option<String> {
        match &row.id {
            TreeNodeId::Connection(connection) => {
                let status = self.browser.discovery_status(connection);
                if let Some(DiscoveryStatus::Denied(_) | DiscoveryStatus::Failed(_)) = status {
                    return None; // The error uses a separate line; leave all title space to the name.
                }
                let saved = self
                    .connections
                    .connections()
                    .iter()
                    .find(|saved| saved.id.as_str() == connection.as_str());
                saved
                    .map(|saved| saved.provider.label().to_owned())
                    .or_else(|| {
                        let key = match status? {
                            DiscoveryStatus::NotStarted => "tree.notDiscovered",
                            DiscoveryStatus::Loading => "tree.loadingBuckets",
                            DiscoveryStatus::Loaded => "tree.bucketsLoaded",
                            DiscoveryStatus::Denied(_) | DiscoveryStatus::Failed(_) => return None,
                        };
                        Some(tr(self.locale, key).to_owned())
                    })
            }
            TreeNodeId::Bucket(bucket) => Some(bucket.region().to_owned()),
            TreeNodeId::Folder(_) => None,
        }
    }

    pub(crate) fn render_tab_strip(&mut self, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let colors = self.colors(cx);
        let tabs = self.browser.tabs();
        let weak = cx.entity().downgrade();
        h_flex()
            .id("tab-strip")
            .h(px(TAB_HEIGHT))
            .w_full()
            .bg(colors.tab_idle)
            .border_b(hairline())
            .border_color(colors.border)
            .overflow_x_scroll()
            .children(tabs.into_iter().map(|tab| {
                let label_weak = weak.clone();
                let close_weak = weak.clone();
                let id = tab.id;
                let active = tab.active;
                let title = tab.title.clone();
                div()
                    .id(SharedString::from(format!("tab:{}", tab.id.get())))
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .h_full()
                    .pl(px(12.0))
                    .pr(px(4.0))
                    .bg(if active {
                        colors.tab_active
                    } else {
                        colors.tab_idle
                    })
                    .border_t(px(2.0))
                    .border_color(if active { colors.accent } else { colors.border })
                    .border_r(hairline())
                    .child(
                        div()
                            .id(SharedString::from(format!("tab-label:{}", tab.id.get())))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .h(px(32.0))
                            .px(px(4.0))
                            .cursor_pointer()
                            .text_size(px(13.0))
                            .text_color(if active {
                                colors.strong
                            } else {
                                colors.tab_text
                            })
                            .on_click(move |_, window, cx| {
                                if let Some(this) = label_weak.upgrade() {
                                    this.update(cx, |this, cx| {
                                        this.focus_tab(id, cx);
                                        window.focus(&this.focus_handle);
                                    });
                                }
                            })
                            .child(
                                gpui::svg()
                                    .path("icons/folder.svg")
                                    .flex_none()
                                    .size(px(14.0)),
                            )
                            .child(div().whitespace_nowrap().child(title))
                            .when(tab.loading, |this| {
                                this.child(
                                    gpui::svg()
                                        .path("icons/loader.svg")
                                        .flex_none()
                                        .size(px(10.0))
                                        .text_color(colors.muted),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("tab-close:{}", tab.id.get())))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(RADIUS_SMALL))
                            .text_color(if active { colors.text } else { colors.tab_text })
                            .hover(|style| style.bg(colors.crumb_hover))
                            .child(
                                gpui::svg()
                                    .path("icons/close.svg")
                                    .flex_none()
                                    .size(px(12.0)),
                            )
                            .on_click({
                                let weak = close_weak.clone();
                                move |_, _, cx| {
                                    if let Some(this) = weak.upgrade() {
                                        this.update(cx, |this, cx| {
                                            this.close_tab(id, cx);
                                        });
                                    }
                                    cx.stop_propagation();
                                }
                            }),
                    )
                    .when(tab.error.is_some(), |this| {
                        this.border_b(px(2.0)).border_color(colors.error)
                    })
            }))
    }

    pub(crate) fn render_breadcrumb(&mut self, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let colors = self.colors(cx);
        let crumbs = self.browser.breadcrumbs();
        let locale = self.locale;
        let menu = self.crumb_menu.as_ref().map(|menu| menu.index);
        h_flex()
            .id("breadcrumb-bar")
            .relative()
            .w_full()
            .min_h(px(30.0))
            .px(px(10.0))
            .py(px(2.0))
            .gap(px(0.0))
            .flex_wrap()
            .border_b(hairline())
            .border_color(colors.border)
            .when(crumbs.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(colors.muted)
                        .child(tr(locale, "objects.noTab")),
                )
            })
            .children(
                crumbs
                    .into_iter()
                    .enumerate()
                    .map(|(index, crumb)| self.render_crumb(index, crumb, menu, colors, cx)),
            )
    }

    fn render_crumb(
        &mut self,
        index: usize,
        crumb: Crumb,
        open_index: Option<usize>,
        colors: ShellColors,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        let locale = self.locale;
        let current = crumb.current;
        let is_open = open_index == Some(index);
        let _folder = crumb.folder.clone();
        let weak = cx.entity().downgrade();
        let siblings = if is_open {
            Some(self.browser.crumb_siblings(index))
        } else {
            None
        };
        let siblings_empty = siblings
            .as_ref()
            .is_some_and(|siblings| siblings.is_empty());

        div()
            .relative()
            .flex()
            .items_center()
            .when(index > 0, |this| {
                this.child(
                    gpui::svg()
                        .path("icons/chevron-right.svg")
                        .flex_none()
                        .size(px(12.0))
                        .mx(px(2.0))
                        .text_color(colors.muted),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("crumb:{index}")))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(24.0))
                    .px(px(6.0))
                    .rounded(px(RADIUS_SMALL))
                    .bg(if is_open {
                        colors.crumb_hover
                    } else {
                        colors.sidebar
                    })
                    .text_size(px(13.0))
                    .font_weight(if current {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if current { colors.strong } else { colors.muted })
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.crumb_hover))
                    .on_click(move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.crumb_menu = if this
                                    .crumb_menu
                                    .as_ref()
                                    .is_some_and(|menu| menu.index == index)
                                {
                                    None
                                } else {
                                    Some(crate::ui::shell::CrumbMenu { index })
                                };
                                cx.notify();
                            });
                        }
                    })
                    .child(truncating(crumb.label)),
            )
            .when(is_open, |this| {
                // Keep the popup anchored under this segment's label, but defer
                // its paint past the whole tree: the opaque center pane and the
                // taller siblings are drawn later in tree order and would
                // otherwise cover or clip the menu.
                let menu_left = if index > 0 { 16.0 } else { 0.0 };
                this.child(deferred(
                    div()
                        .absolute()
                        .top(px(28.0))
                        .left(px(menu_left))
                        .min_w(px(180.0))
                        .p(px(4.0))
                        .rounded(px(RADIUS))
                        .border(hairline())
                        .border_color(colors.border)
                        .bg(colors.menu)
                        .shadow_lg()
                        .occlude()
                        .flex()
                        .flex_col()
                        .children(siblings.unwrap_or_default().into_iter().map(|choice| {
                            let weak = cx.entity().downgrade();
                            let folder = choice.folder.clone();
                            let current = choice.current;
                            div()
                                .id(SharedString::from(format!(
                                    "crumb-choice:{}",
                                    choice.label.clone()
                                )))
                                .h(px(28.0))
                                .px(px(10.0))
                                .flex()
                                .items_center()
                                .rounded(px(RADIUS_SMALL))
                                .bg(if current {
                                    colors.selection
                                } else {
                                    colors.menu
                                })
                                .text_size(px(13.0))
                                .text_color(if current {
                                    colors.selection_text
                                } else {
                                    colors.text
                                })
                                .hover(|style| style.bg(colors.crumb_hover))
                                .cursor_pointer()
                                .on_click(move |_, _, cx| {
                                    if let Some(this) = weak.upgrade() {
                                        this.update(cx, |this, cx| {
                                            this.crumb_menu = None;
                                            this.activate_folder(folder.clone(), cx);
                                        });
                                    }
                                })
                                .child(choice.label)
                        }))
                        .when(self.browser.crumb_has_more(index), |this| {
                            let weak = cx.entity().downgrade();
                            this.child(
                                div()
                                    .id("crumb-load-more")
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .text_color(colors.accent)
                                    .cursor_pointer()
                                    .child(tr(locale, "crumb.loadMore"))
                                    .on_click(move |_, _, cx| {
                                        if let Some(this) = weak.upgrade() {
                                            this.update(cx, |this, cx| {
                                                this.load_crumb_more(index, cx);
                                            });
                                        }
                                    }),
                            )
                        })
                        .when(siblings_empty, |this| {
                            this.child(
                                div()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .text_size(px(12.0))
                                    .text_color(colors.muted)
                                    .child(tr(locale, "crumb.noSiblings")),
                            )
                        }),
                ))
            })
    }

    pub(crate) fn render_status(&mut self, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let colors = self.colors(cx);
        let locale = self.locale;
        let live = self.live_transfer_count();
        let speed = self.transfer_speed();
        let account = self.footer_account.clone().or_else(|| {
            self.browser
                .active_folder()
                .and_then(|folder| self.browser.connection_label(folder.bucket().connection()))
                .map(str::to_owned)
        });
        let bucket = self
            .footer_bucket
            .clone()
            .or_else(|| self.active_bucket().map(|bucket| bucket.name().to_owned()));
        let default_message = if let Some(toast) = &self.toast {
            if toast.at.elapsed() < std::time::Duration::from_secs(8) {
                toast.text.clone()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let message = if default_message.is_empty() {
            self.toolbar_reason(cx)
                .unwrap_or_else(|| tr(locale, "status.ready").to_owned())
        } else {
            default_message
        };
        let message_color = if self
            .toast
            .as_ref()
            .is_some_and(|toast| toast.at.elapsed() < std::time::Duration::from_secs(8))
        {
            match self.toast.as_ref().unwrap().level {
                crate::ui::shell::ToastLevel::Error => colors.error,
                crate::ui::shell::ToastLevel::Warning => colors.warn,
                crate::ui::shell::ToastLevel::Success => colors.ok,
                crate::ui::shell::ToastLevel::Info => colors.status_text,
            }
        } else {
            colors.status_text
        };
        h_flex()
            .id("status-bar")
            .w_full()
            .min_h(px(STATUS_HEIGHT))
            .px(px(10.0))
            .gap(px(16.0))
            .items_center()
            .bg(colors.status)
            .text_size(px(12.0))
            .text_color(colors.status_text)
            .child(
                h_flex()
                    .gap(px(6.0))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded_full()
                            .bg(crate::ui::theme::status_dot()),
                    )
                    .child(account.unwrap_or_else(|| tr(locale, "status.notConnected").to_owned())),
            )
            .child(
                div()
                    .text_color(colors.status_text)
                    .child(bucket.unwrap_or_else(|| tr(locale, "status.noBucket").to_owned())),
            )
            .child(
                div()
                    .text_color(message_color)
                    .truncate()
                    .max_w(px(420.0))
                    .child(message),
            )
            .child(div().flex_1())
            .child(div().text_color(colors.status_text).child(if live == 0 {
                tr(locale, "panel.emptyTransfers").to_owned()
            } else {
                format!(
                    "↑ {} {} · {}",
                    live,
                    tr(locale, "panel.live"),
                    format_speed(speed)
                )
            }))
            .child(
                div().text_color(colors.status_text).child(
                    self.footer_policy
                        .clone()
                        .unwrap_or_else(|| tr(locale, "status.policy").to_owned()),
                ),
            )
            .child(
                div()
                    .id("locale-toggle")
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.8))
                    .on_click(cx.listener(|this: &mut ObjPortApp, _, _, cx| {
                        this.switch_locale(cx);
                        cx.notify();
                    }))
                    .child(match locale {
                        Locale::En => tr(locale, "status.localeEn").to_owned(),
                        Locale::Zh => tr(locale, "status.localeZh").to_owned(),
                    }),
            )
    }
}

fn tree_menu(
    menu: PopupMenu,
    _window: &mut Window,
    _cx: &mut gpui::Context<PopupMenu>,
    weak: gpui::WeakEntity<ObjPortApp>,
    row: &TreeRow,
    locale: Locale,
    colors: ShellColors,
) -> PopupMenu {
    let mut menu = menu.min_w(px(190.0));
    match &row.id {
        TreeNodeId::Connection(_) => {
            let add_bucket = manual_bucket_target(&row.id);
            menu = menu
                .item(
                    PopupMenuItem::new(tr(locale, "menu.refreshBuckets")).on_click({
                        let weak = weak.clone();
                        move |_, _, cx| {
                            if let Some(this) = weak.upgrade() {
                                this.update(cx, |this, cx| this.refresh_buckets(cx));
                            }
                        }
                    }),
                )
                .item(PopupMenuItem::new(tr(locale, "menu.addBucket")).on_click({
                    let weak = weak.clone();
                    move |_, window, cx| {
                        let Some(connection) = add_bucket.clone() else {
                            return;
                        };
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.open_manual_bucket_dialog_for(connection, window, cx);
                            });
                        }
                    }
                }))
                .item(
                    PopupMenuItem::new(tr(locale, "menu.newConnection")).on_click({
                        let weak = weak.clone();
                        move |_, _, cx| {
                            if let Some(this) = weak.upgrade() {
                                this.update(cx, |this, cx| this.new_connection_shortcut(cx));
                            }
                        }
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(tr(locale, "menu.editConnection")).on_click({
                        let weak = weak.clone();
                        move |_, window, cx| {
                            if let Some(this) = weak.upgrade() {
                                this.update(cx, |this, cx| {
                                    this.edit_active_connection(window, cx);
                                });
                            }
                        }
                    }),
                )
                .item(PopupMenuItem::new(tr(locale, "menu.disconnect")).disabled(true));
        }
        TreeNodeId::Bucket(bucket) => {
            let folder = crate::browser_state::FolderId::root(bucket.clone());
            menu = menu
                .item(PopupMenuItem::new(tr(locale, "menu.openBucket")).on_click({
                    let weak = weak.clone();
                    let folder = folder.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| this.activate_folder(folder.clone(), cx));
                        }
                    }
                }))
                .item(PopupMenuItem::new(tr(locale, "menu.refresh")).on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| this.refresh_active(cx));
                        }
                    }
                }))
                .separator()
                .item(PopupMenuItem::new(tr(locale, "menu.addFavorite")).disabled(true))
                .item(PopupMenuItem::new(tr(locale, "menu.deleteSelection")).disabled(true));
        }
        TreeNodeId::Folder(folder) => {
            menu = menu
                .item(PopupMenuItem::new(tr(locale, "menu.openFolder")).on_click({
                    let weak = weak.clone();
                    let folder = folder.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| this.activate_folder(folder.clone(), cx));
                        }
                    }
                }))
                .item(PopupMenuItem::new(tr(locale, "menu.newFolder")).on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| {
                                this.set_toast(
                                    crate::ui::shell::ToastLevel::Warning,
                                    tr(locale, "dialog.folderName"),
                                );
                                cx.notify();
                            });
                        }
                    }
                }))
                .item(PopupMenuItem::new(tr(locale, "menu.refresh")).on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        if let Some(this) = weak.upgrade() {
                            this.update(cx, |this, cx| this.refresh_active(cx));
                        }
                    }
                }))
                .separator()
                .item(
                    PopupMenuItem::new(tr(locale, "menu.deleteSelection"))
                        .disabled(true)
                        .on_click(move |_, _, cx| {
                            if let Some(this) = weak.upgrade() {
                                this.update(cx, |this, cx| {
                                    this.begin_delete_selection(cx);
                                    cx.notify();
                                });
                            }
                        }),
                );
        }
    }
    let _ = colors;
    menu
}

/// The exact connection a row's Add Bucket action targets. Only a connection
/// row has one; bucket and folder rows never borrow the active bucket or the
/// first saved profile. This stays available whatever the discovery status,
/// including a denied or failed ListBuckets.
fn manual_bucket_target(node: &TreeNodeId) -> Option<ConnectionId> {
    match node {
        TreeNodeId::Connection(connection) => Some(connection.clone()),
        TreeNodeId::Bucket(_) | TreeNodeId::Folder(_) => None,
    }
}

fn node_key(id: &TreeNodeId) -> String {
    match id {
        TreeNodeId::Connection(connection) => format!("conn:{}", connection.as_str()),
        TreeNodeId::Bucket(bucket) => format!("bucket:{}", bucket.stable_key()),
        TreeNodeId::Folder(folder) => format!("folder:{}", folder.prefix()),
    }
}

/// Build the tree-row tooltip from the untruncated row data. The subtitle and
/// error text are never shortened on screen state; the visible subtitle may
/// carry a fitted U+2026, but hovering always shows the full provider/region
/// and any typed diagnostics.
fn tree_row_tooltip_text(name: &str, sub_hint: Option<&str>, error_text: Option<&str>) -> String {
    let mut lines = Vec::with_capacity(3);
    lines.push(name);
    if let Some(sub) = sub_hint {
        lines.push(sub);
    }
    if let Some(error) = error_text {
        lines.push(error);
    }
    lines.join("\n")
}

/// Render one tree-row error line. Connection discovery failures use the
/// account/discovery wording; a bucket/folder listing failure uses listing
/// wording while keeping the same typed diagnostics and localization.
fn tree_error_text(locale: Locale, error: &TreeRowError) -> String {
    match error {
        TreeRowError::Discovery(failure) => discovery_failure_text(locale, failure),
        TreeRowError::Listing(failure) => listing_failure_text(locale, failure),
    }
}

/// A localized message for a failed ListBuckets discovery, followed by the
/// observable `RequestId`/`EC`/`Code`/`HostId` diagnostics.
pub(crate) fn discovery_failure_text(locale: Locale, failure: &DiscoveryFailure) -> String {
    let mut text = if let Some(message) = &failure.message {
        message.clone()
    } else {
        let key = match &failure.kind {
            BrowseErrorKind::InvalidAccessKey => "connection.failure.invalidAccessKey",
            BrowseErrorKind::SignatureMismatch => "connection.failure.signature",
            BrowseErrorKind::PermissionDenied => "connection.discoveryDenied",
            BrowseErrorKind::Timeout => "connection.failure.timeout",
            BrowseErrorKind::RegionMismatch(_) => "connection.failure.region",
            BrowseErrorKind::NotFound => "connection.failure.notFound",
            BrowseErrorKind::Unsupported => "connection.failure.unsupported",
            BrowseErrorKind::Transient => "connection.failure.transient",
            BrowseErrorKind::Versioning
            | BrowseErrorKind::NotRestored
            | BrowseErrorKind::AlreadyExists
            | BrowseErrorKind::RangeInvalid
            | BrowseErrorKind::Integrity
            | BrowseErrorKind::Permanent => "connection.discoveryFailed",
        };
        tr(locale, key).to_owned()
    };
    push_failure_diagnostics(locale, failure, &mut text);
    text
}

/// A localized message for a failed ListObjects/listing, followed by the same
/// typed diagnostics. This is used by both the tree row and the open tab; the
/// listing wording avoids the connection-probe phrasing for non-denied kinds.
pub(crate) fn listing_failure_text(locale: Locale, failure: &DiscoveryFailure) -> String {
    let mut text = if let Some(message) = &failure.message {
        message.clone()
    } else {
        let key = match &failure.kind {
            BrowseErrorKind::PermissionDenied => "tree.discoveryDenied",
            _ => "tree.discoveryFailed",
        };
        tr(locale, key).to_owned()
    };
    push_failure_diagnostics(locale, failure, &mut text);
    text
}

/// Append the structured wrong-region detail and the observable
/// `RequestId`/`EC`/`Code`/`HostId` diagnostics. No raw adapter `Display` text
/// is ever shown.
fn push_failure_diagnostics(locale: Locale, failure: &DiscoveryFailure, text: &mut String) {
    if let BrowseErrorKind::RegionMismatch(details) = &failure.kind {
        text.push(' ');
        text.push_str(&crate::ui::dialogs::state::fill(
            if details.endpoint.is_some() {
                tr(locale, "connection.failure.regionEndpoint")
            } else {
                tr(locale, "connection.failure.regionExpected")
            },
            &[
                ("expected", details.expected.clone()),
                ("endpoint", details.endpoint.clone().unwrap_or_default()),
            ],
        ));
    }
    if let Some(id) = &failure.request_id {
        text.push(' ');
        text.push_str(&crate::ui::dialogs::state::fill(
            tr(locale, "connection.requestId"),
            &[("id", id.clone())],
        ));
    }
    if let Some(ec) = &failure.error_code {
        text.push(' ');
        text.push_str(&crate::ui::dialogs::state::fill(
            tr(locale, "connection.ec"),
            &[("ec", ec.clone())],
        ));
    }
    if let Some(code) = &failure.service_code {
        text.push(' ');
        text.push_str(&crate::ui::dialogs::state::fill(
            tr(locale, "connection.code"),
            &[("code", code.clone())],
        ));
    }
    if let Some(host_id) = &failure.host_id {
        text.push(' ');
        text.push_str(&crate::ui::dialogs::state::fill(
            tr(locale, "connection.hostId"),
            &[("id", host_id.clone())],
        ));
    }
}

fn format_speed(bytes_per_second: u64) -> String {
    if bytes_per_second == 0 {
        "—".to_owned()
    } else {
        format!("{}/s", bytes(bytes_per_second))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_state::{BucketId, FolderId};

    #[test]
    fn transfer_speed_uses_iec_thresholds_and_suffixes() {
        assert_eq!(format_speed(0), "—");
        assert_eq!(format_speed(1000), "1000 B/s");
        assert_eq!(format_speed(1024), "1.0 KiB/s");
        assert_eq!(format_speed(1024 * 1024), "1.0 MiB/s");
    }

    #[test]
    fn discovery_errors_are_localized_typed_messages_with_diagnostics() {
        let failure = DiscoveryFailure {
            kind: BrowseErrorKind::PermissionDenied,
            request_id: Some("req-1".to_owned()),
            error_code: Some("ec-1".to_owned()),
            service_code: Some("AccessDenied".to_owned()),
            host_id: Some("host-1".to_owned()),
            message: None,
        };

        let zh = discovery_failure_text(Locale::Zh, &failure);
        assert!(
            zh.contains("没有列出 Bucket 的权限，请手动添加 Bucket。"),
            "{zh}"
        );
        assert!(zh.contains("RequestId"), "{zh}");
        assert!(zh.contains("EC"), "{zh}");
        assert!(zh.contains("Code：AccessDenied。"), "{zh}");
        assert!(zh.contains("HostId：host-1。"), "{zh}");
        assert!(
            !zh.to_ascii_lowercase().contains("permission denied"),
            "{zh}"
        );

        let en = discovery_failure_text(Locale::En, &failure);
        assert!(en.contains("Bucket discovery was denied"), "{en}");
        assert!(en.contains("Code: AccessDenied."), "{en}");
        assert!(en.contains("HostId: host-1."), "{en}");
        assert!(!en.contains("permission denied"), "{en}");

        let mismatched = DiscoveryFailure {
            kind: BrowseErrorKind::RegionMismatch(Box::new(
                objport_core::browser::RegionMismatchDetails {
                    expected: "cn-hangzhou".to_owned(),
                    actual: "different region".to_owned(),
                    endpoint: None,
                },
            )),
            request_id: None,
            error_code: None,
            service_code: None,
            host_id: None,
            message: None,
        };
        let zh = discovery_failure_text(Locale::Zh, &mismatched);
        assert!(zh.contains("cn-hangzhou"), "{zh}");
        assert!(!zh.contains("different region"), "{zh}");

        let with_endpoint = DiscoveryFailure {
            kind: BrowseErrorKind::RegionMismatch(Box::new(
                objport_core::browser::RegionMismatchDetails {
                    expected: "cn-hangzhou".to_owned(),
                    actual: "different region".to_owned(),
                    endpoint: Some("oss-cn-beijing.aliyuncs.com".to_owned()),
                },
            )),
            request_id: None,
            error_code: None,
            service_code: None,
            host_id: None,
            message: None,
        };
        let en = discovery_failure_text(Locale::En, &with_endpoint);
        assert!(en.contains("oss-cn-beijing.aliyuncs.com"), "{en}");
        assert!(en.contains("(not used)"), "{en}");
    }

    #[test]
    fn listing_errors_are_localized_typed_failures() {
        // A denied manual-bucket ListObjects keeps its typed diagnostics and
        // renders a localized message, never the adapter's English prose.
        let failure = DiscoveryFailure {
            kind: BrowseErrorKind::PermissionDenied,
            request_id: Some("req-2".to_owned()),
            error_code: Some("ec-2".to_owned()),
            service_code: Some("AccessDenied".to_owned()),
            host_id: Some("host-2".to_owned()),
            message: None,
        };
        let zh = tree_error_text(Locale::Zh, &TreeRowError::Listing(failure.clone()));
        assert!(zh.contains("Bucket 列表被拒绝"), "{zh}");
        assert!(zh.contains("RequestId"), "{zh}");
        assert!(zh.contains("EC"), "{zh}");
        assert!(zh.contains("Code"), "{zh}");
        assert!(zh.contains("HostId"), "{zh}");
        assert!(!zh.to_ascii_lowercase().contains("permission denied"));

        // The open tab uses the same localized listing text.
        assert_eq!(listing_failure_text(Locale::Zh, &failure), zh);

        let provided = DiscoveryFailure {
            kind: BrowseErrorKind::PermissionDenied,
            request_id: None,
            error_code: None,
            service_code: None,
            host_id: None,
            message: Some("演示拒绝".to_owned()),
        };
        assert_eq!(
            tree_error_text(Locale::Zh, &TreeRowError::Discovery(provided)),
            "演示拒绝"
        );
    }

    #[test]
    fn connection_rows_target_their_own_connection_for_manual_bucket_add() {
        let first = ConnectionId::new("account-a");
        let second = ConnectionId::new("account-b");
        assert_eq!(
            manual_bucket_target(&TreeNodeId::Connection(second.clone())),
            Some(second),
            "the row's own connection is passed, not the active/first profile"
        );
        assert_eq!(
            manual_bucket_target(&TreeNodeId::Connection(first.clone())),
            Some(first.clone())
        );
        let bucket = BucketId::new(first.clone(), "photo-archive", "cn-hangzhou");
        assert_eq!(
            manual_bucket_target(&TreeNodeId::Bucket(bucket.clone())),
            None
        );
        assert_eq!(
            manual_bucket_target(&TreeNodeId::Folder(FolderId::root(bucket))),
            None,
            "a bucket/folder row never inherits a connection"
        );
    }

    #[test]
    fn fitted_subtitle_keeps_the_full_region_in_the_tooltip() {
        let region = "ap-southeast-1";
        let mut width = |candidate: &str| candidate.chars().count() as f32 * 6.0;

        let fitted = fit_with_ellipsis(region, TREE_SUBTITLE_WIDTH, &mut width);
        assert!(fitted.ends_with('\u{2026}'), "{fitted}");
        assert!(width(&fitted) <= TREE_SUBTITLE_WIDTH, "{fitted}");

        // The visible slot is shortened, but the render-facing tooltip helper
        // is built from the original subtitle so the full region stays
        // available on hover.
        let tooltip = tree_row_tooltip_text("photo-archive", Some(region), None);
        assert!(tooltip.contains(region), "{tooltip}");
        assert!(!tooltip.contains('\u{2026}'), "{tooltip}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusTone {
    Ok,
    Warn,
    Error,
    Muted,
}

/// Header label key and dot tone for one connection's discovery state.
fn connection_status(
    status: Option<&crate::browser_state::DiscoveryStatus>,
) -> (&'static str, StatusTone) {
    use crate::browser_state::DiscoveryStatus;
    match status {
        Some(DiscoveryStatus::Loaded) => ("status.connected", StatusTone::Ok),
        Some(DiscoveryStatus::Loading) => ("status.connecting", StatusTone::Muted),
        // ListBuckets was refused, but saved or manual buckets can still work.
        Some(DiscoveryStatus::Denied(_)) => ("status.restricted", StatusTone::Warn),
        Some(DiscoveryStatus::Failed(_)) => ("status.connectionFailed", StatusTone::Error),
        Some(DiscoveryStatus::NotStarted) | None => ("status.notConnected", StatusTone::Muted),
    }
}

#[cfg(test)]
mod connection_status_tests {
    use super::{connection_status, StatusTone};
    use crate::browser_state::{BrowserState, ConnectionId};
    use objport_core::browser::{BrowseError, Bucket, BucketPage};

    fn discovered(result: Result<BucketPage, BrowseError>) -> (&'static str, StatusTone) {
        let connection = ConnectionId::new("acct");
        let mut state = BrowserState::new();
        state.add_connection(connection.clone(), "Account");
        assert_eq!(
            connection_status(state.discovery_status(&connection)),
            ("status.notConnected", StatusTone::Muted)
        );
        let job = state.request_discovery(&connection).expect("discovery");
        assert_eq!(
            connection_status(state.discovery_status(&connection)),
            ("status.connecting", StatusTone::Muted)
        );
        assert!(state.apply_bucket_page(&job, result));
        connection_status(state.discovery_status(&connection))
    }

    /// The header used to show the legacy transfer bridge, which is never
    /// connected in production, so it always read "Not connected".
    #[test]
    fn header_status_follows_bucket_discovery() {
        let page = BucketPage {
            buckets: vec![Bucket::new("photos", "cn-shanghai").unwrap()],
            next: None,
        };
        assert_eq!(discovered(Ok(page)), ("status.connected", StatusTone::Ok));
        assert_eq!(
            discovered(Err(BrowseError::permission_denied())),
            ("status.restricted", StatusTone::Warn)
        );
        assert_eq!(
            discovered(Err(BrowseError::timeout())),
            ("status.connectionFailed", StatusTone::Error)
        );
        assert_eq!(
            connection_status(None),
            ("status.notConnected", StatusTone::Muted)
        );
    }
}
