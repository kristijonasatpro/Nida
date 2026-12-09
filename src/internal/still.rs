//! A still: the picture Preview or Main shows, saved as a JPEG.
//!
//! Asked for with the camera button under a monitor (`SaveStill`). The
//! asking only takes a place ([`Stills::ask`]). Once the show's next frame
//! is drawn its picture is copied on the GPU — one copy, into a buffer of
//! its own ([`Stills::take`]) — and all the rest is a thread's work: waiting
//! for that copy, turning its linear light into the sRGB bytes the monitors
//! show, the JPEG, the file. The GPU's buffer is let go before the file is
//! written, and nothing of the show waits for any of it: the first time Nida
//! writes into Downloads macOS may ask the user, and holds whoever writes
//! till answered.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// How good the JPEG is, of 100.
const QUALITY: u8 = 92;
/// How many stills may be on their way to their files at once — Preview's
/// and Main's, one after the other. Each holds its picture in memory, and a
/// camera button held down by a book must not fill it; a still whose file
/// macOS holds up keeps its place till the user answers.
const MOST_AT_ONCE: usize = 2;
/// The largest picture a still is made of, by the bytes of its copy off the
/// GPU: a 5K show's takes 118 MB, and two of an 8K show's, with what they are
/// turned into, would take two thirds of a gigabyte beside a running show.
const MOST_BYTES: u64 = 128 << 20;
/// How long the GPU is given to hand a copied picture over.
const GPU_PATIENCE: Duration = Duration::from_secs(10);
/// How long the thread saving a still waits for the GPU's word between its
/// own looks at the device (see [`wait_for`]).
const LOOK_EVERY: Duration = Duration::from_millis(25);
/// How many pictures of one name — one second's — are numbered apart.
const MOST_OF_A_SECOND: u32 = 99;

/// What became of one still asked for.
#[derive(Debug)]
pub struct Outcome {
    /// Whose picture: "Main", "Preview".
    pub what: String,
    /// The file it is in, or why there is none, in words.
    pub saved: Result<PathBuf, String>,
    /// Asked for quietly (see [`Asked::quietly`]).
    pub quiet: bool,
}

/// The stills on their way to their files, and what became of each.
pub struct Stills {
    done: Sender<Outcome>,
    landed: Receiver<Outcome>,
    under_way: Arc<AtomicUsize>,
}

impl Default for Stills {
    fn default() -> Self {
        let (done, landed) = std::sync::mpsc::channel();
        Self {
            done,
            landed,
            under_way: Arc::default(),
        }
    }
}

/// One of the [`MOST_AT_ONCE`] places, given back when dropped.
struct Place(Arc<AtomicUsize>);

impl Place {
    fn take(under_way: &Arc<AtomicUsize>) -> Option<Self> {
        under_way
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < MOST_AT_ONCE).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(under_way)))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A still asked for, its picture not yet copied: whose it is, where its
/// file goes, when it was asked for — its file is named for that — and its
/// place among those under way.
pub struct Asked {
    what: String,
    folder: PathBuf,
    at: SystemTime,
    place: Place,
    quiet: bool,
}

impl Asked {
    /// Asked for by a program, not the operator: saved, no notice of it
    /// wanted (one that is not saved is still said).
    #[must_use]
    pub fn quietly(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }
}

/// A picture copied off the GPU: its size, and how long a row is in the
/// buffer it was copied into (wgpu pads each row).
#[derive(Clone, Copy)]
struct Shape {
    width: u32,
    height: u32,
    padded_row: u32,
}

impl Shape {
    fn of(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            padded_row: (width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
        }
    }

    /// The bytes of the buffer such a picture is copied into, when a still
    /// is made of one that large: no larger than the GPU gives buffers
    /// (`gpu_gives` bytes), nor than [`MOST_BYTES`].
    fn bytes_within(self, gpu_gives: u64) -> Result<u64, String> {
        let bytes = u64::from(self.padded_row) * u64::from(self.height);
        let most = gpu_gives.min(MOST_BYTES);
        if bytes > most {
            return Err(format!(
                "a picture of {}×{} is too large for a still ({} MB to copy off the GPU, {} MB \
                 at the most)",
                self.width,
                self.height,
                bytes >> 20,
                most >> 20
            ));
        }
        Ok(bytes)
    }
}

