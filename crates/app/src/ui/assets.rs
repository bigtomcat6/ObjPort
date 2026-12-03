// SPDX-License-Identifier: Apache-2.0
//! Inline SVG assets for the Scheme C shell.
//!
//! The assets are embedded so the window never depends on the working
//! directory. They are deliberately small stroke icons so the shell keeps the
//! compact, hairline look of the design reference instead of shipping a
//! pictographic icon font.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

/// Asset source handed to [`gpui::Application::with_assets`].
pub struct ObjPortAssets;

const ICONS: &[(&str, &[u8])] = &[
    (
        "icons/objport.svg",
        include_bytes!("../../assets/icons/objport.svg"),
    ),
    (
        "icons/connect.svg",
        include_bytes!("../../assets/icons/connect.svg"),
    ),
    (
        "icons/upload.svg",
        include_bytes!("../../assets/icons/upload.svg"),
    ),
    (
        "icons/download.svg",
        include_bytes!("../../assets/icons/download.svg"),
    ),
    (
        "icons/transfer.svg",
        include_bytes!("../../assets/icons/transfer.svg"),
    ),
    (
        "icons/fragments.svg",
        include_bytes!("../../assets/icons/fragments.svg"),
    ),
    (
        "icons/star.svg",
        include_bytes!("../../assets/icons/star.svg"),
    ),
    (
        "icons/search.svg",
        include_bytes!("../../assets/icons/search.svg"),
    ),
    (
        "icons/settings.svg",
        include_bytes!("../../assets/icons/settings.svg"),
    ),
    (
        "icons/plus.svg",
        include_bytes!("../../assets/icons/plus.svg"),
    ),
    (
        "icons/refresh.svg",
        include_bytes!("../../assets/icons/refresh.svg"),
    ),
    (
        "icons/collapse-all.svg",
        include_bytes!("../../assets/icons/collapse-all.svg"),
    ),
    (
        "icons/chevron-right.svg",
        include_bytes!("../../assets/icons/chevron-right.svg"),
    ),
    (
        "icons/chevron-down.svg",
        include_bytes!("../../assets/icons/chevron-down.svg"),
    ),
    (
        "icons/chevron-left.svg",
        include_bytes!("../../assets/icons/chevron-left.svg"),
    ),
    (
        "icons/close.svg",
        include_bytes!("../../assets/icons/close.svg"),
    ),
    (
        "icons/check.svg",
        include_bytes!("../../assets/icons/check.svg"),
    ),
    (
        "icons/folder.svg",
        include_bytes!("../../assets/icons/folder.svg"),
    ),
    (
        "icons/folder-open.svg",
        include_bytes!("../../assets/icons/folder-open.svg"),
    ),
    (
        "icons/file.svg",
        include_bytes!("../../assets/icons/file.svg"),
    ),
    (
        "icons/copy.svg",
        include_bytes!("../../assets/icons/copy.svg"),
    ),
    (
        "icons/trash.svg",
        include_bytes!("../../assets/icons/trash.svg"),
    ),
    (
        "icons/restore.svg",
        include_bytes!("../../assets/icons/restore.svg"),
    ),
    (
        "icons/link.svg",
        include_bytes!("../../assets/icons/link.svg"),
    ),
    (
        "icons/alert.svg",
        include_bytes!("../../assets/icons/alert.svg"),
    ),
    (
        "icons/pause.svg",
        include_bytes!("../../assets/icons/pause.svg"),
    ),
    (
        "icons/filter.svg",
        include_bytes!("../../assets/icons/filter.svg"),
    ),
    (
        "icons/panel-bottom.svg",
        include_bytes!("../../assets/icons/panel-bottom.svg"),
    ),
    (
        "icons/panel-bottom-open.svg",
        include_bytes!("../../assets/icons/panel-bottom-open.svg"),
    ),
    (
        "icons/command.svg",
        include_bytes!("../../assets/icons/command.svg"),
    ),
    (
        "icons/loader.svg",
        include_bytes!("../../assets/icons/loader.svg"),
    ),
    (
        "icons/eye.svg",
        include_bytes!("../../assets/icons/eye.svg"),
    ),
    (
        "icons/eye-off.svg",
        include_bytes!("../../assets/icons/eye-off.svg"),
    ),
    (
        "icons/ellipsis.svg",
        include_bytes!("../../assets/icons/ellipsis.svg"),
    ),
    (
        "icons/panel-left.svg",
        include_bytes!("../../assets/icons/panel-left.svg"),
    ),
    (
        "icons/panel-right.svg",
        include_bytes!("../../assets/icons/panel-right.svg"),
    ),
    (
        "icons/info.svg",
        include_bytes!("../../assets/icons/info.svg"),
    ),
];

impl AssetSource for ObjPortAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(asset, _)| *asset == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .filter(|(asset, _)| {
                asset
                    .strip_prefix(path)
                    .is_some_and(|suffix| !suffix.contains('/') || suffix.starts_with('/'))
            })
            .map(|(asset, _)| SharedString::from(*asset))
            .collect())
    }
}
