//! The MEDIA file store: `/embra/workspace/MEDIA/<id>.<ext>` + `<id>.json`.
//!
//! Inside the tool-layer workspace jail (bind-mounted from DATA at boot,
//! `KG_DUMPS/` precedent) so the model can see and reuse the files, but
//! OWNED by the brain: ids are minted here, files are written atomically,
//! and reads rebuild the path from the validated id + an extension
//! allowlist — never from anything stored in the sidecar — then re-sniff
//! the bytes before serving. A model that edits a sidecar gains nothing.
//!
//! Id grammar (hand-validated, no regex crate):
//! - `att-<YYYYMMDDTHHMMSSZ>-<8 hex>`  operator attachment (normalized)
//! - `gen-<YYYYMMDDTHHMMSSZ>-<8 hex>`  tool-generated image
//! - `view-<16 hex>`                   content-addressed `image_view` copy

use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use embra_tools_core::MediaRefMeta;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::brain::AttachmentRef;
use crate::provider::ir::ImageData;

use super::ingest::{self, ImageKind, IngestError, Normalized};
use super::{MEDIA_INLINE_MAX, MEDIA_LONG_EDGE_MAX, MEDIA_NAME_MAX, MEDIA_UPLOAD_MAX};

/// Production store directory. Full path const per repo precedent
/// (`KG_DUMPS_DIR`); do not widen engineering's `WORKSPACE_ROOT` for this.
pub const MEDIA_DIR: &str = "/embra/workspace/MEDIA";
/// Dev/test override for the store directory (exclusive when set).
pub const MEDIA_DIR_ENV: &str = "EMBRA_MEDIA_DIR";
/// The most of a record that is read. One the store wrote is well under a
/// kilobyte.
const SIDECAR_MAX: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaOrigin {
    Attached,
    Generated,
    Viewed,
}

impl MediaOrigin {
    pub fn prefix(self) -> &'static str {
        match self {
            MediaOrigin::Attached => "att",
            MediaOrigin::Generated => "gen",
            MediaOrigin::Viewed => "view",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MediaOrigin::Attached => "attached",
            MediaOrigin::Generated => "generated",
            MediaOrigin::Viewed => "viewed",
        }
    }
}

/// Sidecar contents. `file` is informational — reads never use it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaMeta {
    pub id: String,
    pub file: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub byte_size: u64,
    pub name: String,
    pub origin: MediaOrigin,
    #[serde(default)]
    pub session: String,
    pub created_at: String,
    pub sha256: String,
    /// The image provider that made a generated picture (`gemini`,
    /// `higgsfield`). Absent on every other file, and on a picture generated
    /// before the record carried it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The provider's model that made a generated picture; absent as
    /// `provider` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl MediaMeta {
    pub fn kind(&self) -> Option<ImageKind> {
        ImageKind::from_media_type(&self.media_type)
    }

    /// Absolute path of the image file (id + allowlisted extension).
    pub fn path_in(&self, dir: &Path) -> PathBuf {
        let ext = self.kind().map(ImageKind::ext).unwrap_or("bin");
        dir.join(format!("{}.{}", self.id, ext))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("{0}")]
    Ingest(#[from] IngestError),
    #[error("invalid media id '{0}'")]
    BadId(String),
    #[error("media '{0}' not found")]
    NotFound(String),
    #[error("media store I/O error: {0}")]
    Io(String),
    #[error("media '{0}' is corrupt: {1}")]
    Corrupt(String, String),
}

/// Validate an id against the grammar and return its origin.
pub fn parse_media_id(id: &str) -> Result<MediaOrigin, MediaError> {
    let bad = || MediaError::BadId(id.to_string());
    if id.len() > 40 || id.is_empty() {
        return Err(bad());
    }
    let (prefix, rest) = id.split_once('-').ok_or_else(bad)?;
    let origin = match prefix {
        "att" => MediaOrigin::Attached,
        "gen" => MediaOrigin::Generated,
        "view" => MediaOrigin::Viewed,
        _ => return Err(bad()),
    };
    let is_hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    match origin {
        MediaOrigin::Viewed => {
            if rest.len() != 16 || !is_hex(rest) {
                return Err(bad());
            }
        }
        MediaOrigin::Attached | MediaOrigin::Generated => {
            // <YYYYMMDDTHHMMSSZ>-<8 hex>
            let (stamp, hex) = rest.split_once('-').ok_or_else(bad)?;
            let stamp_ok = stamp.len() == 16
                && stamp.as_bytes()[8] == b'T'
                && stamp.as_bytes()[15] == b'Z'
                && stamp[..8].bytes().all(|b| b.is_ascii_digit())
                && stamp[9..15].bytes().all(|b| b.is_ascii_digit());
            if !stamp_ok || hex.len() != 8 || !is_hex(hex) {
                return Err(bad());
            }
        }
    }
    Ok(origin)
}

