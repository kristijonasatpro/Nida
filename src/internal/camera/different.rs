//! How many of a camera's frames are new pictures.
//!
//! A camera can send the same picture more than once: one that records at
//! 25 or 30 frames a second with its HDMI output at 50 or 60 sends each
//! picture twice. The signal says 60, sixty frames a second arrive, nothing
//! is dropped or shown again anywhere in Nida — and a camera move stutters
//! as at 30, on every screen and in the recording (the show machine,
//! 2026-12-11: a 59.94p signal, 662 recorded frames, every picture exactly
//! twice; with the camera set to true 60p, none). Nothing in the show can
//! put back pictures that never came; what Nida can do is see it and say so.
//!
//! It is seen where a camera's frames are handed over, before the show
//! takes them: some two thousand pixels of each frame, spread over it — every
//! colour of each, at the picture's own bits — against the same pixels of
//! the frame before. A frame sent again over a digital link is the same
//! numbers; a new picture is not. Three answers, so that nothing is said on
//! a guess: the SAME (not one number differs), NEW (they differ by a
//! quarter of an eight-bit level or more, on average), or UNCLEAR — a still
//! scene through heavy noise reduction, a sender that dithers its repeats.
//! A finding needs a steady beat: over the last couple of seconds, same and
//! new following each other in a pattern that repeats every few frames,
//! with nothing unclear among them. A picture standing still, slides, a
//! frame repeated now and then say nothing.

use super::Frame;
use std::collections::VecDeque;

/// The pixels looked at: so many across and down, spread evenly.
const ACROSS: usize = 64;
const DOWN: usize = 36;
/// How many frames back are counted: a couple of seconds.
const WINDOW: usize = 120;
/// How many frames it takes to say anything.
const ENOUGH: usize = 60;
/// The longest pattern looked for, frames: film in a 60 signal repeats
/// every five.
const LONGEST_PATTERN: usize = 6;
/// How many runs of a pattern's length may be odd, for each frame of that
/// length: a frame the capture lost makes at most that many runs odd. One
/// lost in a couple of seconds still leaves a pattern (two, where each
/// picture arrives twice); a source that breaks its beat every second
/// does not keep one — 24 pictures in 50 frames is not "each twice".
const ODD_RUNS: usize = 1;

/// A frame against the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Same,
    New,
    Unclear,
}

/// What a frame is made of: frames of another make are not compared.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Make {
    width: u32,
    height: u32,
    planes: Option<((u32, u32), u32)>,
}

/// A camera's pictures repeat steadily: `new` of every `frames` are new
/// pictures — 1 of 2 where each arrives twice, 2 of 5 for film in a 60
/// signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Repeats {
    pub new: u32,
    pub frames: u32,
}

/// A camera's frames as they come, each told from the one before.
#[derive(Debug, Default)]
pub(crate) struct Different {
    /// The numbers looked at of the frame before, and room for this one's.
    before: Vec<u16>,
    now: Vec<u16>,
    make: Option<Make>,
    /// Of the last frames, oldest first.
    lately: VecDeque<Step>,
}

impl Different {
    /// A frame came.
    pub(crate) fn saw(&mut self, frame: &Frame) {
        let make = Make {
            width: frame.width,
            height: frame.height,
            planes: frame.planes.map(|p| (p.chroma, p.encoding.depth)),
        };
        self.now.clear();
        let levels = sample(frame, &mut self.now);
        let like_before = self.make == Some(make) && self.now.len() == self.before.len();
        if self.now.is_empty() || !like_before {
            // The first frame, or frames of another size or make from here:
            // nothing of before is like them.
            self.lately.clear();
            self.make = Some(make);
            std::mem::swap(&mut self.before, &mut self.now);
            return;
        }
        let moved: usize = self
            .now
            .iter()
            .zip(&self.before)
            .map(|(a, b)| usize::from(a.abs_diff(*b)))
            .sum();
        let step = if moved == 0 {
            Step::Same
        } else if moved * 4 >= self.now.len() * levels {
            Step::New
        } else {
            Step::Unclear
        };
        if self.lately.len() == WINDOW {
            self.lately.pop_front();
        }
        self.lately.push_back(step);
        std::mem::swap(&mut self.before, &mut self.now);
    }

