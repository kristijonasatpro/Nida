//! The show's files as they were when it was opened, kept beside it.
//!
//! A show is saved over itself — by Save, and as Nida quits. What was taken
//! out of it by mistake is then gone from its files too: on 17 November
//! 2026 an operator's LED output went with its map the evening before a
//! show, its window closed and Nida quit after. So each time a show is
//! opened its files, as they are on the disk before anything is saved over
//! them, are copied into `.varda/backups/<date time>/` — unless a copy
//! there holds the same already. The newest [`KEPT`] copies stay, and
//! before them the first of each of the last [`DAYS`] days the show was
//! opened on: a day of rehearsing, the show opened thirty times, does not
//! push out the show as it was the day before.
//!
//! A copy's folder is named by the time it was made, in UTC
//! ([`stamp_now`]), so the copies stand in the order they were made
//! whatever the clock's zone does — summer time, a show taken abroad. The
//! operator is shown the local time ([`ShowCopy::when`]).
//!
//! A copy holds the files a save writes, the `.json` ones in `.varda/`
//! itself: the scene, the stage with its outputs and maps, MIDI, keys, OSC.
//! Presets, LUTs and shaders in the folders beside them are files of their
//! own that no save writes over, and are not copied.
//!
//! A copy is brought back by [`bring_back`] — the Show menu's Backups, see
//! `VardaApp::bring_back_show` — or by hand, with Nida closed: its files
//! put over those in `.varda/`.

use std::path::{Path, PathBuf};

/// The folder in `.varda/` the copies are kept in.
pub const DIR: &str = "backups";

/// How many of the newest copies are kept.
pub const KEPT: usize = 20;

/// For how many of the days before those, the first copy of the day is kept.
pub const DAYS: usize = 30;

/// How a copy's folder is named: the time it was made, in UTC.
const STAMP: &str = "%Y-%m-%d %H-%M-%S";

/// The name for a copy made now: `2026-11-18 03-10-00`, in UTC.
pub fn stamp_now() -> String {
    chrono::Utc::now().format(STAMP).to_string()
}

/// A copy of the show as it was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowCopy {
    /// Its folder's name, which says when it was made, in UTC:
    /// `2026-11-18 03-10-00`.
    pub name: String,
    /// How many outputs the show had then, when its stage says — and when
    /// it was asked ([`list`]; [`names`] does not look).
    pub outputs: Option<usize>,
}

impl ShowCopy {
    /// When it was made, as the operator reads it, by this computer's
    /// clock: `2026-11-18 05:10`.
    pub fn when(&self) -> String {
        self.when_in(&chrono::Local)
    }

    /// When it was made, by the clock of `zone`.
    fn when_in<Zone: chrono::TimeZone>(&self, zone: &Zone) -> String
    where
        Zone::Offset: std::fmt::Display,
    {
        self.name
            .get(..19)
            .and_then(|made| chrono::NaiveDateTime::parse_from_str(made, STAMP).ok())
            .map_or_else(
                || self.name.clone(),
                |made| {
                    made.and_utc()
                        .with_timezone(zone)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                },
            )
    }
}

/// Keep the show's files as they are now in `varda_dir`, in a folder named
/// by `stamp` ([`stamp_now`]). Gives the folder made; none when the show
/// has no files yet, or a copy holds the same already.
///
/// # Errors
///
/// A file or folder could not be read, made or removed. A copy cut short
/// is not left as one.
pub fn keep(varda_dir: &Path, stamp: &str) -> std::io::Result<Option<PathBuf>> {
    keep_sparing(varda_dir, stamp, None)
}

/// As [`keep`], and the copy named `spared` is not removed however old it
/// is: the one about to be brought back, which keeping the show as it is
/// must not push out.
///
/// # Errors
///
/// As [`keep`].
pub fn keep_sparing(
    varda_dir: &Path,
    stamp: &str,
    spared: Option<&str>,
) -> std::io::Result<Option<PathBuf>> {
    let files = show_files(varda_dir)?;
    if files.is_empty() {
        return Ok(None);
    }
    let backups = varda_dir.join(DIR);
    // Any copy, not the newest alone: one brought back and opened is in a
    // copy already, and trying one after another must push none out.
    for copy in copies(&backups)?.iter().rev() {
        if holds_the_same(copy, &files)? {
            return Ok(None);
        }
    }
    std::fs::create_dir_all(&backups)?;
    // Two in one second — a show opened, changed and opened again by a
    // script — are two copies.
    let mut name = stamp.to_string();
    let mut n = 2;
    while backups.join(&name).exists() {
        name = format!("{stamp} {n}");
        n += 1;
    }
    // Made under another name and given its own once whole, so a copy cut
    // short — the disk full, the power gone — is never taken for one.
    let part = backups.join(format!(".{name}.part"));
    if part.exists() {
        std::fs::remove_dir_all(&part)?;
    }
    std::fs::create_dir(&part)?;
    let copied = files.iter().try_for_each(|file| {
        let name = file.file_name().unwrap_or_default();
        std::fs::copy(file, part.join(name)).map(|_| ())
    });
    let dir = backups.join(&name);
    if let Err(e) = copied.and_then(|()| std::fs::rename(&part, &dir)) {
        let _ = std::fs::remove_dir_all(&part);
        return Err(e);
    }
    // Never the copy just made — the clock set back, it is not the newest
    // by its name — nor the one spared.
    let spared = spared.map(|name| backups.join(name));
    for old in outdated(&copies(&backups)?) {
        if *old != dir && Some(old) != spared.as_ref() {
            std::fs::remove_dir_all(old)?;
        }
    }
    Ok(Some(dir))
}

