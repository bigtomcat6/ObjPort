// SPDX-License-Identifier: Apache-2.0
//! Fixed Scheme C colour tokens.
//!
//! The design reference fixes one compact light palette. The shell mirrors it
//! exactly instead of deriving colours from the current component theme, so a
//! screenshot is deterministic and the two-tone VS Code / Navicat structure
//! never drifts. Semantic theme colours are still used by the vendored dialog
//! components.

use gpui::{px, Hsla, Rgba};

/// All shell colours in one value so render functions do not repeat lookups.
#[derive(Clone, Copy)]
pub struct ShellColors {
    pub bg: Hsla,
    pub bar: Hsla,
    pub sidebar: Hsla,
    pub panel: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub strong: Hsla,
    pub muted: Hsla,
    pub selection: Hsla,
    pub selection_text: Hsla,
    pub row_selection: Hsla,
    pub crumb_hover: Hsla,
    pub input: Hsla,
    pub input_border: Hsla,
    pub button: Hsla,
    pub button_border: Hsla,
    pub accent: Hsla,
    pub status: Hsla,
    pub status_text: Hsla,
    pub tab_active: Hsla,
    pub tab_idle: Hsla,
    pub tab_text: Hsla,
    pub deep_bg: Hsla,
    pub deep_text: Hsla,
    pub std_bg: Hsla,
    pub std_text: Hsla,
    pub warn: Hsla,
    pub ok: Hsla,
    pub error: Hsla,
    pub head: Hsla,
    pub row_border: Hsla,
    pub track: Hsla,
    pub folder_stroke: Hsla,
    pub menu: Hsla,
    pub connection: Hsla,
    pub connection_off: Hsla,
}

impl ShellColors {
    pub fn light() -> Self {
        Self {
            bg: rgb(0xFFFFFF),
            bar: rgb(0xF8F9FA),
            sidebar: rgb(0xF7F8FA),
            panel: rgb(0xFFFFFF),
            border: rgb(0xE3E6EA),
            text: rgb(0x1F2328),
            strong: rgb(0x1F2328),
            muted: rgb(0x59636E),
            selection: rgb(0xDCE7FD),
            selection_text: rgb(0x1F2328),
            row_selection: rgb(0xE8F0FE),
            crumb_hover: rgb(0xEEF0F3),
            input: rgb(0xFFFFFF),
            input_border: rgb(0xD0D5DB),
            button: rgb(0xFFFFFF),
            button_border: rgb(0xD0D5DB),
            accent: rgb(0x2563EB),
            status: rgb(0x2563EB),
            status_text: rgb(0xFFFFFF),
            tab_active: rgb(0xFFFFFF),
            tab_idle: rgb(0xF3F4F6),
            tab_text: rgb(0x59636E),
            deep_bg: rgb(0xE7EEFC),
            deep_text: rgb(0x1E4FBF),
            std_bg: rgb(0xEEF0F3),
            std_text: rgb(0x3B434D),
            warn: rgb(0x9A6700),
            ok: rgb(0x1A7F37),
            error: rgb(0xB42318),
            head: rgb(0xF8F9FA),
            row_border: rgb(0xEEF0F3),
            track: rgb(0xDDE1E6),
            folder_stroke: rgb(0x9A6700),
            menu: rgb(0xFFFFFF),
            connection: rgb(0xC2410C),
            connection_off: rgb(0x8A939C),
        }
    }

    pub fn dark() -> Self {
        Self {
            bg: rgb(0x1F1F1F),
            bar: rgb(0x181818),
            sidebar: rgb(0x181818),
            panel: rgb(0x181818),
            border: rgb(0x2B2B2B),
            text: rgb(0xCCCCCC),
            strong: rgb(0xFFFFFF),
            muted: rgb(0x9D9D9D),
            selection: rgb(0x04395E),
            selection_text: rgb(0xFFFFFF),
            row_selection: rgb(0x04395E),
            crumb_hover: rgb(0x2A2D2E),
            input: rgb(0x313131),
            input_border: rgb(0x3C3C3C),
            button: rgb(0x2B2B2B),
            button_border: rgb(0x3C3C3C),
            accent: rgb(0x0078D4),
            status: rgb(0x0078D4),
            status_text: rgb(0xFFFFFF),
            tab_active: rgb(0x1F1F1F),
            tab_idle: rgb(0x181818),
            tab_text: rgb(0x9D9D9D),
            deep_bg: rgb(0x1B3A5C),
            deep_text: rgb(0x9CCBFF),
            std_bg: rgb(0x2D2D2D),
            std_text: rgb(0xCCCCCC),
            warn: rgb(0xE2B341),
            ok: rgb(0x73C991),
            error: rgb(0xF48771),
            head: rgb(0x1F1F1F),
            row_border: rgb(0x2B2B2B),
            track: rgb(0x3C3C3C),
            folder_stroke: rgb(0x8A6D0B),
            menu: rgb(0x252526),
            connection: rgb(0xF0883E),
            connection_off: rgb(0x6E7681),
        }
    }
}

fn rgb(hex: u32) -> Hsla {
    Rgba {
        r: ((hex >> 16) & 0xFF) as f32 / 255.0,
        g: ((hex >> 8) & 0xFF) as f32 / 255.0,
        b: (hex & 0xFF) as f32 / 255.0,
        a: 1.0,
    }
    .into()
}

/// Xiaolin Wu-style two-point hairline is unnecessary at this DPI; one physical
/// pixel at 0.5 logical px keeps borders light on Retina.
pub const HAIRLINE: f32 = 0.5;
pub const PANEL_HEADER_HEIGHT: f32 = 34.0;
pub const ROW_HEIGHT: f32 = 36.0;
pub const TOOLBAR_HEIGHT: f32 = 58.0;
pub const TAB_HEIGHT: f32 = 36.0;
pub const STATUS_HEIGHT: f32 = 24.0;

/// Small radii keep the shell compact, matching the design's 4/6 px language.
pub const RADIUS_SMALL: f32 = 4.0;
pub const RADIUS: f32 = 6.0;

/// Column widths for the object table.
pub const OBJECT_SIZE_COLUMN: f32 = 84.0;
// Keep a full restore status line visible even at the minimum pane width.
pub const OBJECT_CLASS_COLUMN: f32 = 156.0;
pub const OBJECT_MODIFIED_COLUMN: f32 = 140.0;

/// The green status dot from the design reference.
pub fn status_dot() -> Hsla {
    rgb(0x7EE2A8)
}

pub fn hairline() -> gpui::Pixels {
    px(HAIRLINE)
}
