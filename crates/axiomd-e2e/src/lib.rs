//! Drives the real axiomd, headless, and asserts what the user would see.
//!
//! ```no_run
//! # use std::path::Path;
//! let app = axiomd_e2e::launch(Path::new("notes.md"));
//!
//! assert_eq!(app.dom_text("h1"), "Notes");
//! assert_eq!(app.window_count(), 1);
//! assert!(app.close().is_empty(), "something outlived the application");
//! ```
//!
//! # What "real" means here
//!
//! [`launch`] starts the shipped `axiomd` binary as its own process, on a headless
//! compositor of its own, with a private set of configuration directories — nothing
//! is stubbed and no code path is test-only. Commands travel to the running
//! application over its test-control channel and land where a user's action lands:
//! [`App::open`] goes through the call a double-click in Files ends in,
//! [`App::activate`] activates the very action a menu item does. What comes back is
//! what a user could observe — the rendered DOM, the window's title, the number of
//! windows, the pixels.
//!
//! The document itself is unchanged by being tested. It is still displayed with
//! JavaScript off and under its own content-security policy; [`App::dom`] reads it
//! from a separate JavaScript world, which is what lets the document keep every
//! restriction while the test still sees the result.
//!
//! # No sleeps
//!
//! Every wait here is a condition with a deadline: the application connecting, a
//! document appearing in the DOM, a window count changing, the process exiting. A
//! wait that could be answered by sleeping "long enough" is a flaky test waiting to
//! happen, so there are none.

#![deny(missing_docs)]

pub mod budget;
mod containment;
mod control;
pub mod corpus;
mod crash;
mod display;
mod golden;
pub mod parity;
mod process;
mod recent;
mod scratch;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub use containment::{Whereabouts, in_the_installed_sandbox};
pub use golden::{SHADING_ROWS, Screenshot};
pub use process::Footprint;
pub use recent::RecentDocument;

use containment::Session;
use control::Control;
use crash::Watch;
use display::{Display, Environment};
pub(crate) use scratch::Scratch;

/// How long a condition — a document rendering, a window closing — may take before
/// the test that waited for it fails.
const SETTLES_WITHIN: Duration = Duration::from_secs(30);

/// The documents one test opens, in a directory of their own that goes away with it.
///
/// A directory rather than a file because a Markdown document is rarely alone: the
/// image it references, the note it links to and the file it is compared against all
/// have to resolve relative to it, exactly as they do in the user's folder.
pub struct Fixture {
    scratch: Scratch,
}

impl Fixture {
    /// Creates an empty folder for a test's documents. `label` names it, so anything
    /// a killed run leaves behind says which test made it.
    pub fn new(label: &str) -> Fixture {
        Fixture {
            scratch: Scratch::new(label),
        }
    }

    /// Writes `contents` to `name` in the folder and returns the path to open.
    pub fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.scratch.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|error| panic!("{parent:?}: {error}"));
        }
        std::fs::write(&path, contents).unwrap_or_else(|error| panic!("write {path:?}: {error}"));
        path
    }
}

/// The outline sidebar as one moment of reading leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outline {
    /// Whether the sidebar is beside the document at all.
    pub shown: bool,
    /// The name in the title row over the list — the document the sidebar is an index
    /// of.
    pub title: String,
    /// What the title row says beside that name: how many sections the document has,
    /// or an empty string for a document with none.
    pub count: String,
    /// Whether the title row is the one drawn as the reader's place — which is what
    /// "the reader is above the first heading" looks like, and the one state in which
    /// no row of the list is marked (issue #50).
    pub at_the_title: bool,
    /// The rows the reader can see, top to bottom. A section folded away takes its own
    /// rows out of this, exactly as it takes them off the screen.
    pub rows: Vec<Row>,
    /// The words of the section highlighted as the one the reader is in, or an empty
    /// string when none is.
    pub section: String,
    /// What the sidebar says in place of a list — a document with no headings — or an
    /// empty string while it is listing them.
    pub notice: String,
}

impl Outline {
    /// The sections on screen, in document order, each as its heading level and its
    /// words — `h2 Getting started`.
    pub fn headings(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| format!("h{} {}", row.level, row.text))
            .collect()
    }

    /// The row reading `text`, for a test that is about one section of the outline.
    pub fn row(&self, text: &str) -> Row {
        self.rows
            .iter()
            .find(|row| row.text == text)
            .unwrap_or_else(|| {
                panic!(
                    "the sidebar is not showing a section called {text:?}, only {:?}",
                    self.headings()
                )
            })
            .clone()
    }
}

/// One row of the outline, as the reader meets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The heading level it is written at, which is what its weight, its size and its
    /// indentation say.
    pub level: u8,
    /// Its words, as the row shows them — no `#` marks and no markup.
    pub text: String,
    /// Whether it has a chevron: a section with sections under it.
    pub expandable: bool,
    /// Whether that chevron is turned down, so the sections under it are on screen.
    /// Always false for a row that has none.
    pub expanded: bool,
    /// Whether this is the row drawn as the reader's place.
    pub current: bool,
}

/// The search bar as one moment of searching leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    /// Whether the bar is up at all.
    pub shown: bool,
    /// What the reader has typed into it.
    pub query: String,
    /// The counter beside the entry — `3 of 12`, `No results`, or empty while there is
    /// nothing to count.
    pub counter: String,
    /// What the bar says about having just carried the reader past an end of the
    /// document, or an empty string when the last step did not.
    pub wrap: String,
    /// Whether the case toggle is pressed.
    pub cased: bool,
}

/// The header bar's switch between reading and editing, as the reader — and a screen
/// reader — meets it.
///
/// One question rather than four, because the four are only meaningful together: a
/// control drawn as one mode while it announces the other is exactly the defect this
/// is here to catch (issue #28).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeSwitch {
    /// The symbolic icon drawn on it — or `image-missing`, which is the glyph the
    /// reader is looking at instead when the icon theme has no icon of that name.
    pub icon: String,
    /// What hovering it says.
    pub tooltip: String,
    /// What a screen reader announces it as: its accessible name, and `"undefined"`
    /// when it has never been given one.
    pub announced: String,
    /// Whether it reads as pressed — the toggle's own way of saying which mode the
    /// window is in, as distinct from where pressing it goes.
    pub pressed: bool,
}

/// The header bar as the reader meets it at the width the window happens to be.
///
/// One question rather than three, because the three are only meaningful together: a
/// header is readable exactly when the title it is showing fits in the room the
/// controls beside it leave (issue #30).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The name the title is saying — the document's, with a bullet in front of it
    /// while there is work in it that is not on disk.
    pub title: String,
    /// What it says under that name: where the reader keeps the document, with their
    /// home shortened. Never a path the desktop's document portal invented (issue #24).
    pub where_it_lives: String,
    /// The same in full, which is what hovering the title says — where a path too long
    /// for a header bar goes.
    pub in_full: String,
    /// Whether the reader is reading the whole of that name or an ellipsis where its
    /// end should be.
    pub cut: bool,
    /// Every control drawn in the strip, in the order the header bar holds them, by
    /// what hovering it says — which is the only name a symbolic icon has.
    pub controls: Vec<String>,
}

impl Header {
    /// Whether the reader can press something the header says `wanted`.
    pub fn offers(&self, wanted: &str) -> bool {
        self.controls.iter().any(|control| control == wanted)
    }
}

/// One control the reader can press, and the two names it carries.
///
/// The two are one name read two ways: hovering shows the words with the key in
/// brackets, a screen reader announces the words alone. They are kept together here
/// because a control named for the pointer and not for the screen reader is exactly the
/// defect a test of either one alone would miss (issue #32).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The action pressing it fires, in full, or empty for a control bound to none.
    pub action: String,
    /// The key that action is installed on, spelled the way GTK spells it for a reader.
    /// Empty when the action is on no key, or when there is no action.
    pub key: String,
    /// What hovering it says.
    pub tooltip: String,
    /// What a screen reader announces it as, and `"undefined"` for a control that was
    /// never given a name of its own.
    pub announced: String,
}

/// One thing the preferences dialog says: a group's heading, or a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// Whether this is a heading over rows rather than a row itself.
    pub heading: bool,
    /// The words in bold: a group's title, or a row's.
    pub title: String,
    /// The line under them, empty when there is none.
    pub subtitle: String,
    /// What a choice offers, in the order it offers them; empty for anything else.
    pub options: Vec<String>,
}

/// The main menu as the reader meets it.
///
/// One question rather than two, because a menu offering something nobody can open is
/// not offering it: what is in it and whether it is open are the same moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    /// Whether the menu is open in front of the reader.
    pub open: bool,
    /// Everything it offers, in order, as the words on it and the detailed action
    /// pressing it fires — a submenu by its own words and an empty action, followed by
    /// what is inside it. The zoom row is a widget rather than an item and is not
    /// among them.
    pub items: Vec<(String, String)>,
    /// What the zoom row in the menu says the document is scaled to, or an empty
    /// string when the menu is not showing that row at all.
    pub zoom: String,
}

impl Menu {
    /// What the menu offers, as pairs a test can spell out.
    pub fn offers(&self) -> Vec<(&str, &str)> {
        self.items
            .iter()
            .map(|(label, action)| (label.as_str(), action.as_str()))
            .collect()
    }
}

/// The source view's context menu as the reader meets it (issue #59).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenu {
    /// Whether the menu is open in front of the reader.
    pub open: bool,
    /// Every row in it the reader can press, in order, as the words on it and the
    /// detailed action pressing it fires — `("sentence", "spelling.correct::sentence")`.
    /// A row GTK hides or greys is not among them, and nor is anything on a submenu
    /// page that is not showing; a row that opens a submenu has an empty action.
    pub items: Vec<(String, String)>,
}

impl ContextMenu {
    /// What the menu offers, as pairs a test can spell out.
    pub fn offers(&self) -> Vec<(&str, &str)> {
        self.items
            .iter()
            .map(|(label, action)| (label.as_str(), action.as_str()))
            .collect()
    }
}

/// What the About dialog says about the build the reader is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    /// The application's name, as it is shown.
    pub name: String,
    /// Who it says wrote it.
    pub developer: String,
    /// The version of the binary that is running.
    pub version: String,
    /// The licence it says it is under, by GTK's own name for it — `Gpl30` is the GNU
    /// GPL version 3 or later, and `Unknown` is a dialog that would tell the reader
    /// nothing.
    pub license: String,
    /// Where its "Website" link goes.
    pub website: String,
    /// Where its "Report an Issue" link goes.
    pub issues: String,
    /// Every extra link row the dialog offers beside those, as the reader reads them:
    /// what each is titled, and where activating it goes.
    pub links: Vec<(String, String)>,
}

/// Where one part of a window is drawn, in window coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// How far from the window's left edge the part starts.
    pub x: i32,
    /// How far from its top edge.
    pub y: i32,
    /// How wide the part is drawn.
    pub width: i32,
    /// How tall.
    pub height: i32,
    /// The narrowest this part can be drawn. A part whose `least` is wider than the
    /// room it is given is one the reader sees with its ends cut off.
    pub least: i32,
}

impl Bounds {
    /// The coordinate just past this part's right edge.
    pub fn right(&self) -> i32 {
        self.x + self.width
    }
}

/// Where the parts of a window that share its width are, all measured at one moment.
///
/// One question rather than four, because the four only mean anything against each
/// other: a search bar is over the document exactly when it starts where the outline
/// ends and is as wide as the document beneath it, and it fits exactly when it needs no
/// more room than the window has left over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The window itself — what everything else has to fit inside.
    pub window: Bounds,
    /// The header bar. As wide as the window once it fits in it, and wider than the
    /// window when it does not — which is the reader losing its ends off the edge.
    pub header: Bounds,
    /// The outline sidebar, or all zeroes when the window is not showing one.
    pub sidebar: Bounds,
    /// The surface the document itself is on — the rendered page or the source.
    pub document: Bounds,
    /// The search bar. Zero height while it is shut.
    pub search: Bounds,
}

