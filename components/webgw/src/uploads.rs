use alloc::{borrow::Cow, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use base64::{Engine, engine::general_purpose::STANDARD};
use core::{
    mem,
    sync::atomic::{AtomicUsize, Ordering},
};
use iface_display::{EntryKind, UploadedFile, valid_file_path, valid_workspace_paths};
use serde::Deserialize;

// All connections to one gateway share the reservation. Charge the file name
// and entry as well, so empty files and unfinished drafts also have a bound.
const STAGING_LIMIT: usize = 64 * 1024 * 1024;
const FILE_OVERHEAD: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Chunk<'a> {
    upload: u32,
    file: usize,
    path: String,
    #[serde(default)]
    kind: EntryKind,
    mode: Option<u16>,
    size: usize,
    offset: usize,
    #[serde(borrow)]
    data: Cow<'a, str>,
}

impl Chunk<'_> {
    fn decoded_len(&self) -> Result<usize, &'static str> {
        let data = self.data.as_bytes();
        if data.len() % 4 != 0 {
            return Err("Attachment chunk encoding is invalid");
        }
        let padding = usize::from(data.ends_with(b"=")) + usize::from(data.ends_with(b"=="));
        (data.len() / 4 * 3).checked_sub(padding).ok_or("Attachment chunk encoding is invalid")
    }

    // The file already has room for its declared size. Roll back partial
    // decoder output so a corrected retry sees the last acknowledged prefix.
    fn append_to(&self, output: &mut Vec<u8>, end: usize) -> Result<(), &'static str> {
        let start = output.len();
        output.resize(end, 0);
        if STANDARD.decode_slice(self.data.as_bytes(), &mut output[start..]).ok() != Some(end - start) {
            output.truncate(start);
            return Err("Attachment chunk encoding is invalid");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadRef {
    id: u32,
    files: usize,
}

struct Part {
    file: UploadedFile,
    size: usize,
}

struct Draft {
    files: Vec<Part>,
    pool: Arc<AtomicUsize>,
    reserved: usize,
}

impl Drop for Draft {
    fn drop(&mut self) {
        self.pool.fetch_sub(self.reserved, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Uploads {
    drafts: BTreeMap<u32, Draft>,
    pool: Arc<AtomicUsize>,
}

impl Uploads {
    pub fn new(pool: Arc<AtomicUsize>) -> Self {
        Self {
            drafts: BTreeMap::new(),
            pool,
        }
    }

    pub(crate) fn chunk(&mut self, chunk: Chunk<'_>) -> Result<(), &'static str> {
        if !valid_file_path(&chunk.path)
            || chunk.mode.is_some_and(|m| m > 0o777)
            || (chunk.kind == EntryKind::Directory && chunk.size != 0)
        {
            return Err("Attachment path is invalid");
        }
        let decoded = chunk.decoded_len()?;
        let end = chunk
            .offset
            .checked_add(decoded)
            .ok_or("Attachment fragment out of bounds")?;
        if end > chunk.size || (decoded == 0 && chunk.size != 0) {
            return Err("Attachment fragment length is invalid");
        }
        if let Some(part) = self
            .drafts
            .get_mut(&chunk.upload)
            .and_then(|d| d.files.get_mut(chunk.file))
        {
            if part.size != chunk.size || part.file.path != chunk.path
                || part.file.kind != chunk.kind || part.file.mode != chunk.mode
            {
                return Err("Attachment fragments do not match the file");
            }
            let written = part.file.bytes.len();
            if chunk.offset == written {
                return chunk.append_to(&mut part.file.bytes, end);
            }
            if end <= written {
                let bytes = STANDARD.decode(chunk.data.as_bytes()).map_err(|_| "Attachment chunk encoding is invalid")?;
                if part.file.bytes[chunk.offset..end] == bytes {
                    return Ok(());
                }
            }
            return Err("Attachment fragment offset is invalid");
        }
        let files = self
            .drafts
            .get(&chunk.upload)
            .map_or(&[][..], |d| d.files.as_slice());
        if chunk.file != files.len()
            || chunk.offset != 0
            || files.last().is_some_and(|p| p.size != p.file.bytes.len())
        {
            return Err("Attachment file order is invalid");
        }
        let cost = chunk
            .size
            .checked_add(chunk.path.len() + FILE_OVERHEAD)
            .ok_or("Attachment temporary storage space is insufficient")?;
        self.pool
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(cost).filter(|n| *n <= STAGING_LIMIT)
            })
            .map_err(|_| "Attachment temporary storage space is insufficient")?;
        let mut content = Vec::new();
        if content.try_reserve_exact(chunk.size).is_err() {
            self.pool.fetch_sub(cost, Ordering::Relaxed);
            return Err("Attachment temporary storage space is insufficient");
        }
        if let Err(error) = chunk.append_to(&mut content, end) {
            self.pool.fetch_sub(cost, Ordering::Relaxed);
            return Err(error);
        }
        let draft = self.drafts.entry(chunk.upload).or_insert_with(|| Draft {
            files: Vec::new(),
            pool: self.pool.clone(),
            reserved: 0,
        });
        draft.reserved += cost;
        draft.files.push(Part {
            size: chunk.size,
            file: UploadedFile {
                path: chunk.path,
                kind: chunk.kind,
                mode: chunk.mode,
                bytes: content,
            },
        });
        Ok(())
    }

    pub(crate) fn finish(&mut self, upload: UploadRef) -> Result<Vec<UploadedFile>, &'static str> {
        let draft = self.drafts.get(&upload.id).ok_or("Attachment upload does not exist")?;
        if draft.files.len() != upload.files
            || draft.files.iter().any(|p| p.file.bytes.len() != p.size)
        {
            return Err("Attachment upload is not yet complete");
        }
        if !valid_workspace_paths(
            draft
                .files
                .iter()
                .map(|p| (p.file.path.as_str(), p.file.kind, p.file.mode)),
        ) {
            return Err("Attachment path is invalid, duplicated, or conflicts with file directory");
        }
        let mut draft = self.drafts.remove(&upload.id).unwrap();
        Ok(mem::take(&mut draft.files)
            .into_iter()
            .map(|p| p.file)
            .collect())
    }

    pub(crate) fn discard(&mut self, upload: u32) {
        self.drafts.remove(&upload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_chunk_releases_new_reservation_and_keeps_an_acknowledged_prefix() {
        let mut uploads = Uploads::default();
        let chunk = |offset, data| Chunk {
            upload: 3, file: 0, path: "input".into(), kind: EntryKind::File, mode: None,
            size: 8, offset, data: Cow::Borrowed(data),
        };
        assert!(uploads.chunk(chunk(0, "AQID@@==")).is_err());
        assert_eq!(uploads.pool.load(Ordering::Relaxed), 0);
        uploads.chunk(chunk(0, "AQI=")).unwrap();
        assert!(uploads.chunk(chunk(2, "AwQF@@==")).is_err());
        uploads.chunk(chunk(0, "AQI=")).unwrap();
        uploads.chunk(chunk(2, "AwQFBgcI")).unwrap();
        let files = uploads.finish(UploadRef { id: 3, files: 1 }).unwrap();
        assert_eq!(files[0].bytes, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(uploads.pool.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn retry_preserves_directory_kind_and_permissions() {
        let mut uploads = Uploads::default();
        let entry = |file, path: &str, kind, mode| Chunk {
            upload: 7,
            file,
            path: path.into(),
            kind,
            mode: Some(mode),
            size: 0,
            offset: 0,
            data: "".into(),
        };
        uploads
            .chunk(entry(0, "private", EntryKind::Directory, 0o700))
            .unwrap();
        assert!(
            uploads
                .chunk(entry(0, "private", EntryKind::File, 0o700))
                .is_err()
        );
        assert!(
            uploads
                .chunk(entry(0, "private", EntryKind::Directory, 0o755))
                .is_err()
        );
        uploads
            .chunk(entry(0, "private", EntryKind::Directory, 0o700))
            .unwrap();
        assert!(
            uploads
                .chunk(entry(1, "private/run", EntryKind::File, 0o1000))
                .is_err()
        );
        uploads
            .chunk(entry(1, "private/run", EntryKind::File, 0o750))
            .unwrap();
        let files = uploads.finish(UploadRef { id: 7, files: 2 }).unwrap();
        assert_eq!(
            (files[0].kind, files[0].mode),
            (EntryKind::Directory, Some(0o700))
        );
        assert_eq!(
            (files[1].kind, files[1].mode),
            (EntryKind::File, Some(0o750))
        );
    }
}