fn new_id(origin: MediaOrigin) -> String {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let rand = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}-{}", origin.prefix(), stamp, &rand[..8])
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// Operator-facing name: basename only, control chars stripped, capped.
pub fn sanitize_name(name: &str, fallback: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    trimmed.chars().take(MEDIA_NAME_MAX).collect()
}

#[derive(Debug, Clone)]
pub struct MediaStore {
    dir: PathBuf,
}

impl MediaStore {
    /// The production store (or the `EMBRA_MEDIA_DIR` override).
    pub fn default_store() -> Self {
        let dir = std::env::var(MEDIA_DIR_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(MEDIA_DIR));
        Self::at(dir)
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The store's directory, made where it is missing. A link in its place
    /// is refused here and by every write.
    pub fn ensure_dir(&self) -> Result<(), MediaError> {
        crate::tools::jail::held_dir(&self.dir).map(drop).map_err(MediaError::Io)
    }

    fn sidecar_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Store normalized bytes. `Viewed` origin is content-addressed and
    /// idempotent: a second view of the same bytes returns the existing
    /// meta without rewriting anything.
    pub async fn put(
        &self,
        origin: MediaOrigin,
        name: &str,
        session: &str,
        normalized: Normalized,
    ) -> Result<MediaMeta, MediaError> {
        self.put_made(origin, name, session, normalized, None).await
    }

    /// Store a generated picture, its record naming the image provider and
    /// the model that made it: with more than one provider the record is
    /// the one place that says which, once the tool's answer is gone.
    pub async fn put_generated(
        &self,
        name: &str,
        session: &str,
        normalized: Normalized,
        provider: &str,
        model: &str,
    ) -> Result<MediaMeta, MediaError> {
        self.put_made(MediaOrigin::Generated, name, session, normalized, Some((provider, model))).await
    }

    async fn put_made(
        &self,
        origin: MediaOrigin,
        name: &str,
        session: &str,
        normalized: Normalized,
        made_by: Option<(&str, &str)>,
    ) -> Result<MediaMeta, MediaError> {
        self.ensure_dir()?;
        let sha = sha256_hex(&normalized.bytes);
        let id = match origin {
            MediaOrigin::Viewed => format!("view-{}", &sha[..16]),
            _ => new_id(origin),
        };
        if origin == MediaOrigin::Viewed
            && let Ok(existing) = self.meta(&id).await
            && existing.sha256 == sha
            && tokio::fs::metadata(existing.path_in(&self.dir)).await.is_ok()
        {
            return Ok(existing);
        }
        let file = format!("{}.{}", id, normalized.kind.ext());
        let meta = MediaMeta {
            id: id.clone(),
            file: file.clone(),
            media_type: normalized.kind.media_type().to_string(),
            width: normalized.width,
            height: normalized.height,
            byte_size: normalized.bytes.len() as u64,
            name: sanitize_name(name, &id),
            origin,
            session: session.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            sha256: sha,
            provider: made_by.map(|(provider, _)| provider.to_string()),
            model: made_by.map(|(_, model)| model.to_string()),
        };
        let path = self.dir.join(&file);
        let sidecar = serde_json::to_vec_pretty(&meta).map_err(|e| MediaError::Io(e.to_string()))?;
        // Both files through the atomic writer: a reader finds a whole image
        // and a whole sidecar, or none. A picture the intelligence makes
        // leaves the databases what every file of its own does.
        for (at, bytes) in [(&path, &normalized.bytes), (&self.sidecar_path(&id), &sidecar)] {
            let written = match origin {
                MediaOrigin::Generated => crate::tools::file_patch::write_atomic_create(at, bytes).await,
                _ => crate::tools::file_patch::write_atomic_to_the_floor(at, bytes).await,
            };
            written.map_err(MediaError::Io)?;
        }
        Ok(meta)
    }

    /// Import an existing image file (operator `/attach <path>`): size
    /// gate → normalize → store as an attachment. Read through the read jail
    /// like `file_read`: absolute paths pass through, relative paths resolve
    /// under the workspace root, and the places the model's readers do not
    /// reach are refused.
    pub async fn import_path(&self, path: &str, session: &str) -> Result<MediaMeta, MediaError> {
        let resolved = resolve_read_path(path);
        let real = crate::tools::jail::readable_at(resolved.clone()).await.map_err(|e| MediaError::Io(e.to_string()))?;
        let md = tokio::fs::metadata(&real)
            .await
            .map_err(|e| MediaError::Io(format!("{}: {e}", resolved.display())))?;
        if !md.is_file() {
            return Err(MediaError::Io(format!("{} is not a file", resolved.display())));
        }
        if md.len() as usize > MEDIA_UPLOAD_MAX {
            return Err(IngestError::TooLarge(md.len() as usize, MEDIA_UPLOAD_MAX).into());
        }
        let bytes = crate::tools::jail::read_whole(&real, MEDIA_UPLOAD_MAX).await.map_err(MediaError::Io)?;
        let normalized = ingest::normalize(bytes).await?;
        let name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image");
        self.put(MediaOrigin::Attached, name, session, normalized).await
    }

    /// An image staged in `session` (`/attach <id>`): a record that names
    /// no session takes this one, so that an image can be traced to the
    /// session it was attached in. The desktop page's upload names none
    /// (the page does not know the console's session) and stages the image
    /// with `/attach <id>`; a record that names a session keeps it.
    pub async fn staged_in(&self, id: &str, session: &str) -> Result<MediaMeta, MediaError> {
        let mut meta = self.meta(id).await?;
        if !meta.session.is_empty() || session.is_empty() {
            return Ok(meta);
        }
        meta.session = session.to_string();
        let sidecar = serde_json::to_vec_pretty(&meta).map_err(|e| MediaError::Io(e.to_string()))?;
        crate::tools::file_patch::write_atomic_to_the_floor(&self.sidecar_path(id), &sidecar)
            .await
            .map_err(MediaError::Io)?;
        Ok(meta)
    }

    pub async fn meta(&self, id: &str) -> Result<MediaMeta, MediaError> {
        parse_media_id(id)?;
        let raw = self.read(id, &self.sidecar_path(id), SIDECAR_MAX).await?;
        let meta: MediaMeta = serde_json::from_slice(&raw)
            .map_err(|e| MediaError::Corrupt(id.to_string(), format!("sidecar: {e}")))?;
        if meta.id != id {
            return Err(MediaError::Corrupt(id.to_string(), "sidecar id mismatch".into()));
        }
        if meta.kind().is_none() {
            return Err(MediaError::Corrupt(id.to_string(), format!("media_type {}", meta.media_type)));
        }
        Ok(meta)
    }

    /// A file of the store, held to the read rule like every file that is
    /// read: the directory is one the file tools write in, and a link can
    /// stand in it.
    async fn read(&self, id: &str, path: &Path, max: usize) -> Result<Vec<u8>, MediaError> {
        match tokio::fs::metadata(path).await {
            Ok(there) if there.len() > max as u64 => Err(MediaError::Corrupt(id.to_string(), "file exceeds the store ceiling".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MediaError::NotFound(id.to_string())),
            _ => crate::tools::jail::read_whole(path, max).await.map_err(MediaError::Io),
        }
    }

    /// Stored bytes, re-sniffed: the on-disk type must match the sidecar.
    pub async fn get(&self, id: &str) -> Result<(MediaMeta, Vec<u8>), MediaError> {
        let meta = self.meta(id).await?;
        let bytes = self.read(id, &meta.path_in(&self.dir), MEDIA_UPLOAD_MAX).await?;
        match ingest::sniff(&bytes) {
            Some(kind) if Some(kind) == meta.kind() => Ok((meta, bytes)),
            Some(kind) => Err(MediaError::Corrupt(
                id.to_string(),
                format!("bytes are {} but sidecar says {}", kind.media_type(), meta.media_type),
            )),
            None => Err(MediaError::Corrupt(id.to_string(), "bytes are not a supported image".into())),
        }
    }

    /// A stored image as a model gets it: in the box and under the size that
    /// every way into the store brings an image to, but for a generated one,
    /// which is kept at full resolution. A GIF stored before uploads became
    /// PNG goes as the PNG of its first frame, which every provider takes
    /// (Gemini takes no GIF). The record is the stored image's own.
    pub async fn get_for_a_model(&self, id: &str) -> Result<(MediaMeta, Normalized), MediaError> {
        let (meta, bytes) = self.get(id).await?;
        let kind = meta.kind().ok_or_else(|| MediaError::Corrupt(id.to_string(), format!("media_type {}", meta.media_type)))?;
        let as_it_is = kind != ImageKind::Gif && bytes.len() <= MEDIA_INLINE_MAX && meta.width.max(meta.height) <= MEDIA_LONG_EDGE_MAX;
        let copy = match as_it_is {
            true => Normalized { bytes, kind, width: meta.width, height: meta.height, transformed: false },
            false => ingest::normalize_stored(bytes).await?,
        };
        Ok((meta, copy))
    }

    /// `(files, bytes)` across the store's image files (sidecars excluded).
    pub async fn usage(&self) -> Result<(usize, u64), MediaError> {
        let mut rd = match tokio::fs::read_dir(&self.dir).await {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(MediaError::Io(e.to_string())),
        };
        let (mut files, mut bytes) = (0usize, 0u64);
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".json") {
                continue;
            }
            if let Ok(md) = entry.metadata().await
                && md.is_file()
            {
                files += 1;
                bytes += md.len();
            }
        }
        Ok((files, bytes))
    }
}