/// The settings store one or more launches share.
///
/// Preferences outlive the application that changed them, so a test about them needs
/// somewhere for them to live that is neither the developer's own settings nor gone
/// the moment the application is. This is that place: a store of one test's own, which
/// a launch is pointed at with [`launch_with`] and which the next launch over the same
/// store still finds.
///
/// It is also where the *desktop's* own settings live for a launch, because GSettings
/// keeps both in the one store: [`Preferences::set_high_contrast`] is how a test says
/// what kind of desktop the application is running on.
pub struct Preferences {
    scratch: Scratch,
    /// Whether the desktop this store belongs to animates. Off for every launch here
    /// unless a test says otherwise ([`Preferences::animating`]).
    animations: bool,
    /// Whether the desktop this store belongs to publishes its style the way a real one
    /// does ([`Preferences::with_a_settings_portal`]).
    settings_portal: bool,
}

impl Preferences {
    /// An empty store — every setting at the value a first run gets.
    pub fn new(label: &str) -> Preferences {
        Preferences {
            scratch: Scratch::new(label),
            animations: false,
            settings_portal: false,
        }
    }

    /// Says this store's desktop publishes its style the way a real desktop publishes
    /// it: through `org.freedesktop.portal.Settings`, on the session a launch over this
    /// store is given.
    ///
    /// It is the only route there is for a *sandboxed* launch. Inside a flatpak,
    /// `org.gnome.desktop.interface` is the application's own settings rather than the
    /// desktop's — the reader's dconf is not in the sandbox, and none of the permissions
    /// axiomd holds would put it there — so an application that had only GSettings to
    /// read would see a desktop that is forever light. [`Preferences::set_dark`] is what
    /// the desktop then says through it.
    ///
    /// Off for every other launch, and deliberately: a portal is a service the bus has
    /// to start before the application can ask it anything, and every probe that is not
    /// about the desktop's style — the budgets among them — should meet the same
    /// session it always did.
    pub fn with_a_settings_portal(mut self) -> Preferences {
        self.settings_portal = true;
        self
    }

    /// Says this store's desktop animates.
    ///
    /// Every launch here runs on a desktop whose `enable-animations` is off, so that a
    /// screenshot can never catch a widget mid-transition — which makes every one of
    /// them a desktop asking for reduced motion. A test about the one movement a
    /// document makes has to say otherwise, and this is how a reader says it: their
    /// desktop's own animation setting, exactly as on a real one.
    pub fn animating(mut self) -> Preferences {
        self.animations = true;
        self
    }