    /// The capture opened again: what came before says nothing of what
    /// comes now.
    pub(crate) fn forget(&mut self) {
        self.lately.clear();
        self.before.clear();
        self.make = None;
    }

    /// The last frames' answers, oldest first: to look for a pattern in
    /// ([`Lately::repeats`]) without keeping the camera's next frame
    /// waiting meanwhile.
    pub(crate) fn lately(&self) -> Lately {
        Lately(self.lately.iter().copied().collect())
    }
}

/// A camera's last frames, each as it was against the one before.
#[derive(Debug, Clone)]
pub(crate) struct Lately(Vec<Step>);

impl Lately {
    /// The steady repeating of its pictures, if there is one: the shortest
    /// pattern the last frames keep to — every run of so many frames in a
    /// row holding the same number of new pictures. None while too few
    /// frames have come, while any of them is unclear, where every frame
    /// is a new picture, and where they keep to no pattern: a still,
    /// slides, a repeat now and then, movement and then a freeze.
    pub(crate) fn repeats(&self) -> Option<Repeats> {
        let n = self.0.len();
        if n < ENOUGH || self.0.contains(&Step::Unclear) {
            return None;
        }
        let steps: Vec<bool> = self.0.iter().map(|step| *step == Step::New).collect();
        #[allow(clippy::cast_precision_loss)] // Frame counts.
        let share = steps.iter().filter(|new| **new).count() as f64 / n as f64;
        (2..=LONGEST_PATTERN).find_map(|frames| {
            // How many of the pattern's frames are new: the share of new
            // frames among all counted, which must come to a whole number
            // of them — a repeat now and then among new pictures does not.
            #[allow(clippy::cast_precision_loss)]
            let new = share * frames as f64;
            let whole = new.round();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let (new_frames, close) = (whole as usize, (new - whole).abs() < 0.15);
            if !close || new_frames == 0 || new_frames >= frames {
                return None;
            }
            // And every run of that many frames holds that many — but for
            // a few runs: a frame lost shifts the pattern, and the runs
            // across the break are odd. (Sixty new frames and then sixty
            // alike have the share of "each twice", and no run of it.)
            let odd = steps
                .windows(frames)
                .filter(|run| run.iter().filter(|new| **new).count() != new_frames)
                .count();
            (odd <= frames * ODD_RUNS).then(|| Repeats {
                new: u32::try_from(new_frames).unwrap_or(0),
                frames: u32::try_from(frames).unwrap_or(1),
            })
        })
    }
}