/// `file_read`'s read policy: absolute passes through, relative resolves
/// under the workspace root.
pub(crate) fn resolve_read_path(path: &str) -> PathBuf {
    let trimmed = path.trim();
    if trimmed.starts_with('/') {
        PathBuf::from(trimmed)
    } else {
        Path::new(crate::tools::engineering::WORKSPACE_ROOT).join(trimmed.trim_start_matches("./"))
    }
}

/// The block a model gets of a stored image: the copy made for it
/// ([`MediaStore::get_for_a_model`]), under the stored image's name.
pub fn to_image_data(meta: &MediaMeta, copy: &Normalized) -> ImageData {
    ImageData {
        media_type: copy.kind.media_type().to_string(),
        data_b64: std::sync::Arc::from(STANDARD.encode(&copy.bytes)),
        width: copy.width,
        height: copy.height,
        name: meta.name.clone(),
    }
}

pub fn to_ref_meta(meta: &MediaMeta, dir: &Path, caption: &str) -> MediaRefMeta {
    MediaRefMeta {
        id: meta.id.clone(),
        media_type: meta.media_type.clone(),
        width: meta.width,
        height: meta.height,
        byte_size: meta.byte_size,
        name: meta.name.clone(),
        origin: meta.origin.as_str().to_string(),
        path: meta.path_in(dir).display().to_string(),
        caption: caption.to_string(),
    }
}

