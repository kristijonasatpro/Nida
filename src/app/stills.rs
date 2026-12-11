//! The camera button's part in the app: which picture a `SaveStill` means,
//! where its file goes, when it is copied, and saying what became of it (see
//! [`crate::still`]).

use super::VardaApp;
use crate::engine::{CommandResult, ErrorCode};
use std::path::PathBuf;

/// The folder stills go into instead of Downloads, as `NIDA_STILLS_FOLDER`
/// names it: a whole path, or none.
pub(super) fn folder_named(named: Option<std::ffi::OsString>) -> Option<PathBuf> {
    named
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
}

impl VardaApp {
    /// `SaveStill`: ask for a still of a channel's picture — Preview's — or,
    /// with none named, of Main's. Its picture is copied once the next frame
    /// is drawn ([`Self::begin_stills`]): never one a change made in the
    /// same breath has left undrawn. Nothing is drawn for it that the show
    /// would not draw: a channel's picture is the one it was last drawn
    /// with — this frame's, for the channel in Preview.
    pub(super) fn cmd_save_still(&mut self, channel_uuid: Option<&str>, quiet: bool) -> CommandResult {
        let what = match channel_uuid {
            None => "Main",
            Some(uuid) => {
                if !self.mixer.channels().iter().any(|c| c.uuid() == uuid) {
                    return CommandResult::Err {
                        code: ErrorCode::NotFound,
                        message: format!("the picture of channel {uuid}: there is no such channel"),
                    };
                }
                "Preview"
            }
        };
        let refused = |why: &str| CommandResult::Err {
            code: ErrorCode::Unavailable,
            message: format!("{what}'s picture: {why}"),
        };
        let Some(folder) = self.stills_into.clone().or_else(dirs::download_dir) else {
            return refused("this Mac has no Downloads folder");
        };
        match self.stills.ask(what, folder) {
            Ok(asked) => {
                self.stills_asked
                    .push((channel_uuid.map(str::to_string), asked.quietly(quiet)));
                CommandResult::Ok
            }
            Err(why) => refused(&why),
        }
    }

    /// The channels a still is asked of for the coming frame, by index: each
    /// is drawn in that frame, whatever it is else drawn for — a still of
    /// an input kept ready, or seen only as a tile, is of the frame it was
    /// asked in, not of a draw some frames old.
    pub(crate) fn stills_wanted(&self) -> Vec<usize> {
        self.stills_asked
            .iter()
            .filter_map(|(uuid, _)| uuid.as_deref())
            .filter_map(|uuid| self.mixer.channels().iter().position(|c| c.uuid() == uuid))
            .collect()
    }

    /// Copy the pictures of the stills asked for since the last frame, now
    /// that this one is `drawn`: Main's as the outputs get it, a channel's as
    /// Preview shows it — the pictures the monitors are made of. Of a frame
    /// that could not be drawn no still is made.
    pub(super) fn begin_stills(&mut self, drawn: bool) {
        for (channel_uuid, asked) in std::mem::take(&mut self.stills_asked) {
            if !drawn {
                self.stills
                    .fail(asked, "the frame it was to be of could not be drawn");
                continue;
            }
            let texture = match &channel_uuid {
                None => Some(self.mixer.composite_texture()),
                Some(uuid) => self
                    .mixer
                    .channels()
                    .iter()
                    .find(|c| c.uuid() == uuid)
                    .map(|channel| &channel.composite_texture),
            };
            match texture {
                Some(texture) => self.stills.take(&self.context, texture, asked),
                None => self.stills.fail(
                    asked,
                    "its channel was taken away before its picture was drawn",
                ),
            }
        }
    }

