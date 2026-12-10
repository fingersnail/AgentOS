use alloc::{collections::BTreeMap, string::String};
use iface_display::DisplayAsset;
use iface_object::{ContentHash, ObjectError, ObjectStore};
use serde::{Deserialize, Serialize};

use super::format::{PACKAGE, decode, encode};

#[derive(Serialize, Deserialize)]
struct File {
    media_type: String,
    hash: [u8; 32],
}

type Manifest = BTreeMap<String, File>;

pub(crate) fn valid_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name
            .bytes()
            .any(|b| b.is_ascii_control() || b == b'/' || b == b'\\')
}

fn valid_path(path: &str) -> bool {
    path.split('/').all(valid_segment)
}

pub(crate) fn valid_media_type(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (32..127).contains(&b))
}

fn validate(manifest: &Manifest) -> Result<(), ObjectError> {
    let entry = manifest.get("index.html").ok_or(ObjectError::InvalidData)?;
    if !entry
        .media_type
        .split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/html"))
        || manifest
            .iter()
            .any(|(path, file)| !valid_path(path) || !valid_media_type(&file.media_type))
    {
        return Err(ObjectError::InvalidData);
    }
    Ok(())
}

pub(super) fn pack(
    store: &dyn ObjectStore,
    assets: impl IntoIterator<Item = (String, DisplayAsset)>,
) -> Result<ContentHash, ObjectError> {
    let mut files = Manifest::new();
    for (path, asset) in assets {
        if !valid_path(&path) || !valid_media_type(&asset.media_type) || files.contains_key(&path) {
            return Err(ObjectError::InvalidData);
        }
        let hash = store.put_block(&asset.body)?;
        files.insert(
            path,
            File {
                media_type: asset.media_type,
                hash: hash.0,
            },
        );
    }
    validate(&files)?;
    store.put_block(&encode(PACKAGE, &files)?)
}

fn manifest(store: &dyn ObjectStore, hash: ContentHash) -> Result<Manifest, ObjectError> {
    let files = decode(PACKAGE, &store.get_block(hash)?)?;
    validate(&files)?;
    Ok(files)
}

pub(super) fn check_complete(
    store: &dyn ObjectStore,
    hash: ContentHash,
) -> Result<(), ObjectError> {
    for file in manifest(store, hash)?.values() {
        store.get_block(ContentHash(file.hash))?;
    }
    Ok(())
}

pub(super) fn read(
    store: &dyn ObjectStore,
    hash: ContentHash,
    path: &str,
) -> Result<DisplayAsset, ObjectError> {
    if !valid_path(path) {
        return Err(ObjectError::InvalidData);
    }
    let file = manifest(store, hash)?
        .remove(path)
        .ok_or(ObjectError::NotFound)?;
    Ok(DisplayAsset {
        media_type: file.media_type,
        body: store.get_block(ContentHash(file.hash))?,
    })
}
