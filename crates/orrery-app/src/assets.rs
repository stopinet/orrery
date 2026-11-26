//! Asset source: Orrery's own icons plus gpui-kit's Lucide catalog.

use std::borrow::Cow;

use gpui_kit::assets::AllAssets;
use gpui_kit::{AssetSource, Result, SharedString};

pub const ORBIT_ICON: &str = "orrery/orbit.svg";

pub struct OrreryAssets;

impl AssetSource for OrreryAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match path {
            ORBIT_ICON => Ok(Some(Cow::Borrowed(include_bytes!(
                "../assets/icons/orrery-orbit.svg"
            )))),
            _ => AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        AllAssets.list(path)
    }
}
