//! The pictures shaders import (ISF `IMPORTED`), kept on the GPU once read.
//!
//! A shader's imported picture is a file beside it — a frame's art, a font
//! atlas. It was read, decoded and sent to the GPU each time an effect or
//! an input was made from the shader, on the thread making it: the show
//! waiting, when that is while the show runs. Nothing writes to such a
//! picture once it is sent, so every use of the file can be the one
//! texture, and the file read once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

/// A file as it stood when asked about. The same path with another size or
/// another time of change is another picture: one changed on disk is read
/// again.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PictureFile {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

impl PictureFile {
    /// The file at `path` as it stands now; `None` when that cannot be
    /// told (no file there, no time of change to be had). Its picture is
    /// then read as before and not kept.
    #[must_use]
    pub fn at(path: &Path) -> Option<Self> {
        let about = std::fs::metadata(path).ok()?;
        if !about.is_file() {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            len: about.len(),
            modified: about.modified().ok()?,
        })
    }
}

/// A picture on the GPU. The handles are wgpu's own counted ones: a clone
/// is the same texture, which lives as long as anything holds one.
#[derive(Clone)]
pub struct Picture {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
}

impl Picture {
    /// What it takes on the GPU: four bytes a pixel.
    fn bytes(&self) -> u64 {
        let size = self.texture.size();
        u64::from(size.width) * u64::from(size.height) * 4
    }
}

#[derive(Default)]
struct Kept {
    pictures: HashMap<PictureFile, Picture>,
    bytes: u64,
}

/// The imported pictures on a device, each read once (see
/// `deck::source::load_imported_textures`).
#[derive(Default)]
pub struct ImportedPictures {
    kept: Mutex<Kept>,
    read: AtomicUsize,
}

/// The most kept, in bytes on the GPU. The library's own come to 73 MiB —
/// one frame's art 24, the font atlases the rest. Past this all are let go
/// (those in use stay with their users, and are read again when asked for
/// again) rather than the GPU's memory grow with every picture a long show
/// ever imported. A picture larger than this alone is not kept.
const MOST_BYTES: u64 = 256 * 1024 * 1024;

impl ImportedPictures {
    /// How many pictures were read from their files for this device.
    #[must_use]
    pub fn read(&self) -> usize {
        self.read.load(Ordering::Relaxed)
    }

    /// One more read from its file.
    pub(crate) fn count_read(&self) {
        self.read.fetch_add(1, Ordering::Relaxed);
    }

    /// How many are kept, and their bytes on the GPU.
    #[must_use]
    pub fn holding(&self) -> (usize, u64) {
        let kept = self.lock();
        (kept.pictures.len(), kept.bytes)
    }

    /// A panic elsewhere while the lock was held leaves the map whole (it
    /// is changed in one step at a time): go on with it.
    fn lock(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The picture of `file`, when it is kept.
    #[must_use]
    pub fn kept(&self, file: &PictureFile) -> Option<Picture> {
        self.lock().pictures.get(file).cloned()
    }

    /// Keep `picture` as what `file` holds.
    pub fn keep(&self, file: PictureFile, picture: Picture) {
        self.keep_within(file, picture, MOST_BYTES);
    }

    fn keep_within(&self, file: PictureFile, picture: Picture, most: u64) {
        let bytes = picture.bytes();
        if bytes > most {
            return;
        }
        // What is let go of is dropped after the lock: letting go of a
        // texture is wgpu's work, and nobody else waits for it.
        let mut let_go = Vec::new();
        {
            let mut kept = self.lock();
            if let Some(was) = kept.pictures.remove(&file) {
                kept.bytes -= was.bytes();
                let_go.push(was);
            }
            if kept.bytes + bytes > most {
                let_go.extend(kept.pictures.drain().map(|(_, picture)| picture));
                kept.bytes = 0;
            }
            kept.pictures.insert(file, picture);
            kept.bytes += bytes;
        }
        drop(let_go);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> PictureFile {
        PictureFile {
            path: PathBuf::from(name),
            len: 1,
            modified: SystemTime::UNIX_EPOCH,
        }
    }

    fn picture(context: &crate::renderer::GpuContext, width: u32, height: u32) -> Picture {
        let texture = context.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("a picture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Picture { texture, view }
    }

    /// What is kept is counted in bytes on the GPU: past the most, all are
    /// let go and the new one kept; a picture over the most alone is not
    /// kept, and lets go of nothing; a file kept again counts once.
    #[test]
    fn pictures_are_kept_up_to_so_many_bytes_and_then_begun_again() {
        let Ok(context) = crate::renderer::GpuContext::new_headless() else {
            return;
        };
        let pictures = ImportedPictures::default();
        // 16 x 16 is 1024 bytes; room for three and a half.
        let most = 3600;
        for name in ["a", "b", "c"] {
            pictures.keep_within(file(name), picture(&context, 16, 16), most);
        }
        assert_eq!(pictures.holding(), (3, 3072));
        assert!(pictures.kept(&file("a")).is_some());

        // The same file again is the one picture, not two.
        pictures.keep_within(file("b"), picture(&context, 16, 16), most);
        assert_eq!(pictures.holding(), (3, 3072));

        // Too large to keep at all: nothing changes.
        pictures.keep_within(file("huge"), picture(&context, 32, 32), most);
        assert_eq!(pictures.holding(), (3, 3072));
        assert!(pictures.kept(&file("huge")).is_none());

        // One more than there is room for: begun again with it.
        pictures.keep_within(file("d"), picture(&context, 16, 16), most);
        assert_eq!(pictures.holding(), (1, 1024));
        assert!(pictures.kept(&file("a")).is_none());
        assert!(pictures.kept(&file("d")).is_some());
    }

    /// A file is the picture it was while its size and its time of change
    /// stand; either changed, it is another; and what is not a file is none.
    #[test]
    fn a_file_changed_is_another_picture() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("art.png");
        let write = |text: &[u8], changed: SystemTime| {
            std::fs::write(&path, text).expect("write");
            let file = std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_modified(changed).expect("its time");
        };
        std::fs::write(&path, b"one").expect("write");
        let first = PictureFile::at(&path).expect("a file");
        assert_eq!(PictureFile::at(&path), Some(first.clone()));

        // Another size at the same time; the same size at another time.
        write(b"longer", first.modified);
        assert_ne!(PictureFile::at(&path), Some(first.clone()), "another size");
        write(b"two", first.modified + std::time::Duration::from_secs(5));
        assert_ne!(PictureFile::at(&path), Some(first.clone()), "another time");
        // As it was in both, it is the picture it was.
        write(b"two", first.modified);
        assert_eq!(PictureFile::at(&path), Some(first));

        assert_eq!(PictureFile::at(folder.path()), None, "a folder");
        assert_eq!(PictureFile::at(&folder.path().join("none.png")), None);
    }
}