impl Stills {
    /// Ask for a still of `what` ("Main", "Preview") into `folder`: a place
    /// among those under way, held till its file is written or it fails.
    ///
    /// # Errors
    ///
    /// In words, when as many as may be are under way already.
    pub fn ask(&self, what: &str, folder: PathBuf) -> Result<Asked, String> {
        let Some(place) = Place::take(&self.under_way) else {
            return Err("the pictures asked for before it are still being saved".into());
        };
        Ok(Asked {
            what: what.to_string(),
            folder,
            at: SystemTime::now(),
            place,
            quiet: false,
        })
    }

    /// No still comes of `asked`: said as a file that could not be written
    /// is, and its place given back.
    pub fn fail(&self, asked: Asked, why: impl Into<String>) {
        let why = why.into();
        log::warn!("Still of {} not saved: {why}", asked.what);
        let _ = self.done.send(Outcome {
            what: asked.what,
            saved: Err(why),
            quiet: asked.quiet,
        });
    }

    /// Save the picture in `texture` — as it is now, a frame just drawn — as
    /// the still `asked` for: a JPEG named for whose it is and the time it
    /// was asked for. Copies it on the GPU and comes back; what became of it
    /// is in [`Self::landed`] later, whether a file or why there is none.
    pub fn take(&self, gpu: &crate::renderer::GpuContext, texture: &wgpu::Texture, asked: Asked) {
        let shape = Shape::of(texture.width(), texture.height());
        let bytes = if texture.format() == wgpu::TextureFormat::Rgba16Float {
            shape.bytes_within(gpu.device.limits().max_buffer_size)
        } else {
            Err(format!(
                "its picture is kept as {:?}, which no still is made of",
                texture.format()
            ))
        };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(why) => return self.fail(asked, why),
        };
        // A fault of the GPU's at any of this — no memory for the buffer, a
        // copy it will not make — is this still's alone: caught in scopes
        // of this thread's own, where no fault of the show's can be taken
        // for it and none is kept from the show's own notice; said, and no
        // picture made of a buffer left as it was made, all clear.
        let scopes = [
            wgpu::ErrorFilter::Validation,
            wgpu::ErrorFilter::OutOfMemory,
            wgpu::ErrorFilter::Internal,
        ]
        .map(|errors| gpu.device.push_error_scope(errors));
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Still"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Still copy"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(shape.padded_row),
                    rows_per_image: Some(shape.height),
                },
            },
            wgpu::Extent3d {
                width: shape.width,
                height: shape.height,
                depth_or_array_layers: 1,
            },
        );
        gpu.submit(Some(encoder.finish()));
        let mut refused = None;
        // Popped in the reverse of the order they were pushed in.
        for scope in scopes.into_iter().rev() {
            if let Some(error) = pollster::block_on(scope.pop()) {
                refused.get_or_insert(error);
            }
        }
        if let Some(error) = refused {
            // What wgpu says runs over lines: here it is one.
            let said = error.to_string();
            let said: Vec<&str> = said.split_whitespace().collect();
            return self.fail(
                asked,
                format!("the GPU would not copy the picture: {}", said.join(" ")),
            );
        }
        let (mapped, is_mapped) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = mapped.send(result);
            });
        let device = gpu.device.clone();
        let done = self.done.clone();
        let (what, quiet) = (asked.what.clone(), asked.quiet);
        let spawned = std::thread::Builder::new()
            .name("still".into())
            .spawn(move || {
                let Asked {
                    what,
                    folder,
                    at,
                    place,
                    quiet,
                } = asked;
                // Should any of it fall over — wgpu's part, the JPEG's — that
                // is this still's failure, said as any other: not a thread
                // gone without a word.
                let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    tests::fall_if_told(&what);
                    let rgb = wait_for(&device, &is_mapped).and_then(|()| srgb_of(&buffer, shape));
                    // The GPU's part is over: nothing of it is held while
                    // the file is written, which macOS may hold up a long
                    // while.
                    drop((buffer, device));
                    rgb.and_then(|rgb| jpeg_of(&rgb, shape)).and_then(|jpeg| {
                        let at =
                            chrono::DateTime::<chrono::Local>::from(at).format("%Y-%m-%d %H.%M.%S");
                        write_new(&folder, &format!("Nida {what} {at}"), &jpeg)
                    })
                }))
                .unwrap_or_else(|_| {
                    Err("the thread saving it fell over (the log says where)".into())
                });
                match &saved {
                    Ok(path) => log::info!("Still of {what} saved: {}", path.display()),
                    Err(why) => log::warn!("Still of {what} not saved: {why}"),
                }
                // Its place first, then the word: whoever hears of it can
                // ask for the next at once.
                drop(place);
                let _ = done.send(Outcome { what, saved, quiet });
            });
        if let Err(e) = spawned {
            // The asking went with the thread that was not made, its place
            // given back with it.
            let why = format!("no thread to save it on: {e}");
            log::warn!("Still of {what} not saved: {why}");
            let _ = self.done.send(Outcome {
                what,
                saved: Err(why),
                quiet,
            });
        }
    }

    /// What became of the stills finished since this was last asked.
    pub fn landed(&self) -> Vec<Outcome> {
        self.landed.try_iter().collect()
    }
}