/// The numbers of `frame` that are looked at, into `out`; and how many of
/// them make one eight-bit level (1 for eight bits, 4 for ten).
fn sample(frame: &Frame, out: &mut Vec<u16>) -> usize {
    let (width, height) = (frame.width as usize, frame.height as usize);
    if width == 0 || height == 0 {
        return 1;
    }
    // The pixel `n` of `of`, spread evenly over `size`.
    let at = |n: usize, of: usize, size: usize| (n * 2 + 1) * size / (of * 2);
    let Some(planes) = frame.planes else {
        // Eight-bit RGBA: red, green and blue of each pixel looked at.
        for row in 0..DOWN {
            for column in 0..ACROSS {
                let pixel = (at(row, DOWN, height) * width + at(column, ACROSS, width)) * 4;
                if let Some(rgb) = frame.data.get(pixel..pixel + 3) {
                    out.extend(rgb.iter().map(|byte| u16::from(*byte)));
                }
            }
        }
        return 1;
    };
    // Planes of 16-bit words, the picture's bits at the top of each: luma
    // row by row, then the colour planes' samples, Cb and Cr side by side.
    let depth = planes.encoding.depth.clamp(8, 16);
    let word = |at: usize| {
        frame
            .data
            .get(at * 2..at * 2 + 2)
            .map(|two| u16::from_le_bytes([two[0], two[1]]) >> (16 - depth))
    };
    for row in 0..DOWN {
        for column in 0..ACROSS {
            out.extend(word(
                at(row, DOWN, height) * width + at(column, ACROSS, width),
            ));
        }
    }
    let (colour_width, colour_height) = (planes.chroma.0 as usize, planes.chroma.1 as usize);
    let colour_from = width * height;
    for row in 0..DOWN {
        for column in 0..ACROSS / 2 {
            let pair = colour_from
                + (at(row, DOWN, colour_height) * colour_width
                    + at(column, ACROSS / 2, colour_width))
                    * 2;
            out.extend(word(pair));
            out.extend(word(pair + 1));
        }
    }
    1 << (depth - 8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::FramePlanes;
    use crate::renderer::yuv_planes::PlanesEncoding;

    const SIZE: (u32, u32) = (1920, 1080);

    /// Noise of a few levels, its own for every `seed`.
    fn noise(seed: u32) -> impl FnMut() -> u8 {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(12_345);
        move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 28) as u8
        }
    }

    /// An eight-bit RGBA frame of the picture numbered `picture`: no two
    /// pictures have the same numbers. `only`: the noise in that colour
    /// alone (0 red, 1 green, 2 blue), the rest the same in every picture.
    fn rgba(picture: u32, only: Option<usize>) -> Frame {
        let mut noise = noise(picture);
        let mut data = Vec::with_capacity((SIZE.0 * SIZE.1 * 4) as usize);
        for pixel in 0..SIZE.0 * SIZE.1 {
            let grey = (pixel / 97 % 200) as u8;
            for colour in 0..3 {
                let moves = only.is_none_or(|only| only == colour);
                data.push(if moves {
                    grey.wrapping_add(noise())
                } else {
                    grey
                });
            }
            data.push(255);
        }
        Frame {
            data,
            width: SIZE.0,
            height: SIZE.1,
            planes: None,
        }
    }

    /// A ten-bit frame kept as planes, the picture numbered `picture`; its
    /// noise takes `spread` values, `step` ten-bit codes apart.
    fn planes(picture: u32, spread: u8, step: u16) -> Frame {
        let mut noise = noise(picture);
        let (width, height) = (SIZE.0 as usize, SIZE.1 as usize);
        let colour_width = width.div_ceil(2);
        let words = width * height + colour_width * height * 2;
        let mut data = Vec::with_capacity(words * 2);
        for at in 0..words {
            let code = 256 + (at / 97 % 300) as u16 + u16::from(noise() % spread) * step;
            data.extend_from_slice(&(code << 6).to_le_bytes());
        }
        Frame {
            data,
            width: SIZE.0,
            height: SIZE.1,
            planes: Some(FramePlanes {
                chroma: (u32::try_from(colour_width).unwrap(), SIZE.1),
                encoding: PlanesEncoding {
                    kr: 0.2126,
                    kb: 0.0722,
                    full_range: false,
                    depth: 10,
                },
            }),
        }
    }

    fn after(frames: impl IntoIterator<Item = Frame>) -> Different {
        let mut camera = Different::default();
        for frame in frames {
            camera.saw(&frame);
        }
        camera
    }

    fn pictures(numbers: impl IntoIterator<Item = u32>) -> Different {
        after(numbers.into_iter().map(|n| rgba(n, None)))
    }

    /// Each picture sent twice — a camera recording at 30 with its output
    /// at 60: one new picture in every two frames. Sent once each: nothing
    /// to say. The same in ten bits.
    #[test]
    fn a_camera_sending_each_picture_twice_is_seen() {
        let twice = pictures((0..200).map(|n| n / 2));
        assert_eq!(
            twice.lately().repeats(),
            Some(Repeats { new: 1, frames: 2 })
        );
        assert_eq!(
            pictures(0..200).lately().repeats(),
            None,
            "every frame a new picture"
        );
        let ten_bits = after((0..200).map(|n| planes(n / 2, 4, 4)));
        assert_eq!(
            ten_bits.lately().repeats(),
            Some(Repeats { new: 1, frames: 2 })
        );
        assert_eq!(
            after((0..200).map(|n| planes(n, 4, 4))).lately().repeats(),
            None
        );
    }

    /// Film in a 60 signal: pictures up two frames and three in turn — two
    /// new in every five. Pictures up one frame and three in turn are two
    /// in four, not "each twice".
    #[test]
    fn other_steady_patterns_are_told_apart() {
        let film = pictures((0..300).map(|n| (n * 2 + 1) / 5));
        assert_eq!(film.lately().repeats(), Some(Repeats { new: 2, frames: 5 }));
        let one_and_three = pictures((0..300).map(|n| n / 4 * 2 + u32::from(n % 4 > 0)));
        assert_eq!(
            one_and_three.lately().repeats(),
            Some(Repeats { new: 2, frames: 4 })
        );
    }

    /// A picture standing still says nothing; nor one that changes now and
    /// then (slides); nor a camera that repeats a frame once in a while;
    /// nor the first second; nor movement and then a freeze (as many new
    /// frames as alike, and no beat to them); nor 24 new pictures in 50
    /// frames, which is not "each twice". And a frame lost now and then
    /// does not hide a camera that sends each picture twice.
    #[test]
    fn a_still_picture_or_a_hiccup_is_no_finding() {
        assert_eq!(
            pictures(std::iter::repeat_n(7, 200)).lately().repeats(),
            None,
            "still"
        );
        assert_eq!(
            pictures((0..200).map(|n| n / 50)).lately().repeats(),
            None,
            "slides"
        );
        assert_eq!(
            pictures((0..200).map(|n| n - n / 40)).lately().repeats(),
            None,
            "a repeat every 40 frames"
        );
        assert_eq!(
            pictures((0..40).map(|n| n / 2)).lately().repeats(),
            None,
            "too few frames yet"
        );
        let moved_then_froze = pictures((0..61).chain(std::iter::repeat_n(61, 60)));
        assert_eq!(
            moved_then_froze.lately().repeats(),
            None,
            "sixty new, sixty alike"
        );
        let twenty_four_in_fifty = pictures((0..300).map(|n| n * 24 / 50));
        assert_eq!(twenty_four_in_fifty.lately().repeats(), None, "24 in 50");
        let lost_one = pictures((0..201).filter(|n| *n != 150).map(|n| n / 2));
        assert_eq!(
            lost_one.lately().repeats(),
            Some(Repeats { new: 1, frames: 2 }),
            "one frame lost"
        );
    }

    /// Every colour of a pixel is looked at: a source whose green alone
    /// moves in every frame is sending new pictures (a sample that landed
    /// on red alone called every other one a repeat). And a change too
    /// small to be sure of — one ten-bit code — is neither the same nor
    /// new: nothing is said.
    #[test]
    fn nothing_is_said_on_a_guess() {
        let green_only = after((0..200).map(|n| rgba(n, Some(1))));
        assert_eq!(
            green_only.lately().repeats(),
            None,
            "green moves in every frame"
        );
        // Red new every other frame, green in every frame.
        let red_twice = after((0..200).map(|n| {
            let mut frame = rgba(n, Some(1));
            let red = rgba(n / 2, Some(0));
            for (pixel, from) in frame
                .data
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(red.data.as_chunks::<4>().0)
            {
                pixel[0] = from[0];
            }
            frame
        }));
        assert_eq!(
            red_twice.lately().repeats(),
            None,
            "every frame is a new picture"
        );
        // Each picture twice, but the copy a code off here and there (a
        // sender that dithers): neither the same nor new — unclear.
        let unsure = after((0..200).map(|n| planes(n / 2, 4, 4)).enumerate().map(
            |(n, mut frame)| {
                if n % 2 == 1 {
                    for word in frame.data.as_chunks_mut::<2>().0.iter_mut().step_by(3) {
                        let code = u16::from_le_bytes([word[0], word[1]]) ^ (1 << 6);
                        word.copy_from_slice(&code.to_le_bytes());
                    }
                }
                frame
            },
        ));
        assert_eq!(
            unsure.lately().repeats(),
            None,
            "a code off in a third of the copy: unclear"
        );
    }

    /// Frames of another size or make start the count anew — also when as
    /// many numbers are looked at of both; so does the capture opening
    /// again; and what was found goes when every frame is a new picture.
    #[test]
    fn the_finding_follows_what_comes() {
        let mut camera = pictures((0..200).map(|n| n / 2));
        assert!(camera.lately().repeats().is_some());
        let mut smaller = rgba(1, None);
        smaller.height = 540;
        camera.saw(&smaller);
        assert_eq!(camera.lately().repeats(), None, "another size");
        let mut camera = pictures((0..200).map(|n| n / 2));
        camera.forget();
        camera.saw(&rgba(100, None));
        assert_eq!(camera.lately().repeats(), None, "the capture opened again");
        let mut camera = pictures((0..200).map(|n| n / 2));
        for picture in 1000..1200 {
            camera.saw(&rgba(picture, None));
        }
        assert_eq!(camera.lately().repeats(), None, "new pictures now");
    }
}