    /// Say what became of the stills finished since this was last asked: a
    /// notice with the file each is in, or why there is none.
    pub(super) fn report_stills(&mut self) {
        for landed in self.stills.landed() {
            match landed.saved {
                // (Asked for quietly: in the log, not in the window.)
                Ok(_) if landed.quiet => {}
                Ok(path) => self.session.notifications.info(format!(
                    "📷 {}'s picture saved: {}",
                    landed.what,
                    shown(&path, dirs::home_dir().as_deref())
                )),
                Err(why) => self
                    .session
                    .notifications
                    .error(format!("📷 Not saved: {}'s picture: {why}", landed.what)),
            }
        }
    }
}

/// A file's path as a notice shows it: from `~` when it is under `home`.
fn shown(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    home.and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |rest| format!("~/{}", rest.display()),
        )
}

#[cfg(test)]
mod tests {
    use super::{folder_named, shown};
    use crate::engine::{CommandResult, EngineCommand, ErrorCode};
    use crate::mixer::{MainSource, MixMode};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// An app whose stills go into `folder`, never into Downloads.
    fn headless_app(folder: &Path) -> super::VardaApp {
        let gpu =
            crate::renderer::context::GpuContext::new_headless().expect("a GPU for this test");
        let config = crate::testing::headless_config();
        let mut app = super::VardaApp::new(gpu, &config).expect("an app");
        app.stills_into = Some(folder.to_path_buf());
        app
    }