/// Wait till the GPU has copied the picture and the buffer can be read.
/// Its word comes when the device is looked at (polled), which the show
/// does every frame it waits for the GPU; where nothing does — no window,
/// nothing read back — this looks itself, now and then, and never waits
/// inside wgpu, whose device lock a wait would hold against the show's
/// frames.
fn wait_for(
    device: &wgpu::Device,
    is_mapped: &Receiver<Result<(), wgpu::BufferAsyncError>>,
) -> Result<(), String> {
    let asked = Instant::now();
    loop {
        match is_mapped.recv_timeout(LOOK_EVERY) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => return Err(format!("the GPU did not hand the picture over: {e}")),
            Err(RecvTimeoutError::Timeout) if asked.elapsed() < GPU_PATIENCE => {
                let _ = device.poll(wgpu::PollType::Poll);
            }
            Err(_) => {
                return Err(format!(
                    "the GPU did not hand the picture over in {} seconds",
                    GPU_PATIENCE.as_secs()
                ))
            }
        }
    }
}

/// The picture in the mapped `buffer` as sRGB bytes, three a pixel, row
/// after row with no padding. The buffer is unmapped again.
fn srgb_of(buffer: &wgpu::Buffer, shape: Shape) -> Result<Vec<u8>, String> {
    let rgb = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| format!("the picture copied could not be read: {e}"))
        .and_then(|rows| srgb_of_rows(&rows, shape));
    buffer.unmap();
    rgb
}

/// sRGB bytes, three a pixel, of rows of linear-light RGBA half floats, each
/// row `shape.padded_row` bytes on from the one before. As the monitors'
/// own pictures are made (`gamma_from_linear_rgb` in the runner's
/// `preview`): each colour kept between none and all and given the sRGB
/// curve; how see-through a pixel is is left out — the picture stands on
/// black, as an output shows it. With no memory for them: said, not fallen
/// over.
fn srgb_of_rows(rows: &[u8], shape: Shape) -> Result<Vec<u8>, String> {
    let table = srgb_of_half();
    let (width, height) = (shape.width as usize, shape.height as usize);
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(width * height * 3)
        .map_err(|_| "there is no memory to turn the picture into a JPEG".to_string())?;
    for row in rows.chunks(shape.padded_row as usize).take(height) {
        for pixel in row.as_chunks::<8>().0.iter().take(width) {
            for colour in pixel[..6].as_chunks::<2>().0 {
                rgb.push(table[usize::from(u16::from_le_bytes(*colour))]);
            }
        }
    }
    Ok(rgb)
}