/// The copies kept in `varda_dir`, the newest first, each with how many
/// outputs its show had — every copy's stage is read for it. One that
/// cannot be looked at is left out, with a line in the log.
pub fn list(varda_dir: &Path) -> Vec<ShowCopy> {
    listed(varda_dir, outputs_in)
}

/// The copies kept in `varda_dir`, the newest first, by name alone: no
/// copy's file is read — for where the show is on air (a Save As landing).
pub fn names(varda_dir: &Path) -> Vec<ShowCopy> {
    listed(varda_dir, |_| None)
}

fn listed(varda_dir: &Path, outputs: impl Fn(&Path) -> Option<usize>) -> Vec<ShowCopy> {
    let copies = copies(&varda_dir.join(DIR)).unwrap_or_else(|e| {
        log::warn!("The show's backups could not be listed: {e}");
        Vec::new()
    });
    copies
        .iter()
        .rev()
        .filter_map(|copy| {
            Some(ShowCopy {
                name: copy.file_name()?.to_str()?.to_string(),
                outputs: outputs(copy),
            })
        })
        .collect()
}

/// The folder of the copy named `name` in `varda_dir`.
///
/// # Errors
///
/// `name` is no copy's name — a path out of the folder, say — or no such
/// copy is kept.
pub fn folder_of(varda_dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let no_copy = |why: &str| std::io::Error::new(std::io::ErrorKind::NotFound, why.to_string());
    let one_name = Path::new(name).components().count() == 1 && !name.contains(['/', '\\']);
    if !one_name || !is_stamp(name) {
        return Err(no_copy("no backup has that name"));
    }
    let copy = varda_dir.join(DIR).join(name);
    if !is_folder(&copy) {
        return Err(no_copy("that backup is not there"));
    }
    Ok(copy)
}

/// Whether `path` is a folder itself — not a link to one: a link among
/// the copies leads out of them, or back to the show, which then "holds
/// the same" as itself and is never kept.
fn is_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|is| is.is_dir())
}

/// Whether `path` is a file itself, not a link to one.
fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|is| is.is_file())
}

/// Put the files of the copy named `name` over the show's in `varda_dir`.
/// A file of the show the copy has none of — MIDI mappings made since —
/// stays as it is. The show as it is now is not kept here: [`keep`] it
/// first.
///
/// # Errors
///
/// No such copy, it holds no file, or a file could not be put in place:
/// the files before it are the copy's already, the rest the show's still.
pub fn bring_back(varda_dir: &Path, name: &str) -> std::io::Result<()> {
    let copy = folder_of(varda_dir, name)?;
    let files = show_files(&copy)?;
    if files.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "that backup holds no file",
        ));
    }
    for file in files {
        let file_name = file.file_name().unwrap_or_default();
        // Whole or not at all: beside the file, then in its place.
        let mut part = std::ffi::OsString::from(".");
        part.push(file_name);
        part.push(".part");
        let part = varda_dir.join(part);
        let placed = std::fs::copy(&file, &part)
            .and_then(|_| std::fs::rename(&part, varda_dir.join(file_name)));
        if let Err(e) = placed {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    }
    Ok(())
}

/// The file named `name` in the copy's folder `copy`, when it is a file of
/// the copy's — one that [`bring_back`] puts over the show's: not a link
/// to one.
pub fn file_in(copy: &Path, name: &str) -> Option<PathBuf> {
    let file = copy.join(name);
    is_file(&file).then_some(file)
}

/// How many outputs the stage in `copy` has, when it says.
fn outputs_in(copy: &Path) -> Option<usize> {
    let stage = std::fs::read_to_string(file_in(copy, "stage.json")?).ok()?;
    let stage: serde_json::Value = serde_json::from_str(&stage).ok()?;
    Some(stage.get("outputs")?.as_array()?.len())
}