    /// A store the reader has already been in: `key` is set to `value` before the
    /// application is ever started.
    ///
    /// Written the way GLib's keyfile backend writes it, which is the same file the
    /// dialog produces — `wait_until` reads settings back out of it.
    pub fn with(label: &str, key: &str, value: &str) -> Preferences {
        let preferences = Preferences::new(label);
        let keyfile = preferences.keyfile();
        if let Some(parent) = keyfile.parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|error| panic!("create {parent:?}: {error}"));
        }
        std::fs::write(&keyfile, format!("[io/github/etf/axiomd]\n{key}={value}\n"))
            .unwrap_or_else(|error| panic!("write {keyfile:?}: {error}"));
        preferences
    }

    /// Puts the desktop this store belongs to into high contrast, or takes it out —
    /// before a launch, or while one is reading.
    ///
    /// The reader never chooses this in axiomd: it is the desktop's accessibility
    /// setting, and this is a test standing in for the reader having set it there.
    /// Everything already in the store is kept, so a launch that has written its own
    /// preferences does not lose them to this.
    pub fn set_high_contrast(&self, high_contrast: bool) {
        display::pin_setting(
            self.scratch.path(),
            display::A11Y_GROUP,
            "high-contrast",
            &high_contrast.to_string(),
        );
    }

    /// Puts the desktop this store belongs to into dark, or back into light — before a
    /// launch, or while one is reading.
    ///
    /// The desktop's own setting, exactly where a desktop keeps it, and never axiomd's
    /// `theme` preference: what a probe over this asserts is that the application
    /// *followed* the desktop, which an in-app override would prove nothing about.
    ///
    /// A launch of the binary reads it straight out of this store. A sandboxed launch
    /// reads it through the settings portal, which reads it out of this store — so a
    /// store a sandboxed probe flips has to have been built with
    /// [`Preferences::with_a_settings_portal`].
    pub fn set_dark(&self, dark: bool) {
        display::pin_setting(
            self.scratch.path(),
            display::DESKTOP_GROUP,
            "color-scheme",
            match dark {
                true => "'prefer-dark'",
                false => "'default'",
            },
        );
    }

    /// Keeps `font` among the fonts of the reader whose desktop this store is, under
    /// `name`.
    ///
    /// The reader's own font directory on the *host*, which is the point: a sandbox has
    /// none of it unless flatpak binds the host's font directories into it, and that
    /// binding — flatpak's own, granted by no permission axiomd asks for — is what a
    /// probe over this is about. Nothing else in this harness makes the file reachable:
    /// it is inside the store's directory, which a sandbox reaches only as the home
    /// flatpak was told to build the launch's world under.
    pub fn install_font(&self, name: &str, font: &[u8]) {
        let fonts = self.the_readers_home().join(".local/share/fonts");
        std::fs::create_dir_all(&fonts).unwrap_or_else(|error| panic!("create {fonts:?}: {error}"));
        let path = fonts.join(name);
        std::fs::write(&path, font).unwrap_or_else(|error| panic!("write {path:?}: {error}"));
    }

    /// The font family the packaged application's own fontconfig really resolves
    /// `pattern` to, asked inside the installed sandbox of this store's world.
    ///
    /// The answer a sandboxed WebKit lays text out with, read from the package rather
    /// than from what flatpak's documentation says it binds. A family this store has
    /// never [`installed`](Preferences::install_font) comes back as whatever the runtime
    /// falls back to, which is what makes an answer naming it worth something.
    pub fn font_resolved_in_the_sandbox(&self, pattern: &str) -> String {
        containment::font_resolved_in_the_installed_sandbox(&self.the_readers_home(), pattern)
    }

    /// The home the reader whose desktop this store is has — the one flatpak builds a
    /// sandboxed launch's world under, and so the one whose fonts a sandbox can see.
    fn the_readers_home(&self) -> PathBuf {
        display::sandbox_home(self.scratch.path(), Some(self.scratch.path()))
    }

    /// What the store holds for `key` now, as it is written down, or `None` while the
    /// reader has never changed that setting.
    ///
    /// The far side of the preferences dialog, like [`Preferences::wait_until`], and
    /// for the assertion that one cannot make: that a setting is *still* what it was
    /// after something that must not have touched it.
    pub fn holds(&self, key: &str) -> Option<String> {
        let stored = std::fs::read_to_string(self.keyfile()).ok()?;
        stored
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim().to_owned())
    }

    /// Waits until the store holds `value` for `key`, and fails saying what it holds
    /// instead.
    ///
    /// This is the far side of the preferences dialog: read from the file the
    /// application wrote rather than asked of the application. Settings reach that
    /// file through the main loop, so a test that read it once would be racing the
    /// write it is about to assert.
    pub fn wait_until(&self, key: &str, value: &str) {
        let deadline = Instant::now() + SETTLES_WITHIN;
        loop {
            let stored = self.holds(key);
            if stored.as_deref() == Some(value) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "waited {SETTLES_WITHIN:?} for {key} to be {value} in the reader's \
                 settings and it is {stored:?}",
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Where GLib's keyfile backend keeps this store, under the configuration
    /// directory the launch is given.
    fn keyfile(&self) -> PathBuf {
        self.scratch.path().join("glib-2.0/settings/keyfile")
    }

    /// The file the application writes down where the reader left off in each document
    /// into, under the state directory a launch over this store is given (issue #51).
    ///
    /// Not a preference — it is what the application learned rather than what the
    /// reader chose — but it lives with them for the same reason: a test that launches
    /// twice over one store is the reader coming back to their own machine. Named here
    /// so that a test can damage it or take it away and assert what a reader whose
    /// store is broken gets.
    pub fn reading_positions(&self) -> PathBuf {
        self.scratch.path().join("state/axiomd/reading-positions")
    }

    /// The folder a launch of the binary over this store keeps the reader's personal
    /// spelling dictionary in: enchant's `$XDG_CONFIG_HOME/enchant`, which for a launch
    /// here is this store and never the developer's own configuration (issue #59).
    ///
    /// Not a preference either, and here for the same reason as the reading positions:
    /// a word added to it is exactly the kind of thing that has to still be there when
    /// the reader comes back.
    pub fn personal_dictionary(&self) -> PathBuf {
        self.scratch.path().join("enchant")
    }

    /// The same for the installed flatpak over this store: enchant's
    /// `$XDG_CONFIG_HOME/enchant` inside the sandbox, which flatpak makes the
    /// application's own `~/.var/app/<id>/config` under the home this store's world
    /// gives it — the sandbox's to write, and nothing on the host (issue #59).
    pub fn personal_dictionary_in_the_sandbox(&self) -> PathBuf {
        self.the_readers_home()
            .join(format!(".var/app/{APP_ID}/config/enchant"))
    }
}

/// The developer's own desktop, stood in for — so that a test can prove nothing a
/// launch does ever reaches it (issue #44).
///
/// It is what the owner had open when they found their session full of test copies: a
/// session bus with an axiomd already registered on it, and the compositor that axiomd
/// draws on. While one of these exists, every launch made on this thread happens in
/// *this* session rather than in the machine's — so a copy that fails to contain itself
/// forwards its document to this axiomd and draws its window on this compositor, where
/// the test can see it, instead of on the desktop of whoever is running the gate.
///
/// ```no_run
/// # use std::path::Path;
/// let desktop = axiomd_e2e::Desktop::with_axiomd_open(Path::new("reading.md"));
/// let probe = axiomd_e2e::launch(Path::new("probe.md"));
///
/// assert_eq!(desktop.axiomd().window_count(), 1, "the probe opened in the reader's copy");
/// # let _ = probe;
/// ```
pub struct Desktop {
    /// Cleared first, so nothing started while this is being taken down inherits a
    /// session that is going away.
    _session: containment::AmbientSession,
    axiomd: App,
    /// Outlives the axiomd registered on it.
    _bus: Session,
    _scratch: Scratch,
}

impl Desktop {
    /// A desktop with `document` open in axiomd, as the developer's own has.
    pub fn with_axiomd_open(document: &Path) -> Desktop {
        let scratch = Scratch::new("desktop");
        let bus = Session::start(scratch.path(), scratch.path(), None);
        let axiomd = App::start_under(
            Under::BesideThisTest,
            Some(document),
            None,
            None,
            Some(&bus),
        );
        axiomd.wait_for_a_rendered_document();

        // What a launch inherits from the session it is started in — the three values a
        // copy of axiomd would find its way home by.
        let session = containment::stand_in_for_the_session(vec![
            (
                "DBUS_SESSION_BUS_ADDRESS".to_owned(),
                PathBuf::from(bus.address()),
            ),
            (
                "XDG_RUNTIME_DIR".to_owned(),
                axiomd._display.runtime_dir().to_path_buf(),
            ),
            (
                "WAYLAND_DISPLAY".to_owned(),
                PathBuf::from(axiomd._display.socket_name()),
            ),
        ]);

        Desktop {
            _session: session,
            axiomd,
            _bus: bus,
            _scratch: scratch,
        }
    }

    /// The copy of axiomd this desktop already had open — the one a test copy must never
    /// hand anything to.
    pub fn axiomd(&self) -> &App {
        &self.axiomd
    }
}

/// Starts axiomd showing `document`, the way opening a file from the desktop does.
///
/// Returns once the document is on screen, so a test never has to wait for it.
pub fn launch(document: &Path) -> App {
    let app = App::start(Some(document), None, None);
    app.wait_for_a_rendered_document();
    app
}

/// The same, for an application launched with `--engine <engine>` — the testing flag
/// that reads documents with an engine other than the reader's preference, without
/// writing anything to their settings (issue #17).
pub fn launch_with_engine(document: &Path, engine: &str) -> App {
    let app = App::start(Some(document), None, Some(engine));
    app.wait_for_a_rendered_document();
    app
}

/// The same, for an application whose preferences are `preferences` — a store that
/// outlives it, so a second launch over the same one is the reader coming back.
pub fn launch_with(document: &Path, preferences: &Preferences) -> App {
    let app = App::start(Some(document), Some(preferences), None);
    app.wait_for_a_rendered_document();
    app
}

/// Starts the axiomd **installed as a flatpak on this machine** showing `document`,
/// and drives it exactly as every other launch here is driven (issue #14).
///
/// This is how a packaged axiomd is asserted about rather than assumed about: the
/// application runs in its own sandbox, with the runtime, the libraries and the
/// installed data files of the package — so what the rendered document proves is that
/// the *package* renders, not that this machine's development build does.
/// `docs/TESTING.md` category 3 asks for exactly this in place of somebody installing
/// the flatpak and looking at it.
///
/// Nothing about the sandbox is relaxed except the two ways in a probe has to have:
///
/// * the launch's own directories — the control socket, the pinned settings, the log —
///   and the folder the document is in are handed to the sandbox as `--filesystem`,
///   because a test that cannot reach the application cannot assert anything about it.
///   These are arguments to *this launch*, not permissions of the package: what the
///   package itself is allowed is pinned in `build-aux/flatpak/permissions.pinned` and
///   asserted from the installed application by `packaging.rs`.
/// * the session bus is taken away, for the same reason it is on the host: a
///   single-instance application with a bus to reach would hand its document to a
///   copy the developer already had open.
///
/// Panics with what to run if no flatpak is installed.
pub fn launch_installed_flatpak(document: &Path) -> App {
    let app = App::start_under(Under::InstalledFlatpak, Some(document), None, None, None);
    app.wait_for_a_rendered_document();
    app
}

/// The same, over a store the probe controls — so that two launches of the *package*
/// share the settings and the state directory a reader's own two launches share.
///
/// The store's directory is handed to the sandbox alongside this launch's own, for the
/// same reason and on the same terms: it is an argument to this launch, not a
/// permission of the package (see [`launch_installed_flatpak`]).
pub fn launch_installed_flatpak_with(document: &Path, preferences: &Preferences) -> App {
    let app = App::start_under(
        Under::InstalledFlatpak,
        Some(document),
        Some(preferences),
        None,
        None,
    );
    app.wait_for_a_rendered_document();
    app
}

/// The same, launched the way the desktop launches it: through the **document
/// portal** (issue #22).
///
/// The difference from [`launch_installed_flatpak`] is the whole point of it. That one
/// hands the sandbox the folder the document is in, so the application opens an
/// ordinary path in a directory it can read. This one hands the sandbox nothing:
/// `--file-forwarding` is the flag the exported desktop entry carries, so flatpak
/// exports the document to the portal itself and the application is launched with the
/// fuse path the portal answers with — a name under `/run/user/<uid>/doc/<id>`, in a
/// directory holding that one file and nothing else, on a filesystem that is not the
/// reader's.
///
/// That is the route a double-click in Files takes into a packaged axiomd. Whatever the
/// sandbox can reach beyond that one file is the package's own pinned permission and
/// nothing this launch arranged — which is what lets a probe assert that the pictures
/// beside the document arrive (issue #23) and mean it.
pub fn launch_installed_flatpak_from_the_desktop(document: &Path) -> App {
    let app = App::start_under(Under::PortalFlatpak, Some(document), None, None, None);
    app.wait_for_a_rendered_document();
    app
}

/// Starts the installed flatpak the way a reader in a terminal starts it: `flatpak run
/// io.github.etf.axiomd <named>`, typed in `folder`.
///
/// The difference from [`launch_installed_flatpak`] is what is *not* arranged. That one
/// hands the sandbox the folder the document is in; this one hands it nothing at all, so
/// the only reason the package can read the document is `--filesystem=host:ro` (issue
/// #23) — and `named` is passed through exactly as typed, so a relative name is resolved
/// against the working directory the reader was in when they typed it and a name with
/// spaces in it is one argument or the launch fails.
///
/// `folder` therefore has to be somewhere `host` carries: the reader's own files, not
/// the machine's `/tmp`, which a sandbox has its own of.
pub fn launch_installed_flatpak_from_a_terminal(folder: &Path, named: &str) -> App {
    let app = App::start_under(
        Under::FlatpakFromATerminal {
            folder: folder.to_path_buf(),
            named: named.to_owned(),
        },
        None,
        None,
        None,
        None,
    );
    app.wait_for_a_rendered_document();
    app
}

/// Starts the axiomd **installed into `prefix`** by `scripts/install.sh` showing
/// `document` — the copy a reader who ran `install.sh --user` has, run from where it
/// was installed (issue #25).
///
/// The prefix's `share` leads `XDG_DATA_DIRS`, which is what a per-user install relies
/// on for everything the desktop reads about an application: its compiled settings
/// schema, its icons, its desktop entry. So what a rendered document proves here is
/// that the *installed prefix* is a complete axiomd — not that the build tree beside
/// this test is.
///
/// Panics with what to build if there is no binary in the prefix.
pub fn launch_installed(prefix: &Path, document: &Path) -> App {
    let app = App::start_under(
        Under::Installed(prefix.to_path_buf()),
        Some(document),
        None,
        None,
        None,
    );
    app.wait_for_a_rendered_document();
    app
}

/// Starts axiomd with nothing open — a bare launch, which is a new untitled document
/// in edit mode (`ux_decisions.md`).
///
/// Returns once its window exists.
pub fn launch_without_document() -> App {
    let app = App::start(None, None, None);
    app.wait_until_windows(1);
    app
}

/// The same, over a settings store the test controls.
pub fn launch_without_document_with(preferences: &Preferences) -> App {
    let app = App::start(None, Some(preferences), None);
    app.wait_until_windows(1);
    app
}

/// A running axiomd, and everything it needs to run: its display, its private
/// directories, and the channel commands travel over.
///
/// Dropping it shuts all of that down. [`App::close`] does the same thing and reports
/// what — if anything — survived.
pub struct App {
    control: std::cell::RefCell<Control>,
    /// The application's process, watched for an ending nobody asked for (issue #45).
    /// Shared rather than owned outright because every wait a test does asks it whether
    /// there is still an application to wait for.
    axiomd: std::cell::RefCell<Watch>,
    socket: PathBuf,
    /// The session bus a sandboxed launch was given, kept alive for as long as the
    /// launch is — never read, and never dropped before the launch that registered on
    /// it. `None` for a launch given no bus at all, which is every native one.
    #[expect(dead_code, reason = "ownership: the launch's bus outlives the launch")]
    bus: Option<Session>,
    /// The moment the process was started — before `execve`, before the loader, and
    /// for a packaged launch before anything of the sandbox exists. What
    /// [`App::launched_in`] is measured from.
    spawned: Instant,
    /// How long it was from there to this launch's first document on screen, stamped
    /// the moment that happened rather than read later.
    served: std::cell::Cell<Option<Duration>>,
    /// Where this launch's desktop keeps what applications tell it — the launch's own
    /// data directory, which for a sandboxed launch is the one flatpak made rather than
    /// the one that was pinned. Held here so that a test asking what the desktop was
    /// told does not have to know which kind of launch it is holding.
    data: PathBuf,
    // Ordering matters: the application and the compositor are killed before the
    // directories they were living in are removed.
    _display: Display,
    scratch: Scratch,
}

impl App {
    fn start(
        document: Option<&Path>,
        preferences: Option<&Preferences>,
        engine: Option<&str>,
    ) -> App {
        App::start_under(Under::BesideThisTest, document, preferences, engine, None)
    }

    /// Starts one launch of `under`, in a world built for it alone.
    ///
    /// `on` is the session bus this launch may register on, for the one caller that
    /// wants a launch *on* a session rather than sealed away from every session: the
    /// [`Desktop`] standing in for the developer's own. Every other launch is given
    /// none — which is what makes it impossible for a test copy to find, or be found by,
    /// the copy the developer has open (issue #44).
    fn start_under(
        under: Under,
        document: Option<&Path>,
        preferences: Option<&Preferences>,
        engine: Option<&str>,
        on: Option<&Session>,
    ) -> App {
        let scratch = Scratch::new("app");
        let display = Display::start(scratch.path());
        let environment = Environment::pin(
            scratch.path(),
            preferences.map(|preferences| preferences.scratch.path()),
            preferences.is_some_and(|preferences| preferences.animations),
        );
        let mut control = Control::listen(scratch.path());
        let socket = control.socket().to_path_buf();
        let log = scratch.path().join("axiomd.log");

        let control_variable = [("AXIOMD_TEST_CONTROL".to_owned(), socket.clone())];
        // Every way of driving the package, and the one thing they have in common: the
        // application runs in its own sandbox rather than in the developer's filesystem.
        let sandboxed = matches!(
            under,
            Under::InstalledFlatpak | Under::PortalFlatpak | Under::FlatpakFromATerminal { .. }
        );
        // A sandbox cannot be left without a bus — flatpak proxies whatever session bus
        // is there and overrides the pin that would have taken it away — so it is given
        // one of its own instead. See `containment`.
        let bus = sandboxed.then(|| {
            Session::start(
                scratch.path(),
                display.runtime_dir(),
                preferences
                    .filter(|preferences| preferences.settings_portal)
                    .map(|preferences| containment::DesktopStyle {
                        settings: preferences.scratch.path(),
                        display: display.socket_name(),
                    }),
            )
        });
        // What this launch may register on: the bus it was handed, or the one built for
        // its sandbox, and otherwise nothing at all.
        let on_a_bus = on.or(bus.as_ref());
        // Where this launch keeps what it tells the desktop. A sandbox's is not the
        // pinned `XDG_DATA_HOME` — flatpak makes the application's directories itself,
        // under the home it is looking at, and that home is this launch's own
        // (`containment::sandboxed`).
        let sandbox_home = display::sandbox_home(
            scratch.path(),
            preferences.map(|preferences| preferences.scratch.path()),
        );
        let data = match sandboxed {
            true => containment::sandbox_data_home(&sandbox_home),
            false => display::data_home(scratch.path()),
        };
        // What this launch will have to be able to say about itself the moment it
        // connects, read before the pieces of it are moved into the launch itself.
        let expected = containment::Expected {
            display_id: containment::which_socket(&display.socket_path()),
            display: display.socket_path(),
            bus: on_a_bus.map(Session::daemon),
            data: data.clone(),
            alone: sandboxed,
        };
        let mut command = match under {
            Under::BesideThisTest => {
                let mut command = containment::command(binary());
                environment.apply(
                    &mut command,
                    display
                        .wayland()
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value))
                        .chain(control_variable)
                        .chain(on_a_session_bus(on_a_bus)),
                );
                command
            }
            Under::Installed(ref prefix) => {
                let mut command = containment::command(installed_binary(prefix));
                environment.apply(
                    &mut command,
                    display
                        .wayland()
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value))
                        .chain(control_variable)
                        // What a per-user install is: a prefix the desktop reads
                        // alongside the system's, and ahead of it. The system's stays
                        // on the list because a login session has it — an application
                        // started from an installed prefix still draws its window with
                        // the desktop's own icon theme.
                        .chain([(
                            "XDG_DATA_DIRS".to_owned(),
                            PathBuf::from(format!(
                                "{}:/usr/local/share:/usr/share",
                                prefix.join("share").display(),
                            )),
                        )])
                        .chain(on_a_session_bus(on_a_bus)),
                );
                command
            }
            Under::InstalledFlatpak | Under::PortalFlatpak | Under::FlatpakFromATerminal { .. } => {
                // The launch's own runtime directory, inside the sandbox as well as
                // outside it — which `Display::wayland` is, and which is also where this
                // launch's document portal mounts. `axiomd-doc` reads
                // `$XDG_RUNTIME_DIR/doc` to know a portal path when it is handed one
                // (issue #24), so the sandbox has to be looking at the same directory as
                // the portal serving it.
                let sandbox = environment.sandbox_arguments(
                    display
                        .wayland()
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value))
                        .chain(control_variable),
                );
                let through_the_portal = matches!(under, Under::PortalFlatpak);
                // Through the portal the document's folder is deliberately *not* shown
                // to the sandbox: the portal is what the application reaches it by.
                let visible = [
                    Some(scratch.path()),
                    // The store a probe launches twice over, when it was given one: the
                    // settings and the state directory the second launch has to find
                    // where the first left them (issue #51).
                    preferences.map(|preferences| preferences.scratch.path()),
                    document.filter(|_| !through_the_portal),
                ];
                let mut command = sandboxed_command(
                    bus.as_ref()
                        .expect("a sandboxed launch has a bus of its own"),
                    display.runtime_dir(),
                    display.socket_name(),
                    &sandbox_home,
                    sandbox,
                    visible.into_iter().flatten(),
                    through_the_portal,
                );
                // A launch from a terminal starts where the reader was standing, and
                // nowhere else is granted: `flatpak run` carries its own working
                // directory into the sandbox (probed on flatpak 1.16.6, 2026-09-07), so
                // a relative name means what the reader meant by it.
                if let Under::FlatpakFromATerminal { folder, .. } = &under {
                    command.current_dir(folder);
                }
                command
            }
        };
        if let Some(engine) = engine {
            command.arg(format!("--engine={engine}"));
        }
        if let Under::FlatpakFromATerminal { named, .. } = &under {
            command.arg(named);
        }
        if let Some(document) = document {
            // `@@ … @@` is how a `--file-forwarding` launch says "these arguments are
            // documents": flatpak exports each to the portal and the application is
            // started with the fuse path, exactly as the exported desktop entry does.
            if matches!(under, Under::PortalFlatpak) {
                command.arg("@@").arg(document).arg("@@");
            } else {
                command.arg(document);
            }
        }
        let spawned = Instant::now();
        let mut axiomd = Watch::over(
            command
                .stdin(Stdio::null())
                .stdout(append_to(&log))
                .stderr(append_to(&log))
                .spawn()
                .unwrap_or_else(|error| panic!("start {under}: {error}")),
        );

        let diagnostics = {
            let log = log.clone();
            let compositor = display.diary();
            move || {
                format!(
                    "  axiomd said:\n{}\n  the compositor said:\n{compositor}",
                    std::fs::read_to_string(&log).unwrap_or_default(),
                )
            }
        };
        control.accept(&mut axiomd, diagnostics);

        let app = App {
            control: std::cell::RefCell::new(control),
            axiomd: std::cell::RefCell::new(axiomd),
            socket,
            bus,
            spawned,
            served: std::cell::Cell::new(None),
            data,
            _display: display,
            scratch,
        };

        // Before a test is handed a launch: this copy is where this harness put it, and
        // nowhere the developer can see it (issue #44). A launch that got out is shut
        // down here rather than driven — `app` is dropped by the panic, which takes its
        // process group with it.
        if let Err(complaint) = containment::confirm(&app.whereabouts_said(), &expected) {
            panic!(
                "{under} escaped the world this test built for it:\n  {complaint}\n  \
                 Nothing a test starts may be visible in the developer's own session.",
            );
        }
        app
    }

    /// Where this launch is running: the compositor it draws on, every other compositor
    /// it could have drawn on, the session bus it registered with, and the session unit
    /// it runs under (issue #44).
    ///
    /// Every launch is held to this at the moment it connects, so a test rarely needs to
    /// ask — it is public for the containment suite, which asserts what each way of
    /// launching amounts to.
    pub fn whereabouts(&self) -> Whereabouts {
        Whereabouts::read(&self.whereabouts_said())
    }

    fn whereabouts_said(&self) -> String {
        self.command("whereabouts", "")
    }

    /// Shows `document`, as choosing it in the file chooser would.
    ///
    /// Returns once the window has finished with it — showing the document, or
    /// showing the status page that says why it cannot.
    pub fn open(&self, document: &Path) {
        self.command("open", &document.display().to_string());
        self.wait_for_a_finished_page();
    }

    /// Opens `document` in a window of its own and stops the moment the reader is
    /// looking at the pane it will appear in, with not one pixel of it drawn.
    ///
    /// A stopped clock rather than a race: the document's own bytes are held at the
    /// origin that serves them, so the window really has switched to its document
    /// surface and WebKit really has been sent to the document's URI — and nothing has
    /// answered. This is the moment a black frame was visible in (issue #40), and the
    /// only way to photograph it. [`App::let_the_document_arrive`] starts the clock.
    pub fn open_to_the_empty_pane(&self, document: &Path) {
        self.command("hold-pages", "on");
        self.command("open", &document.display().to_string());
        self.settle("the window to show its document surface", || {
            Ok(self.try_command("window", "showing")? == "document")
        });
    }

    /// Answers every page held back by [`App::open_to_the_empty_pane`], and returns
    /// once the document the reader was waiting for is on screen.
    pub fn let_the_document_arrive(&self) {
        self.answer_the_held_pages();
        // Styled, not merely present. The article and the stylesheet are two answers
        // from the origin that serves them, and holding the pages back and letting them
        // all go at once is exactly the arrangement in which the second can land after
        // the first: a wait that ended at `.markdown` returned while the page was still
        // unpainted, and a test reading a colour there read `rgba(0, 0, 0, 0)` roughly
        // one run in six. The colour itself is still the test's to assert — this only
        // waits for there to be one.
        self.wait_until(
            "document.querySelector('.markdown') !== null && \
             getComputedStyle(document.body).backgroundColor !== 'rgba(0, 0, 0, 0)'",
        );
    }

    /// The same, and returns at once rather than waiting for the document.
    ///
    /// What a test watching the pane frame by frame needs: the waiting above asks the
    /// page a question, and the frames worth photographing are the ones before there is
    /// a page to ask (issue #41).
    pub fn answer_the_held_pages(&self) {
        self.command("hold-pages", "off");
    }

    /// Shows `document` in the addressed window, as choosing it in the file chooser
    /// the window opened does — replacing whatever that window held.
    ///
    /// Returns once the window has finished with it.
    pub fn open_here(&self, document: &Path) {
        let finished = self.render_count();
        self.command("open-here", &document.display().to_string());
        self.wait_for_a_page_after(finished);
    }

    /// The folder the chooser `Ctrl+O` opens starts in, or an empty string when it
    /// starts nowhere in particular and the chooser's own default stands.
    ///
    /// Read off the dialog the `app.open` action builds, for the window the reader is
    /// in. A native file chooser is drawn by the desktop rather than in the window, so
    /// its own list of files is the one thing this harness cannot look at
    /// (`docs/TESTING.md`); how it is opened is asserted here instead.
    pub fn where_the_open_chooser_starts(&self) -> String {
        self.command("opening", "")
    }

    /// Directs later commands at the window at `index`, counting from the first one
    /// opened. Without this every command addresses the newest window.
    pub fn select_window(&self, index: usize) {
        self.command("select", &index.to_string());
    }

    /// Activates a GTK action by name, exactly as its menu item or accelerator does —
    /// `app.new`, `app.close-window`, `win.…`.
    pub fn activate(&self, action: &str) {
        self.command("activate", action);
    }

    /// Evaluates JavaScript against the rendered document and returns the result as
    /// the string JavaScript would make of it.
    ///
    /// This is the assertion primitive: everything the user reads is in that DOM.
    pub fn dom(&self, javascript: &str) -> String {
        self.command("eval", javascript)
    }

    /// The text of the first element matching `selector`, with a failure that names
    /// the selector when nothing matches.
    pub fn dom_text(&self, selector: &str) -> String {
        let script = format!(
            "(() => {{ const found = document.querySelector({selector:?}); \
             return found === null ? {} : found.textContent; }})()",
            format_args!("{:?}", format!("<no element matches {selector}>"))
        );
        let text = self.dom(&script);
        assert!(
            !text.starts_with("<no element matches "),
            "{text} in the rendered document",
        );
        text
    }

    /// Clicks the first element matching `selector`, as the reader would.
    ///
    /// A real activation of a real element: it goes through the document's own
    /// default action, so a link click reaches the app's navigation policy exactly as
    /// a pointer press does.
    pub fn click(&self, selector: &str) {
        let script = format!(
            "(() => {{ const found = document.querySelector({selector:?}); \
             if (found === null) {{ return 'missing'; }} found.click(); return 'clicked'; }})()"
        );
        assert_eq!(
            self.dom(&script),
            "clicked",
            "nothing matching {selector} to click in the rendered document",
        );
    }

    /// Everything axiomd has handed to this launch's desktop — the addresses it sent
    /// to the browser, and the files it sent to their default handler — in order.
    ///
    /// Read from the far side: the desktop's default handler for this launch is a
    /// recorder of the test's own (see `display.rs`), so this is what a browser would
    /// have been started with rather than what axiomd meant to start one with. Where
    /// it goes after that is the platform's contract (`docs/TESTING.md`, category 2).
    pub fn handed_over(&self) -> Vec<String> {
        std::fs::read_to_string(display::handed_over_log(self.scratch.path()))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The documents folder of the desktop this launch runs on — which is where its
    /// print dialog offers to write a file, and so where a test that presses Print
    /// in that dialog finds what came out.
    ///
    /// It is inside the launch's own scratch and goes away with it, so a printing
    /// test never writes into the developer's home (see `display.rs`).
    pub fn documents_dir(&self) -> PathBuf {
        display::documents_dir(self.scratch.path())
    }

    /// The recently used documents of the desktop this launch runs on — what its
    /// Files → Recent and its file chooser's Recent view are built from (issue #52).
    ///
    /// The desktop is this launch's own, inside the world the harness built for it:
    /// what a test reads here is what axiomd told *that* desktop, and the developer's
    /// real recent list is somewhere no launch can reach (issue #44, and `whereabouts`
    /// proves it of every launch).
    ///
    /// A snapshot rather than a wait, for the assertion that something is *not* there.
    /// Use [`App::wait_until_recent`] for the one that something is.
    pub fn recent_documents(&self) -> Vec<RecentDocument> {
        recent::documents(&self.data)
    }

    /// Waits until `document` is in that list, and answers its entry.
    ///
    /// The desktop is told about a document on the main loop and writes its list when
    /// it gets round to it, so this is a condition with a deadline like every other
    /// wait here — never a read the moment after an open.
    pub fn wait_until_recent(&self, document: &Path) -> RecentDocument {
        self.settle(
            &format!(
                "{} to reach the desktop's recent documents",
                document.display()
            ),
            || {
                Ok(self
                    .recent_documents()
                    .iter()
                    .any(|entry| entry.document == document))
            },
        );
        self.recent_documents()
            .into_iter()
            .find(|entry| entry.document == document)
            .expect("the entry this call just waited for")
    }

    /// Waits until `javascript` evaluates to something truthy in the document.
    ///
    /// The way to wait for anything the DOM shows, and the reason no test here
    /// sleeps.
    pub fn wait_until(&self, javascript: &str) {
        let script = format!("Boolean({javascript})");
        self.settle(&format!("the document to satisfy {javascript}"), || {
            Ok(self.try_command("eval", &script)? == "true")
        });
    }

    /// How many document windows are open.
    pub fn window_count(&self) -> usize {
        self.property("count").parse().expect("a window count")
    }

    /// How long this launch took to have a document for the reader: from the
    /// application building itself to the first document's own bytes leaving the
    /// `axiomd://` handler.
    ///
    /// The cold-start budget is this number (issue #9). It is asked of the application
    /// rather than timed from out here because only the application knows when it
    /// began: everything a test can see from outside includes starting a compositor
    /// and connecting a socket, neither of which a reader waits for. What it leaves
    /// out is `execve` and the dynamic loader, which is the part of a launch axiomd's
    /// own code has no say in.
    ///
    /// Waits for the answer, because a launch is only asked this once it has a
    /// document and the page it renders reaches the handler on the main loop.
    pub fn startup(&self) -> Duration {
        self.settle("this launch to have served a document", || {
            Ok(!self.try_command("window", "startup")?.is_empty())
        });
        Duration::from_micros(self.property("startup").parse().expect("microseconds"))
    }

    /// How long this launch took as the reader waits through it: from the process
    /// being started to the document being on screen.
    ///
    /// The difference from [`App::startup`] is everything the application's own clock
    /// cannot see, because it is not running yet — `execve`, the dynamic loader, and,
    /// for a packaged launch, the whole of building the sandbox around it. For the
    /// native build that is the small part of a launch axiomd has no say in; for the
    /// flatpak it is the part the parity table exists to measure (issue #36), so the
    /// two forms are compared on this number rather than on the one the application
    /// reports about itself.
    ///
    /// Stamped when the document appeared, so it is that moment however long ago it
    /// was. Panics for a launch that never had a document to show.
    pub fn launched_in(&self) -> Duration {
        self.served.get().expect(
            "this launch has not shown a document, so there is no launch to have timed. \
             Only the launches that wait for one — launch(), and the packaged launches \
             beside it — can be asked this.",
        )
    }

    /// What this launch is using now: every process it is made of, and their memory
    /// together.
    ///
    /// The memory budgets are read from here, and so is the wait a test does after
    /// closing windows — a web process going away is not instant, and memory read
    /// before it has gone is memory that was about to be freed.
    pub fn footprint(&self) -> Footprint {
        process::footprint(&self.socket)
    }

    /// Waits until `condition` holds, failing with `what` if it never does.
    ///
    /// For the things a test can see from outside the application — a server having
    /// been asked for something — rather than in its DOM. Like every wait here it is
    /// a condition with a deadline, never a sleep.
    pub fn wait_for(&self, what: &str, condition: impl Fn() -> bool) {
        self.settle(what, || Ok(condition()));
    }

    /// Waits until `wanted` things have reached this launch's desktop.
    pub fn wait_for_handed_over(&self, wanted: usize) {
        self.settle(&format!("{wanted} things handed to the desktop"), || {
            Ok(self.handed_over().len() == wanted)
        });
    }

    /// Waits until exactly `wanted` windows are open.
    pub fn wait_until_windows(&self, wanted: usize) {
        self.settle(&format!("{wanted} windows"), || {
            Ok(self.try_command("window", "count")? == wanted.to_string())
        });
    }

    /// The addressed window's title — what the user reads in the header bar and in
    /// the window list.
    pub fn window_title(&self) -> String {
        self.property("title")
    }

    /// How many loads the addressed window's view has committed.
    ///
    /// A re-render that moves this number is a full-page reload: the flash and the
    /// lost scroll position axiomd exists to avoid.
    pub fn navigation_count(&self) -> u32 {
        self.property("navigations").parse().expect("a load count")
    }

    /// How many pages the addressed window has finished — rendered documents and the
    /// status pages that explain why there is none alike.
    ///
    /// What a debounce is measured with: a burst of saves that produced one more page
    /// than the launch did is a burst that was coalesced.
    pub fn render_count(&self) -> u32 {
        self.property("renders").parse().expect("a page count")
    }

    /// How many print jobs the addressed window has sent — how many copies of the
    /// document have gone to a printer.
    ///
    /// The count the reader takes off the output tray. This launch's only printer
    /// writes a file (`display.rs`), and a file written twice is indistinguishable from
    /// one written once, so the copies are counted where they leave the window.
    pub fn print_count(&self) -> u32 {
        self.property("prints").parse().expect("a job count")
    }

    /// Whether the addressed window is showing a document or the status page that
    /// explains why it is not.
    pub fn showing_document(&self) -> bool {
        self.property("showing") == "document"
    }

    /// What the pane a document is shown in is presenting: `"document"` once the page
    /// in it has said it has been drawn, and `"placeholder"` — the page-coloured
    /// surface a document arrives on — until then (issue #41).
    ///
    /// The structural invariant a test asserts instead of trying to photograph a frame
    /// that only exists on an accelerated compositor: the webview is never the thing on
    /// screen before it has a frame of the document to show. It holds on any compositor,
    /// so the software harness can assert it honestly.
    pub fn pane_showing(&self) -> String {
        self.property("pane")
    }

    /// Waits until that pane is presenting `wanted`.
    pub fn wait_until_pane_shows(&self, wanted: &str) {
        self.settle(&format!("the pane to be showing the {wanted}"), || {
            Ok(self.try_command("window", "pane")? == wanted)
        });
    }

    /// The title of the dialog the addressed window is showing, or an empty string
    /// when it is showing none.
    ///
    /// Both halves matter: that `Ctrl+comma` puts the preferences dialog up, and that
    /// opening and reading a document puts nothing up at all (`ux_decisions.md`).
    pub fn visible_dialog(&self) -> String {
        self.property("dialog")
    }

    /// What the preferences row titled `row` says — `true`/`false` for a switch, the
    /// number for a number, the label showing for a choice.
    pub fn preference(&self, row: &str) -> String {
        self.command("preference", row)
    }

    /// Everything the open preferences dialog says to the reader, headings and rows
    /// alike, in the order they read them.
    pub fn preferences(&self) -> Vec<Said> {
        self.command("preferences", "")
            .lines()
            .filter_map(|line| {
                let mut said = line.split('\t');
                let kind = said.next()?;
                Some(Said {
                    heading: kind == "group",
                    title: said.next().unwrap_or_default().to_owned(),
                    subtitle: said.next().unwrap_or_default().to_owned(),
                    options: said
                        .next()
                        .filter(|options| !options.is_empty())
                        .map(|options| options.split('|').map(str::to_owned).collect())
                        .unwrap_or_default(),
                })
            })
            .collect()
    }

    /// Turns the preferences row titled `row` to `value`, as the reader turns it.
    ///
    /// The dialog has to be open, exactly as it does for them. What follows the turn
    /// — the row's binding, the setting, the document restyling — is the
    /// application's own doing and nothing the harness reaches into.
    pub fn set_preference(&self, row: &str, value: &str) {
        self.command("set-preference", &format!("{row}={value}"));
    }

    /// Types `text` where the caret is, exactly as pressing the keys does. The window
    /// has to be in edit mode, exactly as it does for the reader.
    pub fn type_text(&self, text: &str) {
        self.command("type", text);
    }

    /// Which way the addressed window is showing its document: `read` or `edit`.
    pub fn mode(&self) -> String {
        self.property("mode")
    }

    /// The header bar's switch between reading and editing, as the reader and a screen
    /// reader meet it: what it draws, what hovering it says, what it announces, and
    /// whether it reads as pressed.
    pub fn mode_switch(&self) -> ModeSwitch {
        let shown = self.property("mode-switch");
        let field = |name: &str| {
            shown
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name} ")))
                .unwrap_or_else(|| panic!("no {name} in the mode switch: {shown:?}"))
                .to_owned()
        };
        ModeSwitch {
            icon: field("icon"),
            tooltip: field("tooltip"),
            announced: field("announces"),
            pressed: field("pressed") == "true",
        }
    }

    /// Waits until the addressed window is in `wanted` mode.
    ///
    /// Switching from reading to editing asks the page where the reader is before it
    /// moves the caret, so it finishes a turn of the loop after the key press.
    pub fn wait_until_mode(&self, wanted: &str) {
        self.settle(&format!("the window to be in {wanted} mode"), || {
            Ok(self.try_command("window", "mode")? == wanted)
        });
    }

    /// Which markdown engine the addressed window's main menu shows it reading with —
    /// the reader's preference, or the engine this window was switched to.
    pub fn engine(&self) -> String {
        self.property("engine")
    }

    /// Waits until the addressed window is reading with `wanted`.
    pub fn wait_until_engine(&self, wanted: &str) {
        self.settle(&format!("the window to read with {wanted}"), || {
            Ok(self.try_command("window", "engine")? == wanted)
        });
    }

    /// Whether the addressed window holds work that is not on disk — what the bullet
    /// in its title says, and what closing it would ask about.
    pub fn is_modified(&self) -> bool {
        self.property("modified") == "true"
    }

    /// Waits until the addressed window's document is clean — what an automatic save
    /// leaves behind.
    pub fn wait_until_saved(&self) {
        self.settle("the document to have nothing unsaved in it", || {
            Ok(self.try_command("window", "modified")? == "false")
        });
    }

    /// Puts the caret on `line` in the addressed window's editor, as clicking into
    /// that line does.
    pub fn place_caret(&self, line: u32) {
        self.command("caret", &line.to_string());
    }

    /// Waits until the addressed window's editor holds exactly `wanted`.
    pub fn wait_until_source(&self, wanted: &str) {
        self.settle(&format!("the editor to hold {wanted:?}"), || {
            Ok(self.try_command("window", "source")? == wanted)
        });
    }

    /// The source line the caret is on in the addressed window's editor.
    pub fn caret_line(&self) -> u32 {
        self.property("caret").parse().expect("a source line")
    }

    /// What the reader has in front of them in edit mode.
    pub fn source(&self) -> String {
        self.property("source")
    }

    /// How the editor draws the first occurrence of `text` in the source, in the words
    /// a reader would use for it — `colour=#1c71d8 weight=bold`, and an empty string
    /// when they see it in the editor's ordinary ink.
    ///
    /// The editing half of reading a rendered block's computed style out of the page.
    pub fn source_style(&self, text: &str) -> String {
        self.property(&format!("drawn {text}"))
    }

    /// Answers the Save As chooser with `file`, as the reader picking it does.
    ///
    /// The chooser itself is a native dialog outside the window's widget tree; this is
    /// its far side, and everything after the choice is the application's own doing.
    pub fn save_as(&self, file: &Path) {
        self.command("save-as", &file.display().to_string());
    }

    /// Answers the export chooser with `file`, as the reader picking it does.
    ///
    /// The format is the name: a `.html` file is a standalone page, anything else is
    /// a PDF. Like the Save As chooser this is the far side of a native dialog, and
    /// everything after the choice is the application's own doing — including the
    /// waiting, so a test must wait for the window to say it is done.
    pub fn export_to(&self, file: &Path) {
        self.command("export-to", &file.display().to_string());
    }

    /// Chooses the printer called `printer` in the addressed window's print dialog, as
    /// picking it out of that dialog's list does.
    ///
    /// The one thing a printing test cannot do for itself: GTK draws the printer list
    /// inside the print dialog, and a headless compositor has no pointer to click a row
    /// of it with. Everything after the choice — the dialog opening on that printer,
    /// the reader pressing Print in it, the job that goes out — is the application's
    /// own doing. This launch has exactly one printer, the file backend's
    /// (`display.rs`), so `Print to File` is the whole of what may be chosen.
    pub fn choose_printer(&self, printer: &str) {
        self.command("printer", printer);
    }

    /// Presses the button labelled `label`, wherever the addressed window is showing
    /// it: beside the document, or in a dialog the reader asked for — one inside the
    /// window, or one standing in front of it.
    pub fn press(&self, label: &str) {
        self.command("press", label);
    }

    /// Waits until the addressed window is showing a dialog that says `wanted`.
    ///
    /// What a dialog is called is what the reader reads at the top of it — for an
    /// alert that is its heading, which libadwaita makes the dialog's title.
    pub fn wait_for_dialog_saying(&self, wanted: &str) {
        self.settle(&format!("a dialog saying {wanted:?}"), || {
            Ok(self.try_command("window", "dialog")?.contains(wanted))
        });
    }

    /// The main menu of the addressed window: what it offers, and whether it is open.
    pub fn menu(&self) -> Menu {
        let shown = self.property("menu");
        Menu {
            open: shown.lines().any(|line| line == "open true"),
            items: items_of(&shown),
            zoom: line_of(&shown, "zoom"),
        }
    }

    /// The addressed window's source-view context menu: whether it is open, and the
    /// rows in it the reader can press.
    pub fn context_menu(&self) -> ContextMenu {
        let shown = self.property("context-menu");
        ContextMenu {
            open: shown.lines().any(|line| line == "open true"),
            items: items_of(&shown),
        }
    }

    /// Clicks into the first occurrence of `word` in the addressed window's source, as
    /// the reader does with the pointer — the caret lands inside it and nothing else
    /// happens. A word the source does not have is a failure.
    pub fn caret_on(&self, word: &str) {
        self.command("caret-on", word);
    }

    /// The header bar of the addressed window as the reader meets it: the title, where
    /// it says the document lives, what hovering that says in full, whether the name's
    /// end is cut off, and the controls drawn beside it.
    pub fn header(&self) -> Header {
        let shown = self.property("header");
        Header {
            title: line_of(&shown, "title"),
            where_it_lives: line_of(&shown, "where"),
            in_full: line_of(&shown, "hovering"),
            cut: shown.lines().any(|line| line == "cut true"),
            controls: shown
                .lines()
                .filter_map(|line| line.strip_prefix("control "))
                .map(str::to_owned)
                .collect(),
        }
    }

    /// Every control the reader can reach in the addressed window and how it is named
    /// — the header bar, the search bar while it is up, and the primary menu's zoom row
    /// while the menu is open.
    ///
    /// One question rather than one per control, because the point of asking is that
    /// they are named by one rule: a sweep that had to name the controls it wanted
    /// would pass over exactly the control nobody remembered to name.
    pub fn controls(&self) -> Vec<Named> {
        self.property("controls")
            .lines()
            .filter_map(|line| line.strip_prefix("control "))
            .map(|control| {
                let mut fields = control.split('\t');
                let mut next = || fields.next().unwrap_or_default().to_owned();
                Named {
                    action: next(),
                    key: next(),
                    tooltip: next(),
                    announced: next(),
                }
            })
            .collect()
    }

    /// Presses the control a screen reader announces as `name`, exactly as a click on
    /// it does.
    ///
    /// By the name rather than by a path through the widget tree, because the name is
    /// what the reader is going by too. A name no control in the window carries is a
    /// failure: a test asserting that pressing something works must not pass by
    /// pressing nothing.
    pub fn press_control(&self, name: &str) {
        self.command("press-control", name);
    }

    /// Presses `accelerator` — spelled the way GTK does, `<Control>n` — in the
    /// addressed window, and answers whether the key did anything.
    ///
    /// The key has to be one this window has something on; a key bound to nothing is a
    /// failure rather than a quiet `false`, because a test asserting that a key does
    /// nothing must not pass on a key that was never installed.
    pub fn press_key(&self, accelerator: &str) -> bool {
        self.command("key", accelerator) == "true"
    }

    /// What the About dialog in front of the reader says, or a dialog of empty fields
    /// when the window is not showing one.
    pub fn about(&self) -> About {
        let said = self.property("about");
        let field = |name: &str| {
            said.lines()
                .find_map(|line| line.strip_prefix(&format!("{name} ")))
                .unwrap_or_default()
                .to_owned()
        };
        About {
            name: field("name"),
            developer: field("developer"),
            version: field("version"),
            license: field("license"),
            website: field("website"),
            issues: field("issues"),
            links: said
                .lines()
                .filter_map(|line| line.strip_prefix("link "))
                .filter_map(|link| link.split_once('\t'))
                .map(|(title, address)| (title.to_owned(), address.to_owned()))
                .collect(),
        }
    }

    /// Every row the keyboard-shortcuts dialog is showing the reader: what each one is
    /// called and the keys it lists, spelled the way GTK spells an accelerator and
    /// separated by spaces where a shortcut is on more than one key.
    ///
    /// Empty while the window is not showing the dialog.
    pub fn shortcuts(&self) -> Vec<(String, String)> {
        self.property("shortcuts")
            .lines()
            .filter_map(|row| row.split_once('\t'))
            .map(|(title, keys)| (title.to_owned(), keys.to_owned()))
            .collect()
    }

    /// The outline sidebar of the addressed window, as the reader sees it.
    ///
    /// One question rather than five, because the five are only ever meaningful
    /// together: a section highlighted in a sidebar nobody can see is not a highlight,
    /// a notice standing where a list of headings would be is the same panel saying
    /// something else, and which row is marked is a question about the panel rather
    /// than about the list — the title row is one of the answers (issue #50).
    pub fn outline(&self) -> Outline {
        let panel = self.property("outline");
        let titled: Vec<&str> = panel
            .lines()
            .find_map(|line| line.strip_prefix("title\t"))
            .unwrap_or_default()
            .split('\t')
            .collect();
        Outline {
            shown: self.property("outline-shown") == "true",
            title: titled.first().copied().unwrap_or_default().to_owned(),
            count: titled.get(1).copied().unwrap_or_default().to_owned(),
            at_the_title: titled.get(2).copied() == Some("here"),
            rows: panel.lines().filter_map(row_of).collect(),
            section: self.property("outline-section"),
            notice: self.property("outline-notice"),
        }
    }

    /// Turns the chevron of the section called `section`, exactly as clicking it does:
    /// the very action `GtkTreeExpander` puts on `Ctrl+Space` and on its own gesture.
    ///
    /// A section the sidebar is not showing is a failure rather than a quiet nothing —
    /// a test asserting that folding works must not pass by folding nothing.
    pub fn toggle_section(&self, section: &str) {
        self.command("toggle-section", section);
    }

    /// Runs the pointer on to the row reading `section` and leaves it there, exactly as
    /// a reader moving the mouse across the sidebar does.
    ///
    /// A headless compositor has no pointer, so the crossing is made of the two things
    /// a real one produces: the row's prelight state, which is what `:hover` draws
    /// from, and the `enter` handed to the row's own motion controller, which is what a
    /// single-click-activate list selects on. Both were probed on GTK 4.20.4 — the
    /// second is why hovering used to steal the current-chapter pill (issue #42).
    ///
    /// A section the sidebar is not showing is a failure rather than a quiet nothing.
    pub fn hover_over(&self, section: &str) {
        self.command("browse", &format!("pointer {section}"));
    }

    /// Takes the pointer off the sidebar entirely, wherever it was.
    pub fn hover_away(&self) {
        self.command("browse", "away");
    }

    /// Walks the keyboard cursor on to the row reading `section`: focus on the row, and
    /// the list's own selection action — what <kbd>␣</kbd> and the arrow keys reach for
    /// (GTK 4.20, `GtkListBase`). Browsing, not choosing: [`App::press`] is how a
    /// section is picked.
    pub fn key_to_section(&self, section: &str) {
        self.command("browse", &format!("keyboard {section}"));
    }

    /// Waits until the outline highlights `wanted`, and fails saying what it
    /// highlights instead.
    ///
    /// Where the reader is travels from the page to the sidebar over the message
    /// bridge, on the frame in which it changed, so a test that read it once would be
    /// racing the frame it is about to assert.
    pub fn wait_until_section(&self, wanted: &str) {
        self.settle(&format!("the outline to highlight {wanted:?}"), || {
            Ok(self.try_command("window", "outline-section")? == wanted)
        });
    }

    /// How many times the page has told the addressed window which section the reader
    /// is in.
    ///
    /// The bridge promises at most one of these per frame however far the reader
    /// scrolls in it — a jump across a whole document is one message and not one per
    /// section it passed — and this is the only place that promise is visible.
    pub fn section_reports(&self) -> u32 {
        self.property("section-reports").parse().expect("a count")
    }

    /// The search bar of the addressed window, as the reader sees it.
    ///
    /// One question rather than five, because the five are only ever meaningful
    /// together: a counter beside a bar nobody can see counts nothing, and what it says
    /// is about the words in the entry beside it.
    pub fn search(&self) -> Search {
        Search {
            shown: self.property("find-shown") == "true",
            query: self.property("find-query"),
            counter: self.property("find-counter"),
            wrap: self.property("find-wrap"),
            cased: self.property("find-cased") == "true",
        }
    }

    /// Where the addressed window draws the parts that share its width: the window
    /// itself, the outline sidebar, the surface the document is on, and the search bar.
    ///
    /// All four at one moment, because what they say is about each other — the search
    /// bar is over the document exactly when it starts where the sidebar ends — and
    /// separate questions could fall either side of a relayout.
    pub fn layout(&self) -> Layout {
        let measured = self.property("geometry");
        let part = |wanted: &str| {
            let line = measured
                .lines()
                .find(|line| line.starts_with(&format!("{wanted} ")))
                .unwrap_or_else(|| panic!("no {wanted} in the window's geometry: {measured:?}"));
            let numbers: Vec<i32> = line
                .split_whitespace()
                .skip(1)
                .map(|number| number.parse().expect("a coordinate"))
                .collect();
            match numbers[..] {
                [x, y, width, height, least] => Bounds {
                    x,
                    y,
                    width,
                    height,
                    least,
                },
                _ => panic!("{wanted} is not a rectangle: {line:?}"),
            }
        };
        Layout {
            window: part("window"),
            header: part("header"),
            sidebar: part("sidebar"),
            document: part("document"),
            search: part("search"),
        }
    }

    /// Drags the divider between the outline and the document: the pointer takes hold of
    /// it and travels to each place in `through` in turn — pixels right of where it
    /// pressed, positive as the reader's hand goes — before letting go where the last
    /// one leaves it. Answers how wide the outline was drawn after each of those moves.
    ///
    /// A press, a series of moves and a release, as the pointer makes them. A headless
    /// compositor has no pointer, so this is the divider's own gesture, exactly as
    /// pressing a button here emits the button's own `clicked` — but the *places* are
    /// the reader's, held in the window's own frame and translated into the gesture's
    /// before each delivery, because a pointer that has not moved has not moved however
    /// far the widget under it has (issue #53). The screen catches up between moves, so
    /// what each translation reads is where the widgets really are.
    ///
    /// A drag that arrives at the right width by way of the wrong ones is a drag the
    /// reader watched flicker, so the widths are answered one per move rather than once
    /// at the end.
    pub fn drag_divider(&self, through: &[i32]) -> Vec<i32> {
        let path: Vec<String> = through.iter().map(i32::to_string).collect();
        self.command("divider", &format!("drag {}", path.join(" ")))
            .split_whitespace()
            .map(|width| width.parse().expect("a width"))
            .collect()
    }

    /// Double-clicks that divider, as the reader putting the outline back to its usual
    /// width does.
    pub fn restore_divider(&self) {
        self.command("divider", "restore");
    }

    /// Waits until the outline is drawn `wanted` pixels wide, and fails saying how wide
    /// it is instead.
    ///
    /// A width the application has changed reaches the screen on the next layout pass,
    /// so a test that measured it once would be racing the frame it is about to assert.
    pub fn wait_until_sidebar_width(&self, wanted: i32) {
        self.settle(&format!("the outline to be {wanted}px wide"), || {
            let width = self.layout().sidebar.width;
            if width == wanted {
                return Ok(true);
            }
            Err(format!("the outline is {width}px wide"))
        });
    }

    /// Types `text` into the search bar, exactly as pressing the keys does. The bar has
    /// to be open, exactly as it does for the reader.
    pub fn search_for(&self, text: &str) {
        self.command("find", text);
    }

    /// Waits until the counter beside the search entry reads `wanted`, and fails saying
    /// what it reads instead.
    ///
    /// The count of a rendered document comes back from the web process, and the entry
    /// waits for the reader to stop typing before it searches at all, so a test that
    /// read the counter once would be racing both.
    pub fn wait_until_counter(&self, wanted: &str) {
        self.settle(&format!("the search to count {wanted:?}"), || {
            Ok(self.try_command("window", "find-counter")? == wanted)
        });
    }

    /// What the source in the editor is showing highlighted, in order, with the match
    /// the reader is on prefixed by `>`.
    ///
    /// The editing half of reading `mark.axiomd-find` out of the rendered page.
    pub fn source_highlights(&self) -> Vec<String> {
        let highlighted = self.property("find-highlights");
        if highlighted.is_empty() {
            return Vec::new();
        }
        highlighted.lines().map(str::to_owned).collect()
    }

    /// The words the editor is showing the reader underlined as misspelled, in the
    /// order they are written.
    pub fn misspelled(&self) -> Vec<String> {
        let marked = self.property("misspelled");
        if marked.is_empty() {
            return Vec::new();
        }
        marked.lines().map(str::to_owned).collect()
    }

    /// Resizes the addressed window, as dragging its edge or tiling it does.
    pub fn resize(&self, width: i32, height: i32) {
        self.command("resize", &format!("{width}x{height}"));
    }

    /// Maximizes the addressed window, as double-clicking its header bar does.
    ///
    /// The compositor answers a maximize when it is ready to, so what follows is
    /// waited for rather than assumed — [`App::is_maximized`] is the answer.
    pub fn maximize(&self) {
        self.command("maximize", "");
    }

    /// Whether the addressed window is filling the screen.
    pub fn is_maximized(&self) -> bool {
        self.property("maximized") == "true"
    }

    /// Waits until the addressed window is maximized, or is no longer.
    pub fn wait_until_maximized(&self, wanted: bool) {
        self.settle(&format!("the window to be maximized: {wanted}"), || {
            Ok((self.try_command("window", "maximized")? == "true") == wanted)
        });
    }

    /// What the addressed window's inline banner says, or an empty string when no
    /// banner is showing.
    ///
    /// The whole of the app's answer to a document that went wrong while it was being
    /// read: it is said beside the document, never in a dialog.
    pub fn banner(&self) -> String {
        self.property("banner")
    }

    /// Waits until the banner is showing and mentions `wanted`, then returns it.
    pub fn wait_for_banner(&self, wanted: &str) -> String {
        self.settle(&format!("a banner mentioning {wanted:?}"), || {
            Ok(self.try_command("window", "banner")?.contains(wanted))
        });
        self.banner()
    }

    /// Waits until no banner is showing.
    pub fn wait_until_no_banner(&self) {
        self.settle("the banner to go away", || {
            Ok(self.try_command("window", "banner")?.is_empty())
        });
    }

    /// How big the addressed window is showing its document, in the words the primary
    /// menu shows the reader — `"100%"`.
    pub fn zoom(&self) -> String {
        self.property("zoom")
    }

    /// Waits until the menu says the document is at `wanted`, and fails saying what it
    /// says instead.
    ///
    /// Zoom reaches the page through the main loop, so a test that read it once would
    /// be racing the step it is about to assert.
    pub fn wait_until_zoom(&self, wanted: &str) {
        self.settle(&format!("the zoom to reach {wanted}"), || {
            Ok(self.try_command("window", "zoom")? == wanted)
        });
    }

    /// A turn of the scroll wheel over the document, with `Ctrl` held.
    ///
    /// A negative `delta` is a turn towards the top of the document, which is the
    /// direction that has meant "bigger" since a wheel had a notch.
    ///
    /// A headless compositor has no pointer and GTK 4 offers no way to inject one, so
    /// this lands in the call the view's own scroll controller makes, with the values
    /// it passes — the same shape as [`App::press`], which emits a button's own
    /// `clicked` rather than moving a pointer onto it (`docs/TESTING.md`).
    pub fn ctrl_scroll(&self, delta: f64) {
        self.command("scroll", &format!("ctrl {delta}"));
    }

    /// The same turn of the wheel without `Ctrl` — the reader reading rather than
    /// resizing.
    pub fn scroll(&self, delta: f64) {
        self.command("scroll", &format!("plain {delta}"));
    }

    /// A pinch over the document, `scale` being how far it has spread since the
    /// gesture began. Lands where the view's own zoom gesture lands, for the same
    /// reason [`App::ctrl_scroll`] does.
    pub fn pinch(&self, scale: f64) {
        self.command("pinch", &scale.to_string());
    }

    /// Closes the addressed window, as its close button does.
    pub fn close_window(&self) {
        self.command("close", "");
    }

    /// Captures the addressed window's rendered document as pixels.
    pub fn screenshot(&self) -> Screenshot {
        self.wait_until_the_page_has_drawn_again();
        self.capture("document")
    }

    /// Captures the pane a document is shown in as it is right now, whether or not
    /// there is a document in it.
    ///
    /// No wait for a frame, unlike [`App::screenshot`], because the wait is a question
    /// asked of the page — and the pane this exists to photograph is one that has no
    /// page in it to ask (see [`App::open_to_the_empty_pane`]).
    pub fn pane_screenshot(&self) -> Screenshot {
        self.capture("document")
    }

    /// Captures the pane a document is shown in as the window presents it — the pixels
    /// the reader's compositor is handed, whatever is in front of whatever.
    ///
    /// Different from [`App::pane_screenshot`] in the one way issue #41 turns on: that
    /// one asks WebKit what the page looks like, and a page WebKit has not drawn yet
    /// still answers with the colour it is painted. This is the window's own scene —
    /// the webview, and the page-coloured surface standing in front of it until the
    /// document behind has a frame — so it is the picture that can be black and the
    /// picture that proves it is not.
    pub fn presented_pane(&self) -> Screenshot {
        self.capture("pane")
    }

    /// Captures the addressed window's header bar as pixels — the strip the mode
    /// switch, the outline button and the menu are drawn in.
    ///
    /// No wait for a frame, unlike the document: the page is captured from what the
    /// web process last painted, where a widget is drawn afresh from the window's own
    /// renderer at the moment it is asked. A window that has not been laid out yet
    /// fails the capture rather than answering with a blank strip.
    pub fn header_screenshot(&self) -> Screenshot {
        self.capture("header")
    }

    /// Captures the addressed window's outline sidebar as pixels — the title row, the
    /// sections under it, and whichever of them is drawn as the reader's place.
    ///
    /// Drawn by the window's own renderer when it is asked for, like the header bar and
    /// for the same reason.
    pub fn sidebar_screenshot(&self) -> Screenshot {
        self.capture("sidebar")
    }

    /// Captures the addressed window whole — the header bar, the outline and the
    /// document in one picture.
    ///
    /// The only capture that shows how the parts of a window meet each other: the
    /// shadow a top bar casts onto the content is drawn by the bar and lands on the
    /// content, so neither a capture of the bar nor one of the content contains it
    /// (issue #47).
    ///
    /// The window must be showing a document, and the picture is of the document as it
    /// is now: a window resized a moment ago still has a page laid out at its old width
    /// — the web process relayouts on its own clock — and a picture taken in between
    /// shows the document at a size the window no longer is. So the page is waited for
    /// until it is as wide as the surface it is drawn on, and then for a frame, exactly
    /// as [`App::screenshot`] waits for one.
    pub fn window_screenshot(&self) -> Screenshot {
        let taken = self.settled_window_capture();
        Screenshot::read(&taken).unwrap_or_else(|error| panic!("{error}"))
    }

    /// The same picture, published at `path` as a PNG.
    ///
    /// This is the picture a person would take of the application, and the one a
    /// software centre shows (issue #33). It is written where it is asked for, rather
    /// than into the launch's scratch directory, because the point of it is the file:
    /// what comes back is read from the published PNG, so a test asserting the picture
    /// is asserting the very bytes that were written.
    pub fn capture_window(&self, path: &Path) -> Screenshot {
        let taken = self.settled_window_capture();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .unwrap_or_else(|error| panic!("create {}: {error}", parent.display()));
        }
        std::fs::copy(&taken, path)
            .unwrap_or_else(|error| panic!("publish the capture at {}: {error}", path.display()));
        Screenshot::read(path).unwrap_or_else(|error| panic!("{error}"))
    }

    /// Takes the whole-window picture once the document in it has settled, and says
    /// where in the launch's scratch it was left.
    fn settled_window_capture(&self) -> PathBuf {
        // A picture of the window is a picture of the scene it presents, and until the
        // document in it has been drawn that scene is the page it is arriving on
        // (issue #41). A person taking this picture waits for the document; so does this.
        self.wait_until_pane_shows("document");
        let surface = self.layout().document.width;
        self.wait_until(&format!("window.innerWidth === {surface}"));
        self.wait_until_the_page_has_drawn_again();
        self.capture_file("window")
    }

    /// Captures one part of the window, once the window has drawn it.
    fn capture(&self, part: &str) -> Screenshot {
        let path = self.capture_file(part);
        Screenshot::read(&path).unwrap_or_else(|error| panic!("{error}"))
    }

    /// Asks the window for a picture of `part` and says where it was left.
    ///
    /// The wait is the widget half of the one a document capture does: a
    /// widget whose look has just changed — a section highlighted, a heading folded away
    /// — is invalidated and drawn again on the next frame, and asked for in between it
    /// has nothing to copy. So the capture is asked for until the window has drawn,
    /// which is a condition with a deadline like every other wait here, and never a
    /// sleep. What comes back is therefore always the window as it is now, never the
    /// frame before the change.
    fn capture_file(&self, part: &str) -> PathBuf {
        let path = self.scratch.path().join(format!("{part}.png"));
        let _ = std::fs::remove_file(&path);
        self.settle(&format!("the window to draw its {part}"), || {
            self.try_command("screenshot", &format!("{part} {}", path.display()))
                .map(|_| true)
        });
        path
    }

    /// Waits until the page has produced a frame since being asked.
    ///
    /// Every other assertion here is about the DOM, which exists as soon as the
    /// document is patched in. Pixels do not: a capture taken between the two is a
    /// picture of nothing, and it was seen intermittently under a loaded machine as
    /// "the capture is a single colour". The signal is the document timeline, whose
    /// current time is the last frame's — it stands still between frames and moves
    /// when one is produced, so waiting for it to move is waiting for a render, and it
    /// says nothing whatsoever about what was rendered. A test asserting the picture
    /// is not blank still asserts it.
    fn wait_until_the_page_has_drawn_again(&self) {
        let now = "Number(document.timeline.currentTime)";
        let drawn_at: f64 = self.dom(&format!("String({now})")).parse().unwrap_or(0.0);
        self.wait_until(&format!("{now} > {drawn_at}"));
    }

    /// Ends this launch's application the way a crash does, without asking it.
    ///
    /// Here for one purpose: this harness promises that an application which dies under
    /// test fails the test it was running (issue #45), and a promise nobody has seen
    /// kept is a promise that may not be. The only way to see it kept is to have a real
    /// launch really die, so the suite that tests the harness kills one.
    ///
    /// `SIGKILL`, and deliberately not one of the signals that dumps core: the quality
    /// gate sweeps for axiomd core dumps and fails on any it finds, so a test that
    /// dumped one on purpose would fail the gate that runs it. What it leaves is an
    /// ending nobody asked for, which is the whole of what has to be noticed.
    pub fn crash_the_application(&self) {
        let pid = self.axiomd.borrow().pid() as i32;
        // SAFETY: a signal to the one process this launch started itself.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }

    /// Shuts everything down and reports the processes that outlived it.
    ///
    /// An empty answer is the assertion a teardown test makes: no application, no web
    /// process, no network process is still running once a window is gone.
    ///
    /// Fails the test outright if the application was not there to be asked — a launch
    /// that crashed after the last assertion and before this call used to close as
    /// quietly as one that quit (issue #45), which is how a day of core dumps came to
    /// sit under a day of green gates.
    pub fn close(mut self) -> Vec<u32> {
        let _ = self.control.borrow_mut().request("quit", "");
        self.control.borrow_mut().hang_up();
        if let Some(complaint) = self.wait_for_exit() {
            panic!("{complaint}\n{}", self.diary());
        }
        process::launched_with(&self.socket)
    }

    /// Ends the launch and everything it started, and answers what to say about how it
    /// ended — `None` when it ended the way it was asked to.
    fn wait_for_exit(&mut self) -> Option<String> {
        let ending = self.axiomd.borrow_mut().end();

        let socket = self.socket.clone();
        let deadline = Instant::now() + SETTLES_WITHIN;
        while Instant::now() < deadline && !process::launched_with(&socket).is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        ending
    }

    /// What the application printed, for a failure that has to be understood from the
    /// test output alone.
    fn diary(&self) -> String {
        format!(
            "  axiomd said:\n{}",
            std::fs::read_to_string(self.scratch.path().join("axiomd.log")).unwrap_or_default(),
        )
    }

    /// Waits until the addressed window has finished with what it was asked to show,
    /// whichever way it finished.
    ///
    /// Rendering happens off the main loop, so this is the harness's answer to "has
    /// it caught up yet": the window counts the pages it finishes, and a page that
    /// never arrives fails the test rather than being slept past.
    fn wait_for_a_finished_page(&self) {
        self.wait_for_a_page_after(0);
    }

    /// The same, for a window that had already finished `rendered` pages when it was
    /// asked — which is every window given a second document.
    fn wait_for_a_page_after(&self, rendered: u32) {
        self.settle("a window", || {
            Ok(self.try_command("window", "count")? != "0")
        });
        self.settle("the window to finish a page", || {
            let finished: u32 = self.try_command("window", "renders")?.parse().unwrap_or(0);
            Ok(finished > rendered)
        });
        if self.showing_document() {
            // The page in front of the reader is the one the window published, and not
            // the document it is leaving. A window given a second file loads it, and
            // until that load commits the DOM is still the old document — which has an
            // `article.markdown` and a heading of its own, so every condition below
            // would be answered by the wrong page. Seen as a one-in-five failure of the
            // engine suite, where the second document was asserted about and the first
            // one answered.
            self.settle("the page to be the one the window published", || {
                let published = self.try_command("window", "uri")?;
                Ok(self.try_command("eval", "String(location.href)")? == published)
            });
            self.wait_until("document.querySelector('article.markdown') !== null");
            // And until its styling has arrived with it. A stylesheet is render
            // blocking, so a complete document is a laid-out one — where a document
            // whose blocks are merely *in* the DOM is a page half the height the
            // reader will see, and anything measured or scrolled to on it lands
            // somewhere they never were. Seen as a one-in-ten failure of the outline
            // suite under a loaded machine, where the `axiomd://` stylesheet arrives
            // a few milliseconds behind the document it styles.
            self.wait_until("document.readyState === 'complete'");
        }
    }

    /// Waits until the addressed window is showing a rendered document.
    fn wait_for_a_rendered_document(&self) {
        self.wait_for_a_finished_page();
        self.settle("the document to appear", || {
            Ok(self.try_command("window", "showing")? == "document")
        });
        self.wait_until("document.querySelector('article.markdown') !== null");
        // The whole launch, stamped here rather than read later: this is the moment
        // the reader has their document (see `App::launched_in`). The first one wins,
        // so a second document opened into the same application cannot overwrite the
        // number for the launch that started it.
        if self.served.get().is_none() {
            self.served.set(Some(self.spawned.elapsed()));
        }
    }

    fn property(&self, name: &str) -> String {
        self.command("window", name)
    }

    fn command(&self, verb: &str, payload: &str) -> String {
        self.try_command(verb, payload)
            .unwrap_or_else(|complaint| panic!("{verb} {payload:?} failed: {complaint}"))
    }

    fn try_command(&self, verb: &str, payload: &str) -> Result<String, String> {
        self.control.borrow_mut().request(verb, payload)
    }

    /// Polls `condition` until it holds, or fails the test saying what never happened,
    /// what the application last answered, and what it printed.
    ///
    /// Every wait in this harness ends up here, which is what makes this the one place
    /// a launch that died mid-run has to be noticed: a condition nothing is left to
    /// satisfy is not a condition that has not happened yet, and waiting the full
    /// deadline for it buries the crash under a timeout thirty seconds later (issue
    /// #45).
    fn settle(&self, what: &str, condition: impl Fn() -> Result<bool, String>) {
        let deadline = Instant::now() + SETTLES_WITHIN;
        loop {
            let last = match condition() {
                Ok(true) => return,
                Ok(false) => "the condition was simply not true yet".to_owned(),
                Err(complaint) => complaint,
            };
            if let Some(died) = self.axiomd.borrow_mut().check() {
                panic!(
                    "{died}\n  It died while this test was waiting for {what}.\n{}",
                    self.diary(),
                );
            }
            if Instant::now() >= deadline {
                panic!(
                    "waited {SETTLES_WITHIN:?} for {what} and it never happened.\n  \
                     last answer: {last}\n{}",
                    self.diary(),
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for App {
    /// A launch that a test never closed is still ended here, and a launch that crashed
    /// is still a failure here: a test that drops its application instead of closing it
    /// must not be the one path on which a crash goes unreported (issue #45).
    ///
    /// Silent while the thread is already failing, because there is a failure being
    /// reported and a second panic during it would abort the whole suite rather than
    /// fail one test — and because a launch dropped by a panic on its way out is
    /// exactly what `start_under` does to a launch that escaped its world.
    fn drop(&mut self) {
        let _ = self.control.borrow_mut().request("quit", "");
        self.control.borrow_mut().hang_up();
        let ending = self.wait_for_exit();
        if let Some(complaint) = ending
            && !std::thread::panicking()
        {
            panic!("{complaint}\n{}", self.diary());
        }
    }
}

/// One row of the outline, from the line the window answered with, or `None` for a
/// line that is not a row at all.
fn row_of(line: &str) -> Option<Row> {
    let mut said = line.strip_prefix("row\t")?.splitn(4, '\t');
    let mut next = || said.next().unwrap_or_default();
    let level = next().parse().unwrap_or(0);
    let chevron = next();
    let here = next();
    Some(Row {
        level,
        expandable: chevron != "leaf",
        expanded: chevron == "expanded",
        current: here == "here",
        text: next().to_owned(),
    })
}

/// What `answer` says after the word `named` — the shape every answer made of several
/// things uses. An empty string when it says nothing about that.
fn line_of(answer: &str, named: &str) -> String {
    answer
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{named} ")))
        .unwrap_or_default()
        .to_owned()
}

/// Every `item<TAB>label<TAB>action` line of a menu's answer, as the words on the item
/// and the detailed action it fires — empty for an item that fires none.
fn items_of(answer: &str) -> Vec<(String, String)> {
    answer
        .lines()
        .filter_map(|line| line.strip_prefix("item\t"))
        .map(|item| match item.split_once('\t') {
            Some((label, action)) => (label.to_owned(), action.to_owned()),
            None => (item.to_owned(), String::new()),
        })
        .collect()
}

/// Which axiomd a launch drives.
#[derive(Clone)]
enum Under {
    /// The binary built beside the test running it — every launch but one.
    BesideThisTest,
    /// The copy `scripts/install.sh` installed into a prefix.
    Installed(PathBuf),
    /// The flatpak installed on this machine, in its own sandbox.
    InstalledFlatpak,
    /// The same, given its document through the document portal instead of through a
    /// filesystem grant — the route a double-click in Files takes (issue #22).
    PortalFlatpak,
    /// The same, started from a shell in `folder` with `named` as its one argument —
    /// the route a reader who types `flatpak run io.github.etf.axiomd notes.md` takes.
    FlatpakFromATerminal { folder: PathBuf, named: String },
}

impl std::fmt::Display for Under {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Under::BesideThisTest => write!(out, "{}", binary().display()),
            Under::Installed(prefix) => {
                write!(out, "the axiomd installed in {}", prefix.display())
            }
            Under::InstalledFlatpak => write!(out, "the installed flatpak {APP_ID}"),
            Under::PortalFlatpak => {
                write!(out, "the installed flatpak {APP_ID}, through the portal")
            }
            Under::FlatpakFromATerminal { folder, named } => write!(
                out,
                "the installed flatpak {APP_ID}, started as `{named}` in {}",
                folder.display(),
            ),
        }
    }
}

/// The binary of an installed prefix, insisted on rather than left to fail as a
/// puzzling "no such file" from the spawn.
fn installed_binary(prefix: &Path) -> PathBuf {
    let binary = prefix.join("bin/axiomd");
    assert!(
        binary.is_file(),
        "there is no axiomd installed in {}, so there is none to drive.\n  \
         Install one with: cargo build --release && scripts/install.sh --user",
        prefix.display(),
    );
    binary
}

/// `flatpak run`, with the directories the probe needs to be able to see into it and
/// the pinned environment handed to it — and with every way out of the sandbox closed
/// by [`containment::sandboxed`], which is where the arguments that keep this launch out
/// of the developer's session live.
fn sandboxed_command<'a>(
    bus: &Session,
    runtime_dir: &Path,
    display: &str,
    home: &Path,
    environment: Vec<String>,
    visible: impl IntoIterator<Item = &'a Path>,
    forwarding_files: bool,
) -> Command {
    let mut command = containment::sandboxed(bus, runtime_dir, display, home);
    for directory in visible {
        let directory = match directory.is_dir() {
            true => directory.to_path_buf(),
            // A document: the sandbox is shown the folder it is in, because a document
            // is rarely alone — the images it references resolve beside it.
            false => directory.parent().unwrap_or(directory).to_path_buf(),
        };
        command.arg(format!("--filesystem={}", directory.display()));
    }
    if forwarding_files {
        command.arg("--file-forwarding");
    }
    command.args(environment);
    command.arg(APP_ID);
    command
}

/// The one environment variable that decides whether a launch is on a session at all,
/// for a launch that is meant to be — see [`App::start_under`].
fn on_a_session_bus(session: Option<&Session>) -> Option<(String, PathBuf)> {
    session.map(|session| {
        (
            "DBUS_SESSION_BUS_ADDRESS".to_owned(),
            PathBuf::from(session.address()),
        )
    })
}

/// The application id the package installs under, which is also the bus name a launch
/// would claim if it had a bus (see [`launch_installed_flatpak`]).
const APP_ID: &str = "io.github.etf.axiomd";

/// The `axiomd` this harness drives: the one from the same build as the test binary
/// running it, so a suite can never test a stale copy from somewhere else on the machine.
fn binary() -> PathBuf {
    let binary = profile_directory().join("axiomd");
    assert!(binary.is_file(), "no axiomd binary at {}", binary.display());
    binary
}

/// The directory cargo built the running test binary into: `target/debug`, or
/// `target/release` for a budget.
fn profile_directory() -> PathBuf {
    let executable = std::env::current_exe().expect("the running test binary");
    profile_directory_of(&executable)
        .unwrap_or_else(|| panic!("{} is not in a cargo build", executable.display()))
        .to_path_buf()
}

/// Cargo has kept test binaries in two places: `<profile>/deps/`, and since 1.100
/// `<profile>/build/<package>/<hash>/out/`. The nearest of those two directories is the
/// one cargo made, whatever the checkout above it happens to be called.
fn profile_directory_of(executable: &Path) -> Option<&Path> {
    executable
        .ancestors()
        .skip(1)
        .find(|directory| directory.ends_with("deps") || directory.ends_with("build"))
        .and_then(Path::parent)
}

fn append_to(path: &Path) -> Stdio {
    Stdio::from(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap_or_else(|error| panic!("open {path:?}: {error}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_directory_is_found_from_either_place_cargo_keeps_test_binaries() {
        for (executable, profile) in [
            ("/src/target/debug/deps/e2e-71c4", "/src/target/debug"),
            (
                "/src/target/debug/build/axiomd-app/71c4/out/e2e-71c4",
                "/src/target/debug",
            ),
            (
                "/src/target/release/build/axiomd-app/71c4/out/perf-71c4",
                "/src/target/release",
            ),
            // A checkout under a directory of the same name is not the build.
            (
                "/build/deps/axiomd/target/debug/deps/e2e-71c4",
                "/build/deps/axiomd/target/debug",
            ),
            (
                "/deps/build/axiomd/target/debug/build/axiomd-app/71c4/out/e2e-71c4",
                "/deps/build/axiomd/target/debug",
            ),
        ] {
            assert_eq!(
                profile_directory_of(Path::new(executable)),
                Some(Path::new(profile)),
                "from {executable}",
            );
        }
    }

    #[test]
    fn a_binary_cargo_did_not_build_has_no_profile_directory() {
        assert_eq!(profile_directory_of(Path::new("/usr/bin/axiomd")), None);
    }
}