    /// A still asked of an input that is only kept ready (staged on a
    /// bus's Preview), or seen only as a tile, is of the frame it was asked
    /// in: the input is drawn in that frame, and is not among those kept
    /// ready for it.
    #[test]
    fn a_still_of_a_staged_input_has_it_drawn_in_its_frame() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = headless_app(folder.path());
        let made = |app: &mut super::VardaApp, cmd: EngineCommand| match app.execute_command(cmd) {
            crate::engine::CommandResult::OkWithId { uuid } => uuid,
            other => panic!("{other:?}"),
        };
        // (Off air: Main shows what it is given, and is given nothing.)
        ok(
            &mut app,
            EngineCommand::SetMixMode {
                mode: crate::mixer::MixMode::Program,
            },
        );
        let staged = made(&mut app, EngineCommand::AddChannel);
        made(
            &mut app,
            EngineCommand::AddSolidColorDeck {
                channel_uuid: staged.clone(),
                color: [1.0, 0.0, 0.0, 1.0],
            },
        );
        let bus = made(
            &mut app,
            EngineCommand::AddBus {
                name: "LED".into(),
                width: 1920,
                height: 1080,
            },
        );
        app.execute_command(EngineCommand::SetBusPreview {
            uuid: bus,
            input: crate::bus::BusInputRef::Channel(staged.clone()),
        });
        let index = app
            .mixer
            .channels()
            .iter()
            .position(|c| c.uuid() == staged)
            .unwrap();
        for _ in 0..3 {
            frame(&mut app);
        }
        assert_eq!(app.staged_channels(), vec![index], "kept ready");
        assert!(app.stills_wanted().is_empty());
        ok(&mut app, still(Some(&staged)));
        assert_eq!(app.stills_wanted(), vec![index]);
        assert!(app.staged_channels().is_empty(), "drawn for its still");
        frame(&mut app);
        assert_eq!(app.mixer.drawn_as(index), crate::mixer::Drawn::Watched);
        // The frame after: kept ready again.
        assert!(app.stills_wanted().is_empty());
        frame(&mut app);
        assert_eq!(app.mixer.drawn_as(index), crate::mixer::Drawn::Ready);
    }

    fn ok(app: &mut super::VardaApp, cmd: EngineCommand) {
        let said = format!("{cmd:?}");
        let answer = app.execute_command(cmd);
        assert!(
            matches!(answer, CommandResult::Ok | CommandResult::OkWithId { .. }),
            "{said}: {answer:?}"
        );
    }

    fn frame(app: &mut super::VardaApp) {
        app.advance_frame_state();
        app.render_mixer_frame();
    }

    fn still(channel_uuid: Option<&str>) -> EngineCommand {
        EngineCommand::SaveStill {
            channel_uuid: channel_uuid.map(str::to_string),
            quiet: false,
        }
    }

    /// Every notice the window has been given, oldest first — not only
    /// those still up: a notice is up for a few seconds, and five at the
    /// most are, whatever else a Mac has to say meanwhile.
    fn notices(app: &super::VardaApp) -> Vec<String> {
        app.session
            .notifications
            .history()
            .iter()
            .map(|n| n.message.clone())
            .collect()
    }

    /// The notices that are a still's: those starting with 📷. (A Mac with
    /// sound inputs of its own has other things to say meanwhile.)
    fn of_stills(app: &super::VardaApp) -> Vec<String> {
        notices(app)
            .into_iter()
            .filter(|m| m.starts_with("📷"))
            .collect()
    }

    /// The notices once `many` starting with 📷 are among them — frames
    /// drawn meanwhile, as a show draws them.
    fn said_of_stills(app: &mut super::VardaApp, many: usize) -> Vec<String> {
        let asked = Instant::now();
        loop {
            frame(app);
            app.update_notifications();
            let said = of_stills(app);
            if said.len() >= many {
                return said;
            }
            assert!(
                asked.elapsed() < Duration::from_secs(30),
                "{many} stills to be said of: {said:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The notices starting with 📷 once `many` are there — with no frame
    /// drawn meanwhile: what was copied was copied before this.
    fn said_with_no_frame_drawn(app: &mut super::VardaApp, many: usize) -> Vec<String> {
        let asked = Instant::now();
        loop {
            app.update_notifications();
            let said = of_stills(app);
            if said.len() >= many {
                return said;
            }
            assert!(
                asked.elapsed() < Duration::from_secs(30),
                "{many} stills to be said of: {said:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn jpegs_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The one JPEG in `folder` whose name begins so: its size and the
    /// colour of its middle.
    fn picture(folder: &Path, begins: &str) -> ((u32, u32), [u8; 3]) {
        let names: Vec<_> = jpegs_in(folder)
            .into_iter()
            .filter(|n| n.starts_with(begins))
            .collect();
        assert_eq!(names.len(), 1, "one file beginning “{begins}”: {names:?}");
        let read = image::open(folder.join(&names[0]))
            .expect("a picture")
            .to_rgb8();
        let middle = read.get_pixel(read.width() / 2, read.height() / 2).0;
        ((read.width(), read.height()), middle)
    }

    fn is(colour: [u8; 3], want: [u8; 3]) -> bool {
        colour
            .iter()
            .zip(want)
            .all(|(got, want)| got.abs_diff(want) <= 8)
    }

    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

    /// A show of two channels, the first all red and on Main, the second
    /// all blue and in Preview — drawn every frame, as the control window
    /// has the channel in its Preview drawn: their uuids.
    fn red_on_main_and_blue(app: &mut super::VardaApp) -> (String, String) {
        while app.mixer.channels().len() < 2 {
            ok(app, EngineCommand::AddChannel);
        }
        let uuids: Vec<String> = app.mixer.channels()[..2]
            .iter()
            .map(|c| c.uuid().to_string())
            .collect();
        for (uuid, color) in uuids.iter().zip([RED, BLUE]) {
            ok(
                app,
                EngineCommand::AddSolidColorDeck {
                    channel_uuid: uuid.clone(),
                    color,
                },
            );
        }
        ok(
            app,
            EngineCommand::SetMixMode {
                mode: MixMode::Program,
            },
        );
        ok(
            app,
            EngineCommand::TakeToMain {
                source: MainSource::Channel(uuids[0].clone()),
                fade: false,
            },
        );
        app.set_preview_channels(vec![1]);
        for _ in 0..3 {
            frame(app);
        }
        (uuids[0].clone(), uuids[1].clone())
    }

    #[test]
    fn a_path_under_home_is_shown_from_the_tilde() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            shown(
                Path::new("/Users/someone/Downloads/Nida Main.jpg"),
                Some(home)
            ),
            "~/Downloads/Nida Main.jpg"
        );
        assert_eq!(
            shown(Path::new("/Volumes/Disk/Nida Main.jpg"), Some(home)),
            "/Volumes/Disk/Nida Main.jpg"
        );
        assert_eq!(
            shown(Path::new("/Volumes/Disk/Nida Main.jpg"), None),
            "/Volumes/Disk/Nida Main.jpg"
        );
    }

    /// A program taking stills of a show someone is running (Max5's
    /// measurements on KJ's show, Dec 2026) asks quietly: the file is
    /// saved, and the control window is not told of it — where a still the
    /// operator asked for is.
    #[test]
    fn a_still_asked_for_quietly_is_saved_with_no_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(dir.path());
        frame(&mut app);
        ok(
            &mut app,
            EngineCommand::SaveStill {
                channel_uuid: None,
                quiet: true,
            },
        );
        let files = |dir: &Path| std::fs::read_dir(dir).map_or(0, Iterator::count);
        let asked = Instant::now();
        while files(dir.path()) == 0 && asked.elapsed() < Duration::from_secs(30) {
            frame(&mut app);
            app.update_notifications();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(files(dir.path()), 1, "saved");
        // Its outcome has landed (its file is there) and been heard of:
        // nothing said of it.
        let waited = Instant::now();
        while waited.elapsed() < Duration::from_millis(400) {
            frame(&mut app);
            app.update_notifications();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(of_stills(&app).is_empty(), "{:?}", of_stills(&app));
        ok(&mut app, still(None));
        let said = said_of_stills(&mut app, 1);
        assert_eq!(said.len(), 1, "only the one asked for aloud: {said:?}");
        assert!(said[0].contains("saved"), "{said:?}");
    }

    /// Only a whole path stands in for Downloads: one that hangs on where
    /// Nida was started from is not gone by.
    #[test]
    fn only_a_whole_path_stands_in_for_downloads() {
        assert_eq!(folder_named(None), None);
        assert_eq!(folder_named(Some("stills".into())), None);
        assert_eq!(folder_named(Some("".into())), None);
        assert_eq!(
            folder_named(Some("/Volumes/Disk/stills".into())),
            Some(PathBuf::from("/Volumes/Disk/stills"))
        );
    }

    /// As the docs give it: nothing named is Main's picture.
    #[test]
    fn the_command_reads_with_nothing_named() {
        let read = |json: &str| serde_json::from_str::<EngineCommand>(json).expect(json);
        assert!(matches!(
            read(r#"{"SaveStill": {}}"#),
            EngineCommand::SaveStill {
                channel_uuid: None,
                quiet: false
            }
        ));
        assert!(matches!(
            read(r#"{"SaveStill": {"channel_uuid": "abc"}}"#),
            EngineCommand::SaveStill { channel_uuid: Some(uuid), quiet: false } if uuid == "abc"
        ));
    }

    /// A still changes nothing of the show: no step of history for it, and
    /// nothing for Undo to take back.
    #[test]
    fn a_still_is_no_step_of_history() {
        for channel_uuid in [None, Some("a-channel")] {
            let cmd = still(channel_uuid);
            assert!(
                !super::super::commands::command_is_undoable(&cmd),
                "{cmd:?}"
            );
        }
    }

    /// Each still is of its own picture, at the show's size: Main's of what
    /// is on Main, a channel's of that channel — told apart by their
    /// colours — each named for which it is, and a notice saying where.
    #[test]
    fn each_still_is_of_its_own_picture_and_says_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(dir.path());
        let (red, blue) = red_on_main_and_blue(&mut app);
        let size = app.mixer.composite_texture().size();
        let size = (size.width, size.height);

        ok(&mut app, still(None));
        assert!(
            jpegs_in(dir.path()).is_empty(),
            "nothing copied before a frame is drawn"
        );
        let said = said_of_stills(&mut app, 1);
        let names = jpegs_in(dir.path());
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(
            said[0].starts_with("📷 Main's picture saved: ") && said[0].ends_with(&names[0]),
            "{said:?}"
        );
        let (its_size, colour) = picture(dir.path(), "Nida Main 20");
        assert_eq!(its_size, size);
        assert!(
            is(colour, [254, 0, 0]),
            "what is on Main, the red channel: {colour:?}"
        );

        ok(&mut app, still(Some(&blue)));
        let said = said_of_stills(&mut app, 2);
        assert!(
            said.iter()
                .any(|m| m.starts_with("📷 Preview's picture saved: ")),
            "{said:?}"
        );
        let (its_size, colour) = picture(dir.path(), "Nida Preview 20");
        assert_eq!(its_size, size);
        assert!(is(colour, [0, 0, 254]), "the blue channel's: {colour:?}");

        // The red channel's own, into a folder of its own to tell it from
        // the blue one's.
        let other = tempfile::tempdir().unwrap();
        app.stills_into = Some(other.path().to_path_buf());
        ok(&mut app, still(Some(&red)));
        said_of_stills(&mut app, 3);
        let (_, colour) = picture(other.path(), "Nida Preview 20");
        assert!(is(colour, [254, 0, 0]), "the red channel's: {colour:?}");
    }

    /// A still is of the one frame drawn next after it was asked for: a cut
    /// taken in the same breath is in it — its picture copied with that
    /// frame, no later: no other frame is drawn before its file is there —
    /// with Main made of its input's own picture and with Main put together
    /// anew; and so is a new size: never a picture the change left undrawn.
    #[test]
    fn a_still_is_of_the_frame_drawn_next() {
        let take = |source: &str| EngineCommand::TakeToMain {
            source: MainSource::Channel(source.to_string()),
            fade: false,
        };
        for through in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = headless_app(dir.path());
            app.mixer.pass_main_through = through;
            let (red, blue) = red_on_main_and_blue(&mut app);
            ok(&mut app, still(None));
            ok(&mut app, take(&blue));
            frame(&mut app);
            assert_eq!(
                app.mixer.main_passed_through(),
                through,
                "Main made the way meant"
            );
            said_with_no_frame_drawn(&mut app, 1);
            let (_, colour) = picture(dir.path(), "Nida Main 20");
            assert!(
                is(colour, [0, 0, 254]),
                "Main as cut to, through {through}: {colour:?}"
            );

            let other = tempfile::tempdir().unwrap();
            app.stills_into = Some(other.path().to_path_buf());
            ok(&mut app, take(&red));
            ok(
                &mut app,
                EngineCommand::SetRenderResolution {
                    width: 1280,
                    height: 720,
                },
            );
            ok(&mut app, still(None));
            frame(&mut app);
            said_with_no_frame_drawn(&mut app, 2);
            let (size, colour) = picture(other.path(), "Nida Main 20");
            assert_eq!(size, (1280, 720));
            assert!(
                is(colour, [254, 0, 0]),
                "drawn at the new size, through {through}: {colour:?}"
            );
        }
    }

    /// Main's still is the picture the outputs get, a channel's the one
    /// Preview shows: with a look set on Main (a tone curve that turns
    /// white into a light grey), Main's still has it and the channel's own
    /// has not.
    #[test]
    fn mains_still_is_what_the_outputs_get() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(dir.path());
        let white = app.mixer.channels()[0].uuid().to_string();
        ok(
            &mut app,
            EngineCommand::AddSolidColorDeck {
                channel_uuid: white.clone(),
                color: [1.0, 1.0, 1.0, 1.0],
            },
        );
        ok(
            &mut app,
            EngineCommand::SetMixMode {
                mode: MixMode::Program,
            },
        );
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Channel(white.clone()),
                fade: false,
            },
        );
        ok(
            &mut app,
            EngineCommand::SetTonemapMode(crate::engine::value::render::TonemapMode::Aces),
        );
        app.set_preview_channels(vec![0]);
        for _ in 0..3 {
            frame(&mut app);
        }
        ok(&mut app, still(None));
        ok(&mut app, still(Some(&white)));
        said_of_stills(&mut app, 2);
        let (_, main) = picture(dir.path(), "Nida Main 20");
        let (_, preview) = picture(dir.path(), "Nida Preview 20");
        assert!(
            is(preview, [254, 254, 254]),
            "the channel as Preview shows it: {preview:?}"
        );
        assert!(
            main.iter().all(|c| (150..240).contains(c)),
            "Main with its look: {main:?}"
        );
    }

    /// Of a frame that could not be drawn no still is made: said, and its
    /// place free again.
    #[test]
    fn no_still_is_made_of_a_frame_that_could_not_be_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(dir.path());
        ok(&mut app, still(None));
        app.begin_stills(false);
        assert!(app.stills_asked.is_empty());
        app.update_notifications();
        assert_eq!(
            of_stills(&app),
            ["📷 Not saved: Main's picture: the frame it was to be of could not be drawn"]
        );
        assert!(jpegs_in(dir.path()).is_empty());
        ok(&mut app, still(None));
        ok(&mut app, still(None));
    }

    /// A channel that is not there is refused, with nothing asked for; one
    /// taken away between the asking and the frame is said in a notice.
    #[test]
    fn a_still_of_a_channel_that_is_not_there_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(dir.path());
        let (_, blue) = red_on_main_and_blue(&mut app);
        let answer = app.execute_command(still(Some("no-such-channel")));
        assert!(
            matches!(&answer, CommandResult::Err { code: ErrorCode::NotFound, message } if message.contains("no-such-channel")),
            "{answer:?}"
        );
        assert!(app.stills_asked.is_empty());

        // (A show keeps two channels at the least: one more, to take one away.)
        ok(&mut app, EngineCommand::AddChannel);
        ok(&mut app, still(Some(&blue)));
        ok(
            &mut app,
            EngineCommand::RemoveChannel { channel_uuid: blue },
        );
        let said = said_of_stills(&mut app, 1);
        assert_eq!(
            said,
            ["📷 Not saved: Preview's picture: its channel was taken away before its picture was drawn"]
        );
        assert!(jpegs_in(dir.path()).is_empty());
        // Its place is free again: as many as ever can be asked for.
        ok(&mut app, still(None));
        ok(&mut app, still(None));
    }

    /// A folder that is not there: the still is taken, and the notice says
    /// why there is no file.
    #[test]
    fn a_still_that_cannot_be_written_is_an_error_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(&dir.path().join("not here"));
        ok(&mut app, still(None));
        let said = said_of_stills(&mut app, 1);
        assert!(
            said[0].starts_with("📷 Not saved: Main's picture: there is no folder"),
            "{said:?}"
        );
    }

    /// The camera button pressed with as many pictures on their way as may
    /// be: refused, and said in a notice — from the window too, where
    /// nothing else would show it.
    #[test]
    fn a_press_too_many_is_said_in_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = headless_app(dir.path());
        ok(&mut app, still(None));
        ok(&mut app, still(None));
        let answer = app.execute_command(still(None));
        assert!(
            matches!(&answer, CommandResult::Err { code: ErrorCode::Unavailable, message }
                if message == "Main's picture: the pictures asked for before it are still being saved"),
            "{answer:?}"
        );
        let mut actions = crate::usecases::ui::UIActions::new();
        actions.commands.push(still(None));
        app.apply_engine_actions(&mut actions);
        // Up in the window now, where the operator sees it — not only
        // written in its history.
        let said: Vec<String> = app
            .session
            .notifications
            .visible()
            .iter()
            .map(|n| n.message.clone())
            .collect();
        assert!(
            said.iter().any(|m| m
                == "📷 Not saved: Main's picture: the pictures asked for before it are still being saved"),
            "{said:?}"
        );
        // The two asked for first are saved all the same.
        said_of_stills(&mut app, 3);
        assert_eq!(jpegs_in(dir.path()).len(), 2);
    }
}