/// The copies no longer kept, of `copies` (the oldest first): all but the
/// newest [`KEPT`] and, before those, the first of each of the last
/// [`DAYS`] days.
fn outdated(copies: &[PathBuf]) -> Vec<&PathBuf> {
    let older = &copies[..copies.len().saturating_sub(KEPT)];
    let day = |copy: &PathBuf| -> String {
        copy.file_name()
            .map(|name| name.to_string_lossy().chars().take(10).collect())
            .unwrap_or_default()
    };
    let mut days: Vec<String> = older.iter().map(day).collect();
    days.dedup();
    let first_kept = days.len().saturating_sub(DAYS);
    let kept_days = &days[first_kept..];
    let mut seen: Option<String> = None;
    older
        .iter()
        .filter(|copy| {
            let day = day(copy);
            let first_of_its_day = seen.as_ref() != Some(&day);
            seen = Some(day.clone());
            !(first_of_its_day && kept_days.contains(&day))
        })
        .collect()
}

/// The files a save writes: the `.json` ones in `varda_dir` itself, by
/// name. Not a file that did not load, set aside there (`scene.not-loaded-
/// <when>.json`, see `app::workspace`): no save writes over it.
fn show_files(varda_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    // By the file's own name: a show in a folder named so has files.
    let set_aside = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().contains(".not-loaded-"))
    };
    let mut files: Vec<PathBuf> = entries(varda_dir)?
        .into_iter()
        .filter(|path| {
            path.extension().is_some_and(|e| e == "json") && !set_aside(path) && is_file(path)
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The copies kept in `backups`, the oldest first: the folders named by a
/// date and time, and no other — whatever else is put there is left alone.
fn copies(backups: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut copies: Vec<PathBuf> = entries(backups)?
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(is_stamp)
                && is_folder(path)
        })
        .collect();
    copies.sort_by_key(|copy| made_when(copy));
    Ok(copies)
}

/// What the copies stand in order by: the time in a copy's name, then
/// which of that second it is — the tenth after the second, not before it
/// as their names stand.
fn made_when(copy: &Path) -> (String, u32) {
    let name = copy
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nth = name
        .get(19..)
        .and_then(|rest| rest.trim().parse().ok())
        .unwrap_or(1);
    (name.chars().take(19).collect(), nth)
}

/// What is in `dir`; nothing when it is not there.
fn entries(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| entry.map(|e| e.path())).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Whether `name` begins as a copy's does: `2026-11-18 05-10-00`.
fn is_stamp(name: &str) -> bool {
    const SHAPE: &[u8] = b"dddd-dd-dd dd-dd-dd";
    let name = name.as_bytes();
    name.len() >= SHAPE.len()
        && SHAPE.iter().zip(name).all(|(shape, c)| match shape {
            b'd' => c.is_ascii_digit(),
            other => c == other,
        })
}

