//! Centralized application identity metadata.
//! Automatically switches to stealth offline identity under `--features offline`.

use crate::i18n::Language;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(not(feature = "offline"))]
pub const APP_DISPLAY_JA: &str = "SakuFind";
#[cfg(feature = "offline")]
pub const APP_DISPLAY_JA: &str = "なんでも検索くん";

#[cfg(not(feature = "offline"))]
pub const APP_DISPLAY_EN: &str = "SakuFind";
#[cfg(feature = "offline")]
pub const APP_DISPLAY_EN: &str = "AnyDoc Search";

#[cfg(not(feature = "offline"))]
pub const SENDTO_NAME: &str = "SakuFind";
#[cfg(feature = "offline")]
pub const SENDTO_NAME: &str = "なんでも検索くん";

#[cfg(not(feature = "offline"))]
pub const APP_DESCRIPTION: &str = "SakuFind - Fast Local File & Document Cross-Search";
#[cfg(feature = "offline")]
pub const APP_DESCRIPTION: &str = "なんでも検索くん - ローカル爆速ファイル＆文書横断検索";

/// ASCII-only directory name for `%LOCALAPPDATA%\<DATA_DIR_NAME>` and `%TEMP%\<DATA_DIR_NAME>`
/// to avoid non-ASCII path issues with native DLLs or third-party tools.
#[cfg(not(feature = "offline"))]
pub const DATA_DIR_NAME: &str = "SakuFind";
#[cfg(feature = "offline")]
pub const DATA_DIR_NAME: &str = "NandemoKensakuKun";

#[cfg(feature = "offline")]
pub const COMPANY_NAME: &str = "Local Tools";
#[cfg(not(feature = "offline"))]
pub const COMPANY_NAME: &str = "deku";

#[cfg(feature = "offline")]
pub const IS_OFFLINE_BUILD: bool = true;
#[cfg(not(feature = "offline"))]
pub const IS_OFFLINE_BUILD: bool = false;

pub fn display_name(lang: Language) -> &'static str {
    match lang {
        Language::Ja => APP_DISPLAY_JA,
        Language::En => APP_DISPLAY_EN,
    }
}
