use fabrica_telemetry::{UiAsset, UiAssetSource};
use rust_embed::Embed;
use std::borrow::Cow;

#[derive(Embed)]
#[folder = "../../webapp/dist"]
pub(crate) struct EmbeddedWebappAssets;

impl UiAssetSource for EmbeddedWebappAssets {
    fn get(&self, path: &str) -> Option<UiAsset> {
        <Self as Embed>::get(path).map(|file| UiAsset {
            data: file.data,
            mime_type: Cow::Owned(file.metadata.mimetype().to_owned()),
        })
    }
}