/// Whether the copy in `copy` holds just `files`, each saying what it says
/// now. Not byte for byte: a show saved again unchanged has a shader's
/// settings in another order — they are written from a map — and is the
/// same show. Such a file is as long as it was, so only files of one
/// length are read and compared.
fn holds_the_same(copy: &Path, files: &[PathBuf]) -> std::io::Result<bool> {
    let held = show_files(copy)?;
    if held.len() != files.len() {
        return Ok(false);
    }
    let pairs = || held.iter().zip(files);
    for (held, file) in pairs() {
        if held.file_name() != file.file_name()
            || std::fs::metadata(held)?.len() != std::fs::metadata(file)?.len()
        {
            return Ok(false);
        }
    }
    for (held, file) in pairs() {
        let (held, file) = (std::fs::read(held)?, std::fs::read(file)?);
        if held != file && !says_the_same(&held, &file) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether two files that differ are the same JSON, whatever order its
/// objects' fields are written in. A file with a field twice is the same
/// as nothing but itself, byte for byte: a show does not open with it,
/// and read as its last field alone it would stand for a show that does.
fn says_the_same(a: &[u8], b: &[u8]) -> bool {
    let read = |text: &[u8]| serde_json::from_slice::<EachOnce>(text).ok();
    matches!((read(a), read(b)), (Some(a), Some(b)) if a.0 == b.0)
}

/// A file's JSON, read with each object's fields once: a field twice is
/// refused, where `serde_json::Value` takes the last and says nothing.
struct EachOnce(serde_json::Value);

impl<'de> serde::Deserialize<'de> for EachOnce {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        use serde_json::Value;
        struct Read;
        impl<'de> serde::de::Visitor<'de> for Read {
            type Value = EachOnce;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_bool<E>(self, said: bool) -> Result<EachOnce, E> {
                Ok(EachOnce(Value::Bool(said)))
            }
            fn visit_i64<E>(self, said: i64) -> Result<EachOnce, E> {
                Ok(EachOnce(Value::from(said)))
            }
            fn visit_u64<E>(self, said: u64) -> Result<EachOnce, E> {
                Ok(EachOnce(Value::from(said)))
            }
            fn visit_f64<E>(self, said: f64) -> Result<EachOnce, E> {
                Ok(EachOnce(Value::from(said)))
            }
            fn visit_str<E>(self, said: &str) -> Result<EachOnce, E> {
                Ok(EachOnce(Value::from(said)))
            }
            fn visit_unit<E>(self) -> Result<EachOnce, E> {
                Ok(EachOnce(Value::Null))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut list: A,
            ) -> Result<EachOnce, A::Error> {
                let mut items = Vec::new();
                while let Some(EachOnce(item)) = list.next_element()? {
                    items.push(item);
                }
                Ok(EachOnce(Value::Array(items)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut object: A,
            ) -> Result<EachOnce, A::Error> {
                let mut fields = serde_json::Map::new();
                while let Some((name, EachOnce(value))) = object.next_entry::<String, EachOnce>()? {
                    if fields.contains_key(&name) {
                        return Err(serde::de::Error::custom(format!("the field {name} twice")));
                    }
                    fields.insert(name, value);
                }
                Ok(EachOnce(Value::Object(fields)))
            }
        }
        from.deserialize_any(Read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(scene: &str, stage: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scene.json"), scene).unwrap();
        std::fs::write(dir.path().join("stage.json"), stage).unwrap();
        dir
    }

    fn read(dir: &Path, file: &str) -> String {
        std::fs::read_to_string(dir.join(file)).unwrap()
    }

    fn kept(dir: &Path) -> Vec<String> {
        copies(&dir.join(DIR))
            .unwrap()
            .iter()
            .map(|c| c.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_show_is_kept_as_it_was_opened() {
        let dir = show("the scene", "the stage, with an LED map");
        std::fs::create_dir(dir.path().join("luts")).unwrap();
        std::fs::write(dir.path().join("luts/look.cube"), "LUT").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a save's").unwrap();
        let set_aside = "scene.not-loaded-2026-10-24-093015.json";
        std::fs::write(dir.path().join(set_aside), "did not load").unwrap();

        let copy = keep(dir.path(), "2026-11-18 05-10-00").unwrap().expect("kept");
        assert_eq!(copy, dir.path().join(DIR).join("2026-11-18 05-10-00"));
        // Saved over since: the copy is as the show was.
        std::fs::write(dir.path().join("stage.json"), "the stage, its output gone").unwrap();
        assert_eq!(read(&copy, "scene.json"), "the scene");
        assert_eq!(read(&copy, "stage.json"), "the stage, with an LED map");
        let held: Vec<_> = entries(&copy).unwrap();
        assert_eq!(held.len(), 2, "only what a save writes: {held:?}");
    }

    #[test]
    fn a_show_as_a_copy_has_it_is_not_kept_again() {
        let dir = show("scene", "stage");
        assert!(keep(dir.path(), "2026-11-18 05-10-00").unwrap().is_some());
        assert!(keep(dir.path(), "2026-11-18 05-11-00").unwrap().is_none());
        assert_eq!(kept(dir.path()), ["2026-11-18 05-10-00"]);

        // Changed, it is; and so is one with a file more, or one fewer.
        std::fs::write(dir.path().join("stage.json"), "stage, changed").unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-12-00").unwrap().is_some());
        std::fs::write(dir.path().join("midi.json"), "midi").unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-13-00").unwrap().is_some());
        std::fs::write(dir.path().join("midi.json"), "midi, changed").unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-14-00").unwrap().is_some());
        assert_eq!(kept(dir.path()).len(), 4);
        // As an older copy has it — one brought back, say: not kept again.
        std::fs::remove_file(dir.path().join("midi.json")).unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-15-00").unwrap().is_none());
        std::fs::write(dir.path().join("stage.json"), "stage").unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-16-00").unwrap().is_none());
        assert_eq!(kept(dir.path()).len(), 4);
    }

    #[test]
    fn the_newest_copies_stay_and_nothing_else_is_removed() {
        let dir = show("scene", "stage 0");
        let backups = dir.path().join(DIR);
        std::fs::create_dir_all(backups.join("mine")).unwrap();
        std::fs::write(backups.join("mine/stage.json"), "put here by hand").unwrap();
        for i in 0..KEPT + 3 {
            std::fs::write(dir.path().join("stage.json"), format!("stage {i}")).unwrap();
            let stamp = format!("2026-11-18 05-{i:02}-00");
            assert!(keep(dir.path(), &stamp).unwrap().is_some());
        }
        let kept = kept(dir.path());
        // The newest, and the first of the day before them.
        assert_eq!(kept.len(), KEPT + 1);
        assert_eq!(kept[0], "2026-11-18 05-00-00");
        assert_eq!(kept[1], "2026-11-18 05-03-00", "the two after the first are gone");
        assert_eq!(kept[KEPT], format!("2026-11-18 05-{:02}-00", KEPT + 2));
        assert_eq!(read(&backups.join(&kept[KEPT]), "stage.json"), format!("stage {}", KEPT + 2));
        assert_eq!(read(&backups.join("mine"), "stage.json"), "put here by hand");
    }

    /// A day of rehearsing does not push out the show as it was the days
    /// before: the first copy of each day stays.
    #[test]
    fn the_first_copy_of_each_day_stays() {
        let dir = show("scene", "stage");
        let mut n = 0;
        let mut open_on = |day: u32, times: u32| {
            for i in 0..times {
                n += 1;
                std::fs::write(dir.path().join("stage.json"), format!("stage {n}")).unwrap();
                let stamp = format!("2026-11-{day:02} 10-{i:02}-00");
                assert!(keep(dir.path(), &stamp).unwrap().is_some());
            }
        };
        open_on(15, 3);
        open_on(16, 2);
        open_on(17, 1);
        open_on(18, u32::try_from(KEPT).unwrap() + 5);
        let kept = kept(dir.path());
        let before: Vec<&str> = kept[..kept.len() - KEPT].iter().map(String::as_str).collect();
        assert_eq!(
            before,
            [
                "2026-11-15 10-00-00",
                "2026-11-16 10-00-00",
                "2026-11-17 10-00-00",
                "2026-11-18 10-00-00",
            ],
            "the first of each day, before the newest {KEPT}"
        );
        assert_eq!(read(&dir.path().join(DIR).join(before[0]), "stage.json"), "stage 1");
        assert_eq!(kept[kept.len() - 1], format!("2026-11-18 10-{:02}-00", KEPT + 4));
    }

    #[test]
    fn only_the_last_days_keep_their_first_copy() {
        let names: Vec<PathBuf> = (0..DAYS + 4)
            .flat_map(|day| {
                let date = format!("2026-{:02}-{:02}", 1 + day / 28, 1 + day % 28);
                [format!("{date} 09-00-00"), format!("{date} 15-00-00")]
            })
            .chain((0..KEPT).map(|i| format!("2027-01-01 10-{i:02}-00")))
            .map(PathBuf::from)
            .collect();
        let gone = outdated(&names);
        // Of the days before the newest: every afternoon's, and the first
        // four mornings'.
        assert_eq!(gone.len(), DAYS + 4 + 4);
        assert!(gone.contains(&&PathBuf::from("2026-01-04 09-00-00")));
        assert!(!gone.contains(&&PathBuf::from("2026-01-05 09-00-00")));
        assert!(gone.iter().all(|copy| !copy.to_string_lossy().starts_with("2027")));
        assert!(outdated(&names[names.len() - KEPT..]).is_empty());
    }

    #[test]
    fn the_copies_are_listed_the_newest_first_with_their_outputs() {
        let dir = show("scene", r#"{"outputs": [{"name": "LED"}, {"name": "TV"}]}"#);
        assert!(list(dir.path()).is_empty());
        keep(dir.path(), "2026-11-17 23-10-05").unwrap().expect("kept");
        std::fs::write(dir.path().join("stage.json"), r#"{"outputs": []}"#).unwrap();
        keep(dir.path(), "2026-11-18 08-00-00").unwrap().expect("kept");
        std::fs::write(dir.path().join("stage.json"), "not a stage").unwrap();
        keep(dir.path(), "2026-11-18 09-00-00").unwrap().expect("kept");
        std::fs::create_dir_all(dir.path().join(DIR).join("mine")).unwrap();
        let listed = list(dir.path());
        let outputs: Vec<(&str, Option<usize>)> =
            listed.iter().map(|c| (c.name.as_str(), c.outputs)).collect();
        assert_eq!(
            outputs,
            [
                ("2026-11-18 09-00-00", None),
                ("2026-11-18 08-00-00", Some(0)),
                ("2026-11-17 23-10-05", Some(2)),
            ]
        );
        // Named in UTC, read by the operator's clock — two hours ahead here.
        let vilnius = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(listed[2].when_in(&vilnius), "2026-11-18 01:10");
        let second = ShowCopy { name: "2026-11-17 23-10-05 2".into(), outputs: None };
        assert_eq!(second.when_in(&vilnius), "2026-11-18 01:10");
        assert_eq!(listed[2].when().len(), 16);
        let odd = ShowCopy { name: "mine".into(), outputs: None };
        assert_eq!(odd.when(), "mine");
        // By name alone, no stage is read.
        let by_name = names(dir.path());
        assert_eq!(by_name.len(), 3);
        assert!(by_name.iter().all(|copy| copy.outputs.is_none()));
        assert_eq!(by_name[2].name, "2026-11-17 23-10-05");
    }

    /// The copy just made is never the one removed — the clock set back,
    /// it is not the newest by its name — nor the one about to be brought
    /// back, which keeping the show as it is must not push out.
    #[test]
    fn the_copy_just_made_and_the_one_spared_are_not_removed() {
        let dir = show("scene", "stage");
        let mut n = 0;
        let mut made_at = |stamp: &str, spared: Option<&str>| {
            n += 1;
            std::fs::write(dir.path().join("stage.json"), format!("stage {n}")).unwrap();
            keep_sparing(dir.path(), stamp, spared).unwrap().expect("kept")
        };
        made_at("2026-11-18 08-00-00", None);
        for minute in 0..KEPT {
            made_at(&format!("2026-11-18 10-{minute:02}-00"), None);
        }
        // The clock set back to nine: older than the newest, not the day's first.
        let set_back = made_at("2026-11-18 09-00-00", None);
        assert!(set_back.is_dir(), "the copy just made");
        // The oldest of the newest is asked for: the copy made first is not
        // made in its place.
        let asked = "2026-11-18 10-00-00";
        assert!(dir.path().join(DIR).join(asked).is_dir());
        made_at("2026-11-18 10-30-00", Some(asked));
        assert!(dir.path().join(DIR).join(asked).is_dir(), "the one asked for");
        made_at("2026-11-18 10-31-00", None);
        assert!(!dir.path().join(DIR).join(asked).exists(), "let go once not spared");
    }

    /// The tenth copy of a second stands after the second, not before it as
    /// their names would have it.
    #[test]
    fn the_copies_of_one_second_stand_in_the_order_they_were_made() {
        let dir = show("scene", "stage");
        for i in 1..=11 {
            std::fs::write(dir.path().join("stage.json"), format!("stage {i}")).unwrap();
            keep(dir.path(), "2026-11-18 05-10-00").unwrap().expect("kept");
        }
        let kept = kept(dir.path());
        assert_eq!(kept.len(), 11);
        assert_eq!(kept[1], "2026-11-18 05-10-00 2");
        assert_eq!(kept[9], "2026-11-18 05-10-00 10");
        assert_eq!(kept[10], "2026-11-18 05-10-00 11");
        assert_eq!(list(dir.path())[0].name, "2026-11-18 05-10-00 11");
    }

    /// A link among the copies is no copy: it leads out of them — or back to
    /// the show, which then "holds the same" as itself and is never kept.
    #[cfg(unix)]
    #[test]
    fn a_link_is_no_copy() {
        let dir = show("scene", "stage");
        let backups = dir.path().join(DIR);
        std::fs::create_dir_all(&backups).unwrap();
        std::os::unix::fs::symlink(dir.path(), backups.join("2026-11-18 05-00-00")).unwrap();
        assert!(list(dir.path()).is_empty());
        assert!(folder_of(dir.path(), "2026-11-18 05-00-00").is_err());
        assert!(bring_back(dir.path(), "2026-11-18 05-00-00").is_err());
        let kept = keep(dir.path(), "2026-11-18 05-10-00").unwrap();
        assert!(kept.is_some(), "the show is kept, not taken for its own copy");
        // Nor is a linked file a copy's: not read for its outputs.
        let copy = dir.path().join(DIR).join("2026-11-18 05-10-00");
        std::fs::remove_file(copy.join("stage.json")).unwrap();
        let outside = dir.path().join("another-stage.txt");
        std::fs::write(&outside, r#"{"outputs": [1, 2, 3]}"#).unwrap();
        std::os::unix::fs::symlink(&outside, copy.join("stage.json")).unwrap();
        assert_eq!(list(dir.path())[0].outputs, None);
        assert!(file_in(&copy, "stage.json").is_none());
        assert!(file_in(&copy, "scene.json").is_some());
        // Nor is a linked file one of the show's files.
        let elsewhere = dir.path().join("elsewhere.txt");
        std::fs::write(&elsewhere, "another").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.path().join("linked.json")).unwrap();
        std::fs::write(dir.path().join("stage.json"), "stage, changed").unwrap();
        let copy = keep(dir.path(), "2026-11-18 05-11-00").unwrap().expect("kept");
        assert!(!copy.join("linked.json").exists());
    }

    /// A show in a folder whose name has the mark of a file set aside has
    /// files all the same: the mark is looked for in a file's own name.
    #[test]
    fn a_folder_named_as_a_file_set_aside_has_a_show_in_it() {
        let outer = tempfile::tempdir().unwrap();
        let varda = outer.path().join("old.not-loaded-shows").join(".varda");
        std::fs::create_dir_all(&varda).unwrap();
        std::fs::write(varda.join("scene.json"), "scene").unwrap();
        assert!(keep(&varda, "2026-11-18 05-10-00").unwrap().is_some());
    }

    #[test]
    fn a_copy_is_brought_back_over_the_show() {
        let dir = show("the scene", "the stage, with an LED map");
        keep(dir.path(), "2026-11-17 23-10-05").unwrap().expect("kept");
        std::fs::write(dir.path().join("stage.json"), "the stage, its output gone").unwrap();
        std::fs::write(dir.path().join("midi.json"), "made since").unwrap();
        std::fs::create_dir(dir.path().join("luts")).unwrap();

        bring_back(dir.path(), "2026-11-17 23-10-05").unwrap();
        assert_eq!(read(dir.path(), "stage.json"), "the stage, with an LED map");
        assert_eq!(read(dir.path(), "scene.json"), "the scene");
        assert_eq!(read(dir.path(), "midi.json"), "made since", "not the copy's to take away");
        let left: Vec<_> = entries(dir.path())
            .unwrap()
            .into_iter()
            .filter(|path| path.to_string_lossy().ends_with(".part"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // The copy is as it was, to be brought back again.
        let copy = dir.path().join(DIR).join("2026-11-17 23-10-05");
        assert_eq!(read(&copy, "stage.json"), "the stage, with an LED map");
    }

    #[test]
    fn only_a_copy_kept_here_is_brought_back() {
        let dir = show("scene", "stage");
        keep(dir.path(), "2026-11-17 23-10-05").unwrap().expect("kept");
        let outside = dir.path().join("2026-11-17 23-10-06");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("stage.json"), "another show's").unwrap();
        for name in [
            "2026-11-17 23-10-09",
            "../2026-11-17 23-10-06",
            "2026-11-17 23-10-05/../../2026-11-17 23-10-06",
            "mine",
            "",
            "..",
        ] {
            assert!(bring_back(dir.path(), name).is_err(), "{name:?}");
            assert!(folder_of(dir.path(), name).is_err(), "{name:?}");
        }
        assert_eq!(read(dir.path(), "stage.json"), "stage");
        // A copy with nothing in it brings nothing back.
        std::fs::create_dir_all(dir.path().join(DIR).join("2026-11-17 23-10-07")).unwrap();
        assert!(bring_back(dir.path(), "2026-11-17 23-10-07").is_err());
        assert_eq!(read(dir.path(), "stage.json"), "stage");
    }

    /// A show saved again unchanged is written with a shader's settings in
    /// another order: the same show, not kept again. A list in another
    /// order is another show — layers, say.
    #[test]
    fn a_show_written_in_another_order_is_the_same_show() {
        // As a save writes it: set out by `to_string_pretty`.
        let saved = |glow_first: bool, glow: f32, layers: [&str; 2]| {
            let glow = format!("\"glow\": {glow:?}");
            let size = "\"size\": 1.0".to_string();
            let (one, other) = if glow_first { (glow, size) } else { (size, glow) };
            format!(
                "{{\n  \"layers\": [\n    \"{}\",\n    \"{}\"\n  ],\n  \"params\": {{\n    {one},\n    {other}\n  }}\n}}",
                layers[0], layers[1]
            )
        };
        let dir = show(&saved(true, 0.5, ["a", "b"]), "stage");
        assert!(keep(dir.path(), "2026-11-18 05-10-00").unwrap().is_some());
        let scene = dir.path().join("scene.json");
        std::fs::write(&scene, saved(false, 0.5, ["a", "b"])).unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-11-00").unwrap().is_none());
        std::fs::write(&scene, saved(true, 0.5, ["b", "a"])).unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-12-00").unwrap().is_some());
        // As long, and saying another thing.
        std::fs::write(&scene, saved(true, 0.6, ["b", "a"])).unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-13-00").unwrap().is_some());
        // Not JSON at all, and as long: by its bytes.
        std::fs::write(dir.path().join("stage.json"), "stagf").unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-14-00").unwrap().is_some());
        assert!(keep(dir.path(), "2026-11-18 05-15-00").unwrap().is_none());
    }

    /// A file with a field twice reads as its last — and is not a show's
    /// file: a show does not open with it. It is the same as nothing but
    /// itself, so a show that can be opened is not left unkept for it.
    #[test]
    fn a_file_not_as_a_save_writes_it_is_the_same_as_itself_alone() {
        let twice = "{\n  \"grid\": 1,\n  \"grid\": 2\n}";
        let once = "{\n  \"grid\": 2\n}             ";
        assert_eq!(twice.len(), once.len());
        assert!(!says_the_same(twice.as_bytes(), once.as_bytes()));
        let dir = show("scene", twice);
        assert!(keep(dir.path(), "2026-11-18 05-10-00").unwrap().is_some());
        std::fs::write(dir.path().join("stage.json"), once).unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-11-00").unwrap().is_some());
        // As long as the file a save writes of what it reads as, too (Codex).
        let twice = r#"{"snap":false,"snap":true,"outputs":[],"buses":[]}"#;
        let once = "{\n  \"snap\": true,\n  \"outputs\": [],\n  \"buses\": []\n}";
        assert_eq!(twice.len(), once.len());
        assert!(!says_the_same(twice.as_bytes(), once.as_bytes()));
        // A field twice deep inside, likewise.
        let deep = (r#"{"a": [{"b": 1, "b": 2}]}"#, r#"{"a": [{"b": 2      }]}"#);
        assert!(!says_the_same(deep.0.as_bytes(), deep.1.as_bytes()));
        // The same fields in another order are the same, however set out —
        // and with a number a save writes one way and reads another.
        let by_hand = ("{\"a\": 1, \"b\": 2}", "{\"b\": 2, \"a\": 1}");
        assert!(says_the_same(by_hand.0.as_bytes(), by_hand.1.as_bytes()));
        let small = (
            r#"{"opacity": 0.000001, "blend": "add", "on": true, "none": null}"#,
            r#"{"none": null, "on": true, "blend": "add", "opacity": 0.000001}"#,
        );
        assert!(says_the_same(small.0.as_bytes(), small.1.as_bytes()));
        let other = r#"{"none": null, "on": true, "blend": "add", "opacity": 0.000002}"#;
        assert!(!says_the_same(small.0.as_bytes(), other.as_bytes()));
        assert!(!says_the_same(b"not JSON", b"not JSON"));
    }

    #[test]
    fn two_in_one_second_are_two_copies() {
        let dir = show("scene", "stage");
        assert!(keep(dir.path(), "2026-11-18 05-10-00").unwrap().is_some());
        std::fs::write(dir.path().join("stage.json"), "stage, changed").unwrap();
        let second = keep(dir.path(), "2026-11-18 05-10-00").unwrap().expect("kept");
        assert_eq!(second.file_name().unwrap(), "2026-11-18 05-10-00 2");
        assert_eq!(read(&second, "stage.json"), "stage, changed");
        assert_eq!(kept(dir.path()), ["2026-11-18 05-10-00", "2026-11-18 05-10-00 2"]);
        // The second is the newest: the show as it has it is not kept again.
        assert!(keep(dir.path(), "2026-11-18 05-10-00").unwrap().is_none());
    }

    #[test]
    fn a_show_with_no_files_yet_and_a_copy_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        assert!(keep(dir.path(), "2026-11-18 05-10-00").unwrap().is_none());
        assert!(!dir.path().join(DIR).exists(), "no folder made for nothing");
        assert!(keep(&dir.path().join("never"), "2026-11-18 05-10-00").unwrap().is_none());

        // What a copy cut short left is no copy, and is in no copy's way.
        let dir = show("scene", "stage");
        let part = dir.path().join(DIR).join(".2026-11-18 05-10-00.part");
        std::fs::create_dir_all(&part).unwrap();
        std::fs::write(part.join("scene.json"), "half").unwrap();
        assert!(kept(dir.path()).is_empty());
        let copy = keep(dir.path(), "2026-11-18 05-10-00").unwrap().expect("kept");
        assert_eq!(read(&copy, "scene.json"), "scene");
        assert!(!part.exists());
    }

    #[test]
    fn a_copy_is_known_by_its_date() {
        assert!(is_stamp("2026-11-18 05-10-00"));
        assert!(is_stamp("2026-11-18 05-10-00 2"));
        assert!(!is_stamp("2026-11-18"));
        assert!(!is_stamp("mine"));
        assert!(!is_stamp(".2026-11-18 05-10-00.part"));
        assert!(!is_stamp("2026-11-18T05-10-00"));
    }
}