pub fn to_attachment_ref(meta: &MediaMeta, dir: &Path) -> AttachmentRef {
    AttachmentRef {
        id: meta.id.clone(),
        name: meta.name.clone(),
        media_type: meta.media_type.clone(),
        width: meta.width,
        height: meta.height,
        bytes: meta.byte_size,
        path: meta.path_in(dir).display().to_string(),
        text: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ingest::tests::png_fixture;

    fn tmp() -> tempfile_dir::TempDir {
        tempfile_dir::TempDir::new("embra-media")
    }

    /// Minimal self-contained temp dir (no tempfile dep in the tree).
    mod tempfile_dir {
        use std::path::{Path, PathBuf};
        pub struct TempDir(PathBuf);
        impl TempDir {
            pub fn new(prefix: &str) -> Self {
                let p = std::env::temp_dir().join(format!(
                    "{}-{}-{}",
                    prefix,
                    std::process::id(),
                    uuid::Uuid::new_v4().simple()
                ));
                std::fs::create_dir_all(&p).unwrap();
                TempDir(std::fs::canonicalize(&p).unwrap())
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    /// While room is short the operator can still show what went wrong, and
    /// the intelligence can look at a picture: what comes in goes on down to
    /// the databases' own floor, and a picture that is made does not.
    #[tokio::test]
    async fn what_an_operator_sends_is_taken_while_room_is_short_and_a_picture_is_not_made() {
        const MIB: u64 = embra_boot::layout::MIB;
        let dir = tmp();
        let store = MediaStore::at(dir.path());
        let picture = || ingest::normalize(png_fixture(8, 8));
        crate::tools::file_copy::full_disk::with(dir.path(), 200 * MIB);
        for origin in [MediaOrigin::Viewed, MediaOrigin::Attached] {
            store.put(origin, "a.png", "main", picture().await.unwrap()).await.unwrap();
        }
        let sent = store.put(MediaOrigin::Attached, "a.png", "", picture().await.unwrap()).await.unwrap();
        assert_eq!(store.staged_in(&sent.id, "main").await.unwrap().session, "main");
        let refused = store.put_generated("a.png", "main", picture().await.unwrap(), "gemini", "a-model").await.unwrap_err().to_string();
        assert!(refused.contains("no room: "), "{refused}");
        let texts = crate::media::text::UploadsDir::at(dir.path().join("uploads"));
        texts.store_text("log.txt", b"what went wrong").await.unwrap();

        crate::tools::file_copy::full_disk::with(dir.path(), embra_boot::layout::DATABASE_FLOOR_MIB * MIB);
        assert!(store.put(MediaOrigin::Attached, "b.png", "main", picture().await.unwrap()).await.is_err_and(|e| e.to_string().contains("no room: ")));
        assert!(texts.store_text("log.txt", b"what went wrong").await.is_err());
    }

    #[test]
    fn media_id_grammar_accepts_att_gen_view_and_rejects_traversal() {
        assert_eq!(parse_media_id("att-20260820T153012Z-1a2b3c4d").unwrap(), MediaOrigin::Attached);
        assert_eq!(parse_media_id("gen-20260820T153012Z-deadbeef").unwrap(), MediaOrigin::Generated);
        assert_eq!(parse_media_id("view-0123456789abcdef").unwrap(), MediaOrigin::Viewed);
        for bad in [
            "",
            "att",
            "att-",
            "../../etc/passwd",
            "att-20260820T153012Z-1a2b3c4d/../x",
            "att-20260820T153012Z-1A2B3C4D", // uppercase hex
            "att-20260820X153012Z-1a2b3c4d",
            "att-20260820T153012Z-1a2b3c4",
            "view-0123456789abcde",
            "view-0123456789abcdefg",
            "xyz-20260820T153012Z-1a2b3c4d",
            "gen-20260820T153012Z-1a2b3c4d.png",
            "att-20260820T153012Z-1a2b3c4d-extra-long-id-here",
        ] {
            assert!(parse_media_id(bad).is_err(), "should reject {bad:?}");
        }
        let minted = new_id(MediaOrigin::Attached);
        assert_eq!(parse_media_id(&minted).unwrap(), MediaOrigin::Attached);
    }

    #[test]
    fn sanitize_name_strips_paths_and_controls() {
        assert_eq!(sanitize_name("/tmp/../photo.jpg", "id"), "photo.jpg");
        assert_eq!(sanitize_name("C:\\Users\\x\\shot.png", "id"), "shot.png");
        assert_eq!(sanitize_name("a\u{1b}[31mb.png", "id"), "a[31mb.png");
        assert_eq!(sanitize_name("   ", "att-x"), "att-x");
        assert_eq!(sanitize_name(&"n".repeat(500), "id").chars().count(), MEDIA_NAME_MAX);
    }

    /// The tools can rename the store's directory and move a link to its
    /// name. What the store writes would follow it, out of the workspace:
    /// nothing is written through a link, and the refusal says what stands
    /// there.
    #[tokio::test]
    async fn a_link_in_the_place_of_the_store_is_written_through_by_nothing() {
        let (dir, outside) = (tmp(), tmp());
        let store = MediaStore::at(dir.path().join("MEDIA"));
        let picture = || ingest::normalize_blocking(png_fixture(4, 3)).unwrap();
        let kept = store.put(MediaOrigin::Attached, "a.png", "", picture()).await.unwrap();
        std::fs::rename(store.dir(), dir.path().join("elsewhere")).unwrap();
        for file in [&kept.file, &format!("{}.json", kept.id)] {
            std::fs::copy(dir.path().join("elsewhere").join(file), outside.path().join(file)).unwrap();
        }
        std::os::unix::fs::symlink(outside.path(), store.dir()).unwrap();
        let before = std::fs::read(outside.path().join(format!("{}.json", kept.id))).unwrap();
        for refused in [
            store.put(MediaOrigin::Viewed, "b.png", "main", picture()).await,
            store.put_generated("c.png", "main", picture(), "gemini", "a-model").await,
            store.staged_in(&kept.id, "main").await,
        ] {
            let said = refused.unwrap_err().to_string();
            assert!(said.contains("MEDIA is a link") && said.contains("nothing is written"), "{said}");
        }
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 2, "nothing new where the link leads");
        assert_eq!(std::fs::read(outside.path().join(format!("{}.json", kept.id))).unwrap(), before);
        // With the link gone the directory is made again.
        std::fs::remove_file(store.dir()).unwrap();
        store.put(MediaOrigin::Viewed, "b.png", "main", picture()).await.unwrap();
    }

    #[tokio::test]
    async fn put_writes_file_and_sidecar_atomically_and_get_round_trips() {
        let dir = tmp();
        let store = MediaStore::at(dir.path());
        let n = ingest::normalize_blocking(png_fixture(5, 3)).unwrap();
        let meta = store.put(MediaOrigin::Attached, "shot.png", "main", n).await.unwrap();
        assert_eq!(meta.origin, MediaOrigin::Attached);
        assert_eq!((meta.width, meta.height), (5, 3));
        assert_eq!(meta.name, "shot.png");
        assert!(meta.path_in(dir.path()).exists());
        assert!(dir.path().join(format!("{}.json", meta.id)).exists());
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let (got, bytes) = store.get(&meta.id).await.unwrap();
        assert_eq!(got, meta);
        assert_eq!(bytes, png_fixture(5, 3));
        let (files, total) = store.usage().await.unwrap();
        assert_eq!(files, 1);
        assert_eq!(total, bytes.len() as u64);
    }

    /// A generated picture's record names the provider and the model that
    /// made it. No other file's record carries the two fields at all, and a
    /// record written before they existed reads as it did.
    #[tokio::test]
    async fn a_generated_pictures_record_names_who_made_it_and_no_other_record_does() {
        let dir = tmp();
        let store = MediaStore::at(dir.path());
        let picture = || ingest::normalize_blocking(png_fixture(4, 3)).unwrap();
        let made = store.put_generated("a-lighthouse.png", "main", picture(), "higgsfield", "xai/grok-imagine-image-2.0").await.unwrap();
        assert_eq!(made.origin, MediaOrigin::Generated);
        assert!(made.id.starts_with("gen-"));
        assert_eq!((made.provider.as_deref(), made.model.as_deref()), (Some("higgsfield"), Some("xai/grok-imagine-image-2.0")));
        let record = |id: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(dir.path().join(format!("{id}.json"))).unwrap()).unwrap()
        };
        let on_disk = record(&made.id);
        assert_eq!(on_disk["provider"], "higgsfield");
        assert_eq!(on_disk["model"], "xai/grok-imagine-image-2.0");
        assert_eq!(store.meta(&made.id).await.unwrap(), made, "the record reads back whole");
        for origin in [MediaOrigin::Attached, MediaOrigin::Viewed, MediaOrigin::Generated] {
            let plain = store.put(origin, "shot.png", "main", picture()).await.unwrap();
            assert_eq!((plain.provider.as_deref(), plain.model.as_deref()), (None, None), "{origin:?}");
            let on_disk = record(&plain.id);
            assert!(on_disk.get("provider").is_none() && on_disk.get("model").is_none(), "{origin:?}: {on_disk}");
        }
        // A record from before the fields: it has neither, and reads.
        let side = dir.path().join(format!("{}.json", made.id));
        let mut older = on_disk;
        older.as_object_mut().unwrap().remove("provider");
        older.as_object_mut().unwrap().remove("model");
        std::fs::write(&side, serde_json::to_vec(&older).unwrap()).unwrap();
        let read = store.meta(&made.id).await.unwrap();
        assert_eq!((read.provider, read.model), (None, None));
        assert_eq!(store.get(&made.id).await.unwrap().1, png_fixture(4, 3));
    }

    #[tokio::test]
    async fn get_refuses_sidecar_pointing_outside_allowlist_and_resniffs() {
        let dir = tmp();
        let store = MediaStore::at(dir.path());
        let n = ingest::normalize_blocking(png_fixture(2, 2)).unwrap();
        let meta = store.put(MediaOrigin::Generated, "g.png", "", n).await.unwrap();
        // Tamper 1: sidecar claims an unsupported type (would be a path escape).
        let side = dir.path().join(format!("{}.json", meta.id));
        let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&side).unwrap()).unwrap();
        doc["media_type"] = serde_json::json!("text/html");
        std::fs::write(&side, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(matches!(store.get(&meta.id).await, Err(MediaError::Corrupt(..))));
        // Tamper 2: sidecar says jpeg, bytes are png → re-sniff catches it.
        doc["media_type"] = serde_json::json!("image/jpeg");
        std::fs::write(&side, serde_json::to_vec(&doc).unwrap()).unwrap();
        std::fs::write(dir.path().join(format!("{}.jpg", meta.id)), png_fixture(2, 2)).unwrap();
        assert!(matches!(store.get(&meta.id).await, Err(MediaError::Corrupt(..))));
        // A link where a file of the store stood is held to the read rule,
        // and so is what the file holds by now to its limit.
        let (image, status) = (dir.path().join(format!("{}.png", meta.id)), "/proc/self/status");
        doc["media_type"] = serde_json::json!("image/png");
        std::fs::write(&side, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(store.get(&meta.id).await.is_ok());
        for file in [&image, &side] {
            std::fs::remove_file(file).unwrap();
            std::os::unix::fs::symlink(status, file).unwrap();
            let refused = store.get(&meta.id).await.unwrap_err();
            assert!(matches!(&refused, MediaError::Io(why) if why.contains("the process tables; nothing is read")), "{}: {refused}", file.display());
        }
        std::fs::remove_file(&side).unwrap();
        std::fs::write(&side, vec![b' '; SIDECAR_MAX + 1]).unwrap();
        assert!(matches!(store.meta(&meta.id).await, Err(MediaError::Corrupt(_, why)) if why.contains("ceiling")));
        // Unknown id → NotFound; bad id → BadId.
        assert!(matches!(store.get("gen-20260820T000000Z-00000000").await, Err(MediaError::NotFound(_))));
        assert!(matches!(store.get("../x").await, Err(MediaError::BadId(_))));
    }

    #[tokio::test]
    async fn view_ids_are_content_addressed_and_idempotent() {
        let dir = tmp();
        let store = MediaStore::at(dir.path());
        let n1 = ingest::normalize_blocking(png_fixture(3, 3)).unwrap();
        let a = store.put(MediaOrigin::Viewed, "diagram.png", "", n1).await.unwrap();
        let n2 = ingest::normalize_blocking(png_fixture(3, 3)).unwrap();
        let b = store.put(MediaOrigin::Viewed, "diagram-copy.png", "", n2).await.unwrap();
        assert_eq!(a, b, "same bytes → same id, first meta kept");
        assert!(a.id.starts_with("view-"));
        assert_eq!(store.usage().await.unwrap().0, 1);
    }

    #[tokio::test]
    async fn import_path_size_gate_and_type_gate() {
        let dir = tmp();
        let store = MediaStore::at(dir.path());
        let src = dir.path().join("big.png");
        let mut big = png_fixture(2, 2);
        big.resize(MEDIA_UPLOAD_MAX + 1, 0);
        std::fs::write(&src, &big).unwrap();
        assert!(matches!(
            store.import_path(src.to_str().unwrap(), "s").await,
            Err(MediaError::Ingest(IngestError::TooLarge(..)))
        ));
        let svg = dir.path().join("x.png");
        std::fs::write(&svg, b"<svg/>").unwrap();
        assert!(matches!(
            store.import_path(svg.to_str().unwrap(), "s").await,
            Err(MediaError::Ingest(IngestError::NotAnImage))
        ));
        let ok = dir.path().join("ok.png");
        std::fs::write(&ok, png_fixture(4, 4)).unwrap();
        let meta = store.import_path(ok.to_str().unwrap(), "s").await.unwrap();
        assert_eq!(meta.name, "ok.png");
        assert_eq!(meta.session, "s");
        // An image stored with no session (the desktop page's upload) takes
        // the one it is staged in; a session once named is kept.
        let unassociated = store.import_path(ok.to_str().unwrap(), "").await.unwrap();
        assert_eq!(unassociated.session, "");
        assert_eq!(store.staged_in(&unassociated.id, "docs").await.unwrap().session, "docs");
        assert_eq!(store.meta(&unassociated.id).await.unwrap().session, "docs", "the record on disk names it");
        assert_eq!(store.staged_in(&unassociated.id, "other").await.unwrap().session, "docs");
        assert_eq!(store.staged_in(&meta.id, "other").await.unwrap().session, "s");
    }
}
