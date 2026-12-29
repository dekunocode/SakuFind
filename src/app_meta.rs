//! Centralized application identity metadata.
//! Update these constants to rename the app before public release with minimal diff.

pub const APP_NAME: &str = "SakuFind";
pub const APP_DESCRIPTION: &str = "SakuFind - Fast Local File & Document Cross-Search";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DATA_DIR_NAME: &str = "SakuFind";

#[cfg(feature = "offline")]
pub const COMPANY_NAME: &str = "Local Tools";
#[cfg(not(feature = "offline"))]
pub const COMPANY_NAME: &str = "deku";

#[cfg(feature = "offline")]
pub const IS_OFFLINE_BUILD: bool = true;
#[cfg(not(feature = "offline"))]
pub const IS_OFFLINE_BUILD: bool = false;
