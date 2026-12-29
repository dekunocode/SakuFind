use gpui::{Hsla, rgb, rgba};
use serde::{Deserialize, Serialize};

use crate::core::types::FileKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    #[serde(rename = "dark", alias = "Dark")]
    Dark,
    #[serde(rename = "light", alias = "Light")]
    Light,
}

impl ThemeMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn to_theme(self) -> Theme {
        match self {
            Self::Dark => Theme::dark(),
            Self::Light => Theme::light(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub is_dark: bool,
    pub bg: Hsla,
    pub bar_bg: Hsla,
    pub panel_bg: Hsla,
    pub card_bg: Hsla,
    pub card_hover: Hsla,
    pub card_selected_bg: Hsla,
    pub input_bg: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub accent_text: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub success: Hsla,
    pub success_bg: Hsla,
    pub success_border: Hsla,
    pub warning: Hsla,
    pub warning_bg: Hsla,
    pub warning_border: Hsla,
    pub danger: Hsla,
    pub danger_bg: Hsla,
    pub selection_bg: Hsla,
    pub badge_neutral_bg: Hsla,
    pub highlight_bg: Hsla,
    pub highlight_text: Hsla,
    pub highlight_active_bg: Hsla,
    pub highlight_active_text: Hsla,
    pub badge_pdf: Hsla,
    pub badge_office: Hsla,
    pub badge_code: Hsla,
    pub badge_text: Hsla,
    pub badge_image: Hsla,
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            is_dark: true,
            bg: rgb(0x11141a).into(),
            bar_bg: rgb(0x171b23).into(),
            panel_bg: rgb(0x1a1f29).into(),
            card_bg: rgb(0x202633).into(),
            card_hover: rgb(0x283040).into(),
            card_selected_bg: rgba(0x38bdf828).into(),
            input_bg: rgb(0x131720).into(),
            border: rgb(0x2b3344).into(),
            border_subtle: rgb(0x3d475c).into(),
            accent: rgb(0x38bdf8).into(),
            accent_hover: rgb(0x56ccf2).into(),
            accent_soft: rgba(0x38bdf824).into(),
            accent_border: rgba(0x38bdf888).into(),
            accent_text: rgb(0x07121c).into(),
            text_primary: rgb(0xf1f5f9).into(),
            text_secondary: rgb(0xcbd5e1).into(),
            text_muted: rgb(0x8a97ad).into(),
            success: rgb(0x4ade80).into(),
            success_bg: rgba(0x4ade8022).into(),
            success_border: rgba(0x4ade8070).into(),
            warning: rgb(0xfbbf24).into(),
            warning_bg: rgba(0xf59e0b24).into(),
            warning_border: rgba(0xf59e0b80).into(),
            danger: rgb(0xf87171).into(),
            danger_bg: rgba(0xf8717126).into(),
            selection_bg: rgba(0x38bdf844).into(),
            badge_neutral_bg: rgba(0x94a3b826).into(),
            highlight_bg: rgba(0xfacc1538).into(),
            highlight_text: rgb(0xfef08a).into(),
            highlight_active_bg: rgb(0xf59e0b).into(),
            highlight_active_text: rgb(0x0b1018).into(),
            badge_pdf: rgb(0xf87171).into(),
            badge_office: rgb(0x60a5fa).into(),
            badge_code: rgb(0x34d399).into(),
            badge_text: rgb(0xc084fc).into(),
            badge_image: rgb(0xfbbf24).into(),
        }
    }

    pub fn light() -> Self {
        Self {
            is_dark: false,
            bg: rgb(0xf1f5f9).into(),
            bar_bg: rgb(0xe8eef5).into(),
            panel_bg: rgb(0xf8fafc).into(),
            card_bg: rgb(0xffffff).into(),
            card_hover: rgb(0xf1f5f9).into(),
            card_selected_bg: rgba(0x0284c71e).into(),
            input_bg: rgb(0xffffff).into(),
            border: rgb(0xd4dce6).into(),
            border_subtle: rgb(0xa8b5c8).into(),
            accent: rgb(0x0284c7).into(),
            accent_hover: rgb(0x0369a1).into(),
            accent_soft: rgba(0x0284c718).into(),
            accent_border: rgba(0x0284c778).into(),
            accent_text: rgb(0xffffff).into(),
            text_primary: rgb(0x0f172a).into(),
            text_secondary: rgb(0x334155).into(),
            text_muted: rgb(0x64748b).into(),
            success: rgb(0x15803d).into(),
            success_bg: rgba(0x16a34a1c).into(),
            success_border: rgba(0x16a34a68).into(),
            warning: rgb(0xb45309).into(),
            warning_bg: rgba(0xd977061e).into(),
            warning_border: rgba(0xd977067a).into(),
            danger: rgb(0xdc2626).into(),
            danger_bg: rgba(0xdc26261a).into(),
            selection_bg: rgba(0x0284c736).into(),
            badge_neutral_bg: rgba(0x64748b1c).into(),
            highlight_bg: rgba(0xfacc1566).into(),
            highlight_text: rgb(0x713f12).into(),
            highlight_active_bg: rgb(0xf59e0b).into(),
            highlight_active_text: rgb(0xffffff).into(),
            badge_pdf: rgb(0xdc2626).into(),
            badge_office: rgb(0x2563eb).into(),
            badge_code: rgb(0x059669).into(),
            badge_text: rgb(0x7c3aed).into(),
            badge_image: rgb(0xd97706).into(),
        }
    }

    pub fn kind_color(self, kind: FileKind) -> Hsla {
        match kind {
            FileKind::Pdf => self.badge_pdf,
            FileKind::Office => self.badge_office,
            FileKind::Code => self.badge_code,
            FileKind::Text => self.badge_text,
            FileKind::Image => self.badge_image,
            FileKind::All | FileKind::Other => self.text_muted,
        }
    }
}