/// The sRGB byte of every half float there is, by its bits.
fn srgb_of_half() -> &'static [u8] {
    static TABLE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        (0..=u16::MAX)
            .map(|bits| srgb_of_linear(half::f16::from_bits(bits).to_f32()))
            .collect()
    })
}

/// The sRGB byte (IEC 61966-2-1) of one linear-light value: under none is
/// none, over all is all, not a number is none.
fn srgb_of_linear(linear: f32) -> u8 {
    let encoded = if linear < 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    // The cast keeps it a byte: under 0 is 0, over 255 is 255, and what is
    // no number is 0.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let byte = (encoded * 255.0).round() as u8;
    byte
}

/// The JPEG of `rgb`, sRGB bytes three a pixel.
fn jpeg_of(rgb: &[u8], shape: Shape) -> Result<Vec<u8>, String> {
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, QUALITY)
        .encode(
            rgb,
            shape.width,
            shape.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("no JPEG could be made of it: {e}"))?;
    Ok(jpeg)
}

/// Write `bytes` into a new file `<stem>.jpg` in `folder`, and say which.
/// Never over a file that is there: a name taken — a second still of the
/// same second — gets a number, `<stem> (2).jpg`. A file begun and not
/// finished is taken away again.
fn write_new(folder: &Path, stem: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;
    for n in 1..=MOST_OF_A_SECOND {
        let name = if n == 1 {
            format!("{stem}.jpg")
        } else {
            format!("{stem} ({n}).jpg")
        };
        let path = folder.join(name);
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(why_not(folder, &e)),
        };
        if let Err(e) = file.write_all(bytes) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(why_not(folder, &e));
        }
        return Ok(path);
    }
    Err(format!(
        "{} pictures named “{stem}” are in {} already",
        MOST_OF_A_SECOND,
        folder.display()
    ))
}

/// Why a still could not be written into `folder`, with what to do about it
/// where macOS keeps the folder from Nida.
fn why_not(folder: &Path, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => format!(
            "Nida may not write into {} ({e}) — if macOS keeps the folder from it, allow it in \
             System Settings → Privacy & Security → Files and Folders → Nida",
            folder.display()
        ),
        std::io::ErrorKind::NotFound => format!("there is no folder {}", folder.display()),
        _ => format!("{} could not be written into: {e}", folder.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whose still falls over on its thread, for the test of that.
    const FALLS_OVER: &str = "a still that falls over";

    /// The thread saving a still of that name falls over here: for the
    /// test of such a fall.
    pub(super) fn fall_if_told(what: &str) {
        assert!(what != FALLS_OVER, "asked to fall over");
    }

    /// Rows as the GPU copies them: each pixel's four half floats, each row
    /// padded with bytes that are no picture.
    fn rows_of(pixels: &[[f32; 4]], shape: Shape) -> Vec<u8> {
        let mut rows = Vec::new();
        for row in pixels.chunks(shape.width as usize) {
            let from = rows.len();
            for pixel in row {
                for value in pixel {
                    rows.extend_from_slice(&half::f16::from_f32(*value).to_bits().to_le_bytes());
                }
            }
            rows.resize(from + shape.padded_row as usize, 0xEE);
        }
        rows
    }

    #[test]
    fn linear_light_becomes_the_srgb_bytes_the_monitors_show() {
        for (linear, byte) in [
            (0.0, 0),
            (1.0, 255),
            (0.5, 188),
            (0.18, 118),
            (0.002, 7),
            // Out of range, and no number at all.
            (-0.5, 0),
            (4.0, 255),
            (f32::INFINITY, 255),
            (f32::NEG_INFINITY, 0),
            (f32::NAN, 0),
        ] {
            assert_eq!(srgb_of_linear(linear), byte, "{linear}");
        }
        // The table says the same of a half float, by its bits.
        let table = srgb_of_half();
        assert_eq!(table.len(), 65_536);
        for value in [0.0_f32, 0.18, 0.5, 1.0, 2.0, -1.0] {
            let bits = half::f16::from_f32(value).to_bits();
            assert_eq!(table[usize::from(bits)], srgb_of_linear(value), "{value}");
        }
    }

    /// A width whose rows the GPU pads (3 pixels: 24 bytes in a row of 256):
    /// the padding is no part of the picture, and neither is how see-through
    /// a pixel is.
    #[test]
    fn rows_are_read_without_their_padding_and_stand_on_black() {
        let shape = Shape::of(3, 2);
        assert_eq!(shape.padded_row, 256);
        let pixels = [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [0.5, 0.5, 0.5, 1.0],
            // Half see-through, its colours already weighed by that.
            [0.18, 0.18, 0.18, 0.5],
            [0.0, 0.0, 0.0, 0.0],
        ];
        let rgb = srgb_of_rows(&rows_of(&pixels, shape), shape).expect("memory for six pixels");
        assert_eq!(
            rgb,
            [
                255, 0, 0, 0, 255, 0, 0, 0, 255, // the first row
                188, 188, 188, 118, 118, 118, 0, 0, 0, // the second
            ]
        );
    }

    #[test]
    fn a_still_is_never_written_over_another() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_new(dir.path(), "Nida Main 2026-11-21 09.00.00", b"one").unwrap();
        let second = write_new(dir.path(), "Nida Main 2026-11-21 09.00.00", b"two").unwrap();
        let third = write_new(dir.path(), "Nida Main 2026-11-21 09.00.00", b"three").unwrap();
        assert_eq!(
            first.file_name().unwrap(),
            "Nida Main 2026-11-21 09.00.00.jpg"
        );
        assert_eq!(
            second.file_name().unwrap(),
            "Nida Main 2026-11-21 09.00.00 (2).jpg"
        );
        assert_eq!(
            third.file_name().unwrap(),
            "Nida Main 2026-11-21 09.00.00 (3).jpg"
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        assert_eq!(std::fs::read(&third).unwrap(), b"three");
    }

    #[test]
    fn a_folder_that_is_not_there_is_said_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("not here");
        let why = write_new(&gone, "Nida Main", b"x").unwrap_err();
        assert!(
            why.contains("there is no folder") && why.contains("not here"),
            "{why}"
        );
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "nothing left behind"
        );
    }

    /// As many as may be are asked for; one more is refused in words, till
    /// one of them is done with — here one that fails, which is said.
    #[test]
    fn only_so_many_are_under_way_at_once() {
        let stills = Stills::default();
        let folder = || PathBuf::from("/nowhere");
        let mut asked: Vec<_> = (0..MOST_AT_ONCE)
            .map(|_| stills.ask("Main", folder()).expect("a place"))
            .collect();
        let why = stills
            .ask("Preview", folder())
            .err()
            .expect("one more than the most");
        assert!(why.contains("still being saved"), "{why}");
        stills.fail(asked.pop().unwrap(), "its channel is gone");
        let said = stills.landed();
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].what, "Main");
        assert_eq!(said[0].saved.as_ref().unwrap_err(), "its channel is gone");
        assert!(
            stills.ask("Preview", folder()).is_ok(),
            "its place given back, taken again"
        );
    }

    /// The buffer a picture is copied into: its rows padded as the GPU
    /// wants them; refused in words where it would be larger than a still
    /// is made of (an 8K show's, whatever the GPU gives), or than the GPU
    /// gives buffers.
    #[test]
    fn a_picture_too_large_for_a_still_is_refused_in_words() {
        let gpu_gives = 1 << 30;
        assert_eq!(
            Shape::of(3840, 2160).bytes_within(gpu_gives),
            Ok(3840 * 8 * 2160)
        );
        assert_eq!(Shape::of(70, 48).bytes_within(gpu_gives), Ok(768 * 48));
        assert!(
            Shape::of(5120, 2880).bytes_within(gpu_gives).is_ok(),
            "a 5K show's"
        );
        let why = Shape::of(7680, 4320).bytes_within(gpu_gives).unwrap_err();
        assert!(
            why.contains("7680×4320") && why.contains("128 MB at the most"),
            "{why}"
        );
        assert_eq!(
            Shape::of(4096, 4096).bytes_within(gpu_gives),
            Ok(MOST_BYTES),
            "as large as a still is made of"
        );
        // A GPU that gives less than that: by what it gives.
        let why = Shape::of(3840, 2160).bytes_within(32 << 20).unwrap_err();
        assert!(
            why.contains("3840×2160") && why.contains("32 MB at the most"),
            "{why}"
        );
        assert_eq!(Shape::of(2048, 2048).bytes_within(32 << 20), Ok(32 << 20));
    }

    /// A texture as Main's and a channel's are kept: linear-light half
    /// floats, `width` × `height`, each pixel as `at` says.
    fn picture(
        gpu: &crate::renderer::GpuContext,
        width: u32,
        height: u32,
        at: impl Fn(u32, u32) -> [f32; 4],
    ) -> wgpu::Texture {
        let texture = gpu.create_compositing_texture(width, height);
        let mut bytes = Vec::new();
        for y in 0..height {
            for x in 0..width {
                for value in at(x, y) {
                    bytes.extend_from_slice(&half::f16::from_f32(value).to_bits().to_le_bytes());
                }
            }
        }
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 8),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        texture
    }

    fn wait_for_one(stills: &Stills) -> Outcome {
        let asked = Instant::now();
        loop {
            if let Some(outcome) = stills.landed().pop() {
                return outcome;
            }
            assert!(asked.elapsed() < Duration::from_secs(30), "no still landed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The whole way: a picture on the GPU, a JPEG in the folder — its
    /// size, and its colours where the picture is flat (a JPEG is not
    /// exact). 70 wide: a width whose rows the GPU pads.
    #[test]
    fn a_picture_on_the_gpu_lands_as_a_jpeg_of_what_it_shows() {
        let gpu = crate::renderer::GpuContext::new_headless().expect("a GPU for this test");
        let (width, height) = (70, 48);
        // The left half a linear 0.5 grey, the right half linear red.
        let texture = picture(&gpu, width, height, |x, _| {
            if x < width / 2 {
                [0.5, 0.5, 0.5, 1.0]
            } else {
                [1.0, 0.0, 0.0, 1.0]
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let stills = Stills::default();
        let faults = gpu.errors.fault_count();
        let asked = stills
            .ask("Main", dir.path().to_path_buf())
            .expect("a place");
        stills.take(&gpu, &texture, asked);
        let outcome = wait_for_one(&stills);
        assert_eq!(outcome.what, "Main");
        let path = outcome.saved.expect("saved");
        assert_eq!(path.parent(), Some(dir.path()));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.strip_prefix("Nida Main 20")
                .and_then(|rest| rest.strip_suffix(".jpg"))
                .is_some_and(|stamp| stamp.len() == 17),
            "{name}"
        );
        let jpeg = image::open(&path).expect("a picture").to_rgb8();
        assert_eq!((jpeg.width(), jpeg.height()), (width, height));
        let near = |pixel: &image::Rgb<u8>, want: [u8; 3]| {
            pixel
                .0
                .iter()
                .zip(want)
                .all(|(got, want)| got.abs_diff(want) <= 6)
        };
        let grey = jpeg.get_pixel(8, 24);
        assert!(near(grey, [188, 188, 188]), "the grey half: {grey:?}");
        let red = jpeg.get_pixel(60, 24);
        assert!(near(red, [255, 0, 0]), "the red half: {red:?}");
        assert_eq!(gpu.errors.fault_count(), faults, "no GPU fault");
        assert!(stills.landed().is_empty(), "said once");
    }

    #[test]
    fn a_picture_kept_another_way_is_refused_in_words() {
        let gpu = crate::renderer::GpuContext::new_headless().expect("a GPU for this test");
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 8,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let dir = tempfile::tempdir().unwrap();
        let stills = Stills::default();
        let faults = gpu.errors.fault_count();
        let asked = stills
            .ask("Main", dir.path().to_path_buf())
            .expect("a place");
        stills.take(&gpu, &texture, asked);
        let outcome = wait_for_one(&stills);
        let why = outcome.saved.unwrap_err();
        assert!(why.contains("Rgba8Unorm"), "{why}");
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
        assert_eq!(
            stills.under_way.load(Ordering::SeqCst),
            0,
            "its place given back"
        );
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        assert_eq!(
            gpu.errors.fault_count(),
            faults,
            "no copy was asked of the GPU"
        );
    }

    /// A copy the GPU will not make — here of a picture that may not be
    /// copied from — is said, with what the GPU said, and no file made of a
    /// buffer that holds nothing. The fault is this still's alone: it is
    /// not counted among the show's, and the show's own faults are counted
    /// as ever afterwards (the scopes that caught it are gone again).
    #[test]
    fn a_copy_the_gpu_will_not_make_is_said_and_no_still_made() {
        let gpu = crate::renderer::GpuContext::new_headless().expect("a GPU for this test");
        let size = wgpu::Extent3d {
            width: 16,
            height: 16,
            depth_or_array_layers: 1,
        };
        let not_to_be_copied = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let dir = tempfile::tempdir().unwrap();
        let stills = Stills::default();
        let faults = gpu.errors.fault_count();
        let asked = stills
            .ask("Main", dir.path().to_path_buf())
            .expect("a place");
        stills.take(&gpu, &not_to_be_copied, asked);
        let outcome = wait_for_one(&stills);
        let why = outcome.saved.unwrap_err();
        assert!(
            why.starts_with("the GPU would not copy the picture: ") && !why.contains('\n'),
            "{why}"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "no file"
        );
        assert_eq!(
            stills.under_way.load(Ordering::SeqCst),
            0,
            "its place given back"
        );
        assert_eq!(
            gpu.errors.fault_count(),
            faults,
            "not counted among the show's faults"
        );
        // A fault that is the show's — a texture of no width — still is.
        let _ = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: 0, ..size },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        assert_eq!(
            gpu.errors.fault_count(),
            faults + 1,
            "the show's own fault counted as ever"
        );
    }

    /// The thread saving a still falls over: said as a still that failed,
    /// its place given back by the time it is said.
    #[test]
    fn a_still_whose_thread_falls_over_is_said() {
        let gpu = crate::renderer::GpuContext::new_headless().expect("a GPU for this test");
        let texture = picture(&gpu, 16, 16, |_, _| [0.2, 0.2, 0.2, 1.0]);
        let dir = tempfile::tempdir().unwrap();
        let stills = Stills::default();
        let asked = stills
            .ask(FALLS_OVER, dir.path().to_path_buf())
            .expect("a place");
        stills.take(&gpu, &texture, asked);
        let outcome = wait_for_one(&stills);
        assert_eq!(
            stills.under_way.load(Ordering::SeqCst),
            0,
            "its place given back first"
        );
        assert_eq!(outcome.what, FALLS_OVER);
        let why = outcome.saved.unwrap_err();
        assert!(why.contains("fell over"), "{why}");
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "no file"
        );
    }

    /// A folder that cannot be written into: the still comes back saying
    /// so, and its place is free again.
    #[test]
    fn a_still_that_cannot_be_written_says_why() {
        let gpu = crate::renderer::GpuContext::new_headless().expect("a GPU for this test");
        let texture = picture(&gpu, 16, 16, |_, _| [0.2, 0.2, 0.2, 1.0]);
        let dir = tempfile::tempdir().unwrap();
        let stills = Stills::default();
        let asked = stills
            .ask("Preview", dir.path().join("not here"))
            .expect("a place");
        stills.take(&gpu, &texture, asked);
        let outcome = wait_for_one(&stills);
        assert_eq!(outcome.what, "Preview");
        let why = outcome.saved.unwrap_err();
        assert!(why.contains("there is no folder"), "{why}");
        let asked = Instant::now();
        while stills.under_way.load(Ordering::SeqCst) != 0 {
            assert!(
                asked.elapsed() < Duration::from_secs(5),
                "its place not given back"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
