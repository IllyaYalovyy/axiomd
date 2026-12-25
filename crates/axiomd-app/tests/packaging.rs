//! The packaged axiomd: what installing it leaves behind, and what the sandbox it
//! runs in is allowed to reach (issue #14).
//!
//! Two halves, and the split is what the quality gate runs them by.
//!
//! The first half needs nothing installed. It reads the files a package is built
//! from — the flatpak manifest, the AppStream metainfo, the icons, `Cargo.lock`'s
//! offline mirror — and the prefix `scripts/install.sh` produces from them. Those
//! are ordinary tests, run by the gate's own `cargo test`, because a broken icon or
//! a widened permission must fail the gate on the machine of whoever wrote it
//! rather than only on the machine that happens to build a flatpak.
//!
//! The second half is `#[ignore]`d: it drives the flatpak actually installed on this
//! machine, so it needs one built and installed first. `scripts/quality.d/40-flatpak.sh`
//! does that and then runs exactly these tests — the probes `docs/TESTING.md`
//! category 3 asks for, in place of somebody opening the app and looking.
//!
//! # The permission set is pinned in one place
//!
//! `build-aux/flatpak/permissions.pinned` is the whole of what axiomd is allowed to
//! reach, and both halves are held to it: the manifest's `finish-args` must add up to
//! it, and the installed application's own `flatpak info --show-permissions` must be
//! it. A permission cannot therefore be widened in the manifest, or by a hand-run
//! `flatpak override`, without a test saying so.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

mod support;

use axiomd_e2e::{Fixture, Preferences};
use support::Origin;

/// The application id, which the manifest, the desktop entry, the metainfo, the icons
/// and the running application all have to agree on.
const APP_ID: &str = "io.github.etf.axiomd";

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository this test was built from")
}

/// Runs a packaging tool, insisting it is present rather than quietly skipping: a
/// check that silently does not run is a check that is not there. The same rule the
/// desktop-integration suite is written to (`desktop.rs`).
fn tool(name: &str, install_with: &str) -> Command {
    let found = std::env::var_os("PATH")
        .and_then(|path| {
            path.to_str().map(|path| {
                path.split(':')
                    .any(|directory| Path::new(directory).join(name).is_file())
            })
        })
        .unwrap_or(false);
    assert!(
        found,
        "{name} is required to check axiomd's packaging (install it with: {install_with})",
    );
    Command::new(name)
}

/// A directory of this test's own, removed when the test is done with it.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Scratch {
        Scratch::under(&std::env::temp_dir(), label)
    }

    /// The same, among the reader's own files instead of the machine's `/tmp`.
    ///
    /// The sandbox's one filesystem grant is `host:ro`, and `host` is not everything:
    /// a flatpak has a `/tmp` of its own and the machine's is not in it, while the
    /// reader's home is (probed on flatpak 1.16.6, 2026-08-04, by reading a file back
    /// from each through `flatpak run --filesystem=host:ro --command=sh`). A probe of
    /// what a document kept beside its pictures does in the sandbox therefore has to
    /// keep them where the reader keeps things, or it would be proving nothing about
    /// the grant it is there to check.
    ///
    /// Under `~/.cache` rather than at the top of the home directory: it is the
    /// reader's home either way, and a suite that scattered folders across the one
    /// they look at every day would not be run twice.
    fn in_the_readers_own_files(label: &str) -> Scratch {
        let home = PathBuf::from(std::env::var_os("HOME").expect("a home directory"));
        Scratch::under(&home.join(".cache"), label)
    }

    fn under(directory: &Path, label: &str) -> Scratch {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = directory.join(format!(
            "axiomd-packaging-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&path).unwrap_or_else(|error| panic!("create {path:?}: {error}"));
        Scratch { path }
    }

    /// Writes a file into this directory — `name` may lead through folders that do not
    /// exist yet — and answers with its path.
    fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path.join(name);
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)
                .unwrap_or_else(|error| panic!("create {folder:?}: {error}"));
        }
        std::fs::write(&path, contents).unwrap_or_else(|error| panic!("write {path:?}: {error}"));
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// axiomd installed into a staging root by `scripts/install.sh`, exactly as the
/// flatpak build installs it — the same script, the same prefix, the real binary.
struct Installed {
    scratch: Scratch,
}

impl Installed {
    fn new(label: &str) -> Installed {
        let scratch = Scratch::new(label);
        let install = Command::new(repository().join("scripts/install.sh"))
            .args(["--prefix", "/app"])
            .arg("--destdir")
            .arg(&scratch.path)
            .arg("--binary")
            .arg(env!("CARGO_BIN_EXE_axiomd"))
            .output()
            .expect("run scripts/install.sh");
        assert!(
            install.status.success(),
            "scripts/install.sh failed:\n{}{}",
            String::from_utf8_lossy(&install.stdout),
            String::from_utf8_lossy(&install.stderr),
        );
        Installed { scratch }
    }

    /// The prefix as the installed application sees it: `/app` inside the staging root.
    fn prefix(&self) -> PathBuf {
        self.scratch.path.join("app")
    }
}

/// The permissions axiomd is allowed, as `flatpak info --show-permissions` prints
/// them, read from the one file that pins them. Its comments — the reason each
/// permission is there, which is the reason to pin them at all — are not part of what
/// flatpak prints, so they are dropped here.
fn pinned_permissions() -> Vec<String> {
    let path = repository().join("build-aux/flatpak/permissions.pinned");
    let pinned =
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
    permission_lines(&pinned)
}

/// The lines of a permission listing that say something: no comments, no blanks, and
/// not the group header every listing starts with.
fn permission_lines(listing: &str) -> Vec<String> {
    listing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && *line != "[Context]")
        .map(str::to_owned)
        .collect()
}

/// The pinned permissions as `finish-args` — the manifest's way of writing the same
/// thing, derived from the pinned file rather than repeated beside it.
///
/// `shared=network;ipc;` becomes `--share=network`, `--share=ipc`; `sockets=` becomes
/// `--socket=`; `devices=` becomes `--device=`; `filesystems=host:ro;` becomes
/// `--filesystem=host:ro`, which is the whole of what axiomd asks of the host.
fn pinned_finish_args() -> Vec<String> {
    let mut arguments = Vec::new();
    for line in pinned_permissions() {
        let Some((group, values)) = line.split_once('=') else {
            continue;
        };
        let flag = match group {
            "shared" => "--share",
            "sockets" => "--socket",
            "devices" => "--device",
            "filesystems" => "--filesystem",
            "features" => "--allow",
            other => panic!("the pinned permissions name a group this test cannot read: {other}"),
        };
        for value in values.split(';').filter(|value| !value.is_empty()) {
            arguments.push(format!("{flag}={value}"));
        }
    }
    assert!(
        !arguments.is_empty(),
        "the pinned permissions are empty; a manifest granting nothing would pass every check",
    );

    // The one place the two forms are not the same words. flatpak records
    // `--socket=fallback-x11` as the x11 flag *plus* the fallback flag and decides at
    // launch whether to bind X11 at all, so a pinned listing carrying both is a
    // manifest that asks for fallback-x11 alone (probed; see permissions.pinned). The
    // rule is written down rather than inferred because the difference matters:
    // a manifest that also asked for `--socket=x11` would grant X11 unconditionally,
    // and the printed form cannot tell the two apart.
    if arguments
        .iter()
        .any(|argument| argument == "--socket=fallback-x11")
    {
        arguments.retain(|argument| argument != "--socket=x11");
    }

    arguments
}

/// The flatpak manifest, as text: it is this project's own file and every value in it
/// is a plain string, so the strings are read out of it rather than by way of a JSON
/// dependency the application does not otherwise need. `flatpak-builder`'s own
/// `--show-manifest` is what checks it is valid JSON, in `40-flatpak.sh`.
fn manifest() -> String {
    let path = repository().join("build-aux/flatpak/io.github.etf.axiomd.json");
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"))
}

/// The quoted strings of a top-level array in the manifest — `finish-args`,
/// `sdk-extensions`, `build-commands`.
fn manifest_array(name: &str) -> Vec<String> {
    let manifest = manifest();
    let opening = manifest
        .find(&format!("\"{name}\": ["))
        .unwrap_or_else(|| panic!("the manifest has no {name:?}"));
    let body = &manifest[opening..];
    let closing = body
        .find(']')
        .expect("an unterminated array in the manifest");
    body[..closing]
        .split('"')
        .skip(3)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// The Fedora spec, as text — this repository's own file, read the way the flatpak
/// manifest above is.
fn spec() -> String {
    let path = repository().join("build-aux/rpm/axiomd.spec");
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"))
}

/// What a spec tag says, `Version:` or `License:` or `URL:`, with the spec's own
/// macros expanded. Empty when the tag is not there at all.
fn spec_tag(name: &str) -> String {
    spec()
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}:")))
        .map(|said| expand(said.trim()))
        .unwrap_or_default()
}

/// The address the metainfo publishes as the project's home, which is the spec's
/// `%{url}` and the root of the tag it builds from.
fn homepage() -> String {
    between(&metainfo(), "<url type=\"homepage\">", "</url>")
        .trim()
        .to_owned()
}

/// A spec line with the handful of macros axiomd's spec uses put back — enough to
/// compare what it says against the repository's other files, and no more.
fn expand(line: &str) -> String {
    line.replace("%{appid}", APP_ID)
        .replace("%{name}", "axiomd")
        .replace("%{version}", env!("CARGO_PKG_VERSION"))
        .replace("%{url}", &homepage())
        .replace("%{_bindir}", "bin")
        .replace("%{_datadir}", "share")
}

/// Every path the spec's `%files` section claims, under the prefix and without its
/// rpm attributes — `%license` and `%doc` entries are the package's own paperwork
/// rather than part of an installed axiomd, so they are left out.
fn packaged_paths() -> Vec<String> {
    let spec = spec();
    let files = between(&spec, "\n%files\n", "\n%changelog");
    files
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("%{"))
        .map(expand)
        .collect()
}

/// Every destination `scripts/install.sh` writes under the prefix — read from the
/// script's own `payload` array, which is its one answer to what an installed
/// axiomd is.
fn installed_destinations() -> Vec<String> {
    let path = repository().join("scripts/install.sh");
    let script =
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
    let payload = between(&script, "payload=(\n", ")\n");
    payload
        .lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix('"'))
        .filter_map(|line| line.split('|').nth(1))
        .map(|destination| destination.replace("${app_id}", APP_ID))
        .collect()
}

/// The AppStream metainfo, as text — read the way the manifest above is, and for the
/// same reason: it is this project's own file and every value in it is a plain string,
/// so an XML dependency the application does not otherwise need would buy nothing.
/// `appstreamcli validate` is what checks it is well-formed AppStream.
fn metainfo() -> String {
    let path = repository().join(format!("data/{APP_ID}.metainfo.xml"));
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"))
}

/// One picture the metainfo publishes, as a software centre reads it.
struct Published {
    /// The sentence shown under the picture.
    caption: String,
    /// Where a software centre fetches it from.
    url: String,
    /// The size the entry declares, which a catalogue lays its page out with before it
    /// has fetched anything.
    declared: (i32, i32),
    /// The desktop the picture was taken on, in AppStream's words — `gnome:dark` for
    /// the dark one. Empty when the entry does not say.
    environment: String,
    /// Whether this is the one a listing leads with.
    default: bool,
}

/// Every `<screenshot>` of the metainfo, in the order a listing shows them.
fn published_screenshots() -> Vec<Published> {
    let metainfo = metainfo();
    let opening = metainfo
        .find("<screenshots>")
        .expect("the metainfo publishes no screenshots at all")
        + "<screenshots>".len();
    let closing = metainfo
        .find("</screenshots>")
        .expect("an unterminated <screenshots> in the metainfo");
    metainfo[opening..closing]
        .split("<screenshot")
        .skip(1)
        .map(|entry| {
            let image = between(entry, "<image", "</image>");
            let (attributes, url) = image
                .split_once('>')
                .expect("an unterminated <image> in the metainfo");
            let (tag, _) = entry.split_once('>').expect("an unterminated <screenshot>");
            Published {
                caption: between(entry, "<caption>", "</caption>").trim().to_owned(),
                url: url.trim().to_owned(),
                declared: (
                    attribute(attributes, "width").parse().unwrap_or(0),
                    attribute(attributes, "height").parse().unwrap_or(0),
                ),
                environment: attribute(tag, "environment"),
                default: attribute(tag, "type") == "default",
            }
        })
        .collect()
}

/// What every screenshot URL has to start with: this repository's own files, on the
/// branch a listing reads, as `raw.githubusercontent.com` serves them.
///
/// Built from the homepage the metainfo already gives rather than written out again,
/// so a project that moves does not leave a URL pointing at where it used to be.
fn raw_file_prefix() -> String {
    let homepage = between(&metainfo(), "<url type=\"homepage\">", "</url>");
    format!(
        "{}/main/",
        homepage
            .trim()
            .replace("https://github.com/", "https://raw.githubusercontent.com/")
    )
}

impl Published {
    /// The file of this repository the URL names, relative to its root — and the whole
    /// of what makes a URL checkable: a listing fetches what the URL says, and nothing
    /// but this keeps that in step with the tree.
    fn path(&self) -> String {
        self.url
            .strip_prefix(&raw_file_prefix())
            .unwrap_or_else(|| {
                panic!(
                    "{} is not a file of this repository on its main branch, which is \
                     what {} serves",
                    self.url,
                    raw_file_prefix(),
                )
            })
            .to_owned()
    }

    /// Where that file is in this working tree.
    fn file(&self) -> PathBuf {
        repository().join(self.path())
    }
}

/// How bright a picture is, from 0 for black to 1 for white — each channel weighted
/// the way an eye weights it.
fn brightness(picture: &Path) -> f64 {
    brightness_of(picture, None)
}

/// How bright the window's own chrome is in a picture of a window — the header bar
/// across the top of it, and none of the document below.
///
/// What the two halves of a packaged window's colour chain are told apart by. The
/// page's palette is a CSS `prefers-color-scheme` block, which WebKit resolves from
/// libadwaita's style manager: so a window whose header has gone dark says libadwaita
/// saw the desktop's change and it is the document's resolution of it that did not
/// follow, while a header still light says the style manager itself never heard
/// (issue #60). Reading the whole window cannot say it — the document is most of the
/// pixels, so a window with a dark header and a white page reads as a light one.
///
/// The band is the top 40 rows. A window opens 700 tall (`window-height`) and an
/// Adwaita header bar is 47 pixels of it, so those rows are header and nothing else.
fn chrome_brightness(picture: &Path) -> f64 {
    brightness_of(picture, Some(40))
}

/// The two above, over the whole picture or over `rows` of it from the top.
fn brightness_of(picture: &Path, rows: Option<usize>) -> f64 {
    let pixels = gtk::gdk_pixbuf::Pixbuf::from_file(picture)
        .unwrap_or_else(|error| panic!("{} is not a picture: {error}", picture.display()));
    let bytes = pixels.read_pixel_bytes();
    let channels = pixels.n_channels() as usize;
    let rowstride = pixels.rowstride() as usize;
    let (width, height) = (pixels.width() as usize, pixels.height() as usize);
    let height = rows.map_or(height, |rows| rows.min(height));
    assert!(
        width > 0 && height > 0,
        "{} has no pixels to read a brightness from",
        picture.display(),
    );

    let mut total = 0.0;
    for row in 0..height {
        for column in 0..width {
            let at = row * rowstride + column * channels;
            total += (0.2126 * f64::from(bytes[at])
                + 0.7152 * f64::from(bytes[at + 1])
                + 0.0722 * f64::from(bytes[at + 2]))
                / 255.0;
        }
    }
    total / (width * height) as f64
}

/// What `opening` and `closing` have between them, or an empty string when they are not
/// both there.
fn between(text: &str, opening: &str, closing: &str) -> String {
    let Some(start) = text.find(opening).map(|at| at + opening.len()) else {
        return String::new();
    };
    match text[start..].find(closing) {
        Some(end) => text[start..start + end].to_owned(),
        None => String::new(),
    }
}

/// The value of `name="…"` in an XML tag, or an empty string when the tag has no such
/// attribute.
fn attribute(tag: &str, name: &str) -> String {
    between(tag, &format!("{name}=\""), "\"")
}

/// A `"key": "value"` of the manifest's top level.
fn manifest_value(key: &str) -> String {
    let manifest = manifest();
    let needle = format!("\"{key}\": \"");
    let opening = manifest
        .find(&needle)
        .unwrap_or_else(|| panic!("the manifest has no {key:?}"))
        + needle.len();
    let body = &manifest[opening..];
    let closing = body
        .find('"')
        .expect("an unterminated string in the manifest");
    body[..closing].to_owned()
}

// ---------------------------------------------------------------------------
// What a package is built from — no flatpak needed.
// ---------------------------------------------------------------------------

/// Both icons have to be loadable by the machinery that draws them: the shell, the
/// about dialog and `appstreamcli` all reach an SVG through gdk-pixbuf, and an SVG it
/// will not open is an application with no icon anywhere.
///
/// This is not hypothetical. Both icons were written with their rationale in an XML
/// comment ahead of the root element, and gdk-pixbuf's format detection reads that as
/// "not an image": `appstreamcli compose` refused the icon, which failed the flatpak
/// build outright. Probed on librsvg 2.61.4 / gdk-pixbuf 2.44.4 — the same file with
/// the comment moved inside `<svg>` loads.
#[test]
fn both_icons_are_pictures_the_desktop_can_load() {
    use gtk::gdk_pixbuf::Pixbuf;

    for (icon, size) in [
        (format!("hicolor/scalable/apps/{APP_ID}.svg"), 128),
        (format!("hicolor/symbolic/apps/{APP_ID}-symbolic.svg"), 16),
    ] {
        let path = repository().join("data/icons").join(&icon);
        let picture = Pixbuf::from_file(&path)
            .unwrap_or_else(|error| panic!("{icon} is not a picture anything can draw: {error}"));

        assert_eq!(
            (picture.width(), picture.height()),
            (size, size),
            "{icon} does not draw at the size it declares",
        );
    }
}

/// The metainfo is what a software centre shows and what `flatpak-builder` composes
/// into the package; AppStream's own validator is the authority on it.
///
/// `--no-net`: the gate does not reach the network, so nothing here depends on a
/// screenshot host being up (invariant 6, and a check that needs the network is a
/// check that fails on a train).
#[test]
fn the_metainfo_is_valid_appstream() {
    let output = tool("appstreamcli", "sudo dnf install appstream")
        .args(["validate", "--no-net", "--explain"])
        .arg(repository().join(format!("data/{APP_ID}.metainfo.xml")))
        .output()
        .expect("run appstreamcli validate");

    assert!(
        output.status.success(),
        "appstreamcli is not happy with the metainfo:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// The package's name is a promise about what is inside it: a version bump that
/// forgot the spec would hand a reader `axiomd-0.9.0` built from something else.
#[test]
fn the_rpm_spec_packages_the_version_this_binary_is() {
    assert_eq!(
        spec_tag("Version"),
        env!("CARGO_PKG_VERSION"),
        "the spec packages a different version from the one this binary is",
    );
    let source = spec_tag("Source0");
    let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    assert!(
        source.contains(&format!("/tags/{tag}.tar.gz")),
        "the spec builds from {source:?} rather than from the tag {tag} of this version",
    );
    assert!(
        source.starts_with(&homepage()),
        "the spec builds from somewhere other than the repository the metainfo publishes: {source:?}",
    );
}

/// What the package says axiomd is, against what the software centre is told: the
/// licence a reader agrees to and the address they go to for help cannot be one
/// thing in a listing and another in `rpm -qi`.
#[test]
fn the_rpm_spec_and_the_metainfo_agree_on_what_axiomd_is() {
    let metainfo = metainfo();
    assert_eq!(
        spec_tag("License"),
        between(&metainfo, "<project_license>", "</project_license>").trim(),
        "the package's licence is not the one the metainfo declares",
    );
    assert_eq!(
        spec_tag("URL"),
        between(&metainfo, "<url type=\"homepage\">", "</url>").trim(),
        "the package's URL is not the homepage the metainfo publishes",
    );
}

/// The spec installs through `scripts/install.sh` precisely so that there is one
/// answer to what an installed axiomd is — but `%files` still has to claim every
/// path that script writes, or `rpmbuild` fails on an unpackaged file and a payload
/// entry added to the script goes unnoticed until then.
#[test]
fn the_rpm_packages_exactly_what_the_installer_installs() {
    let packaged = packaged_paths();
    let destinations = installed_destinations();
    assert!(
        !destinations.is_empty(),
        "no payload was read from scripts/install.sh, so this test proves nothing",
    );
    for destination in destinations {
        assert!(
            packaged.iter().any(|path| path == &destination),
            "scripts/install.sh installs {destination:?} and the spec's %files does not \
             claim it; packaged: {packaged:?}",
        );
    }
}

/// A language in the repository and a spec that does not compile it would install an
/// axiomd the reader cannot read in their own words — and `%find_lang` cannot simply
/// be left in, because rpm refuses the empty list it writes today.
#[test]
fn a_translated_repository_would_need_the_spec_to_name_its_languages() {
    let path = repository().join("po/LINGUAS");
    let linguas = std::fs::read_to_string(&path).unwrap_or_default();
    let translated = linguas
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .any(|code| !code.is_empty());
    if !translated {
        return;
    }
    let spec = spec();
    assert!(
        spec.contains("%find_lang %{name}") && spec.contains("-f %{name}.lang"),
        "po/LINGUAS names a language and the spec neither finds nor packages it",
    );
}

/// Sponsorship is one address, and everything that names it says the same one
/// (issue #55).
///
/// The metainfo's `<url type="donation">` is the source of truth: a software centre
/// draws its Donate button from it and the About dialog reads its link row out of it,
/// both from the file itself. The two surfaces that cannot read it — the file GitHub
/// puts its own Sponsor button up from, and the badge at the top of the README — are
/// held to it here, because the only thing that keeps a hand-written copy honest is a
/// test that reads both.
#[test]
fn every_surface_that_asks_for_sponsorship_names_the_same_account() {
    let donation = between(&metainfo(), "<url type=\"donation\">", "</url>")
        .trim()
        .to_owned();
    let account = donation
        .rsplit('/')
        .next()
        .expect("the donation url names an account");

    // Exactly this, to the byte: GitHub reads the file itself, and a second key, a
    // comment or a missing newline is a Sponsor button that does not appear.
    let funding = std::fs::read_to_string(repository().join(".github/FUNDING.yml"))
        .expect("read .github/FUNDING.yml");
    assert_eq!(funding, "github: IllyaYalovyy\n");
    assert_eq!(
        funding,
        format!("github: {account}\n"),
        "the repository asks for sponsorship of somebody other than the account the \
         metainfo's donation url names",
    );

    // One badge, and it is the first thing under the title — where the issue asks for
    // it, and the only place in the README that names the address at all.
    let readme = std::fs::read_to_string(repository().join("README.md")).expect("read README.md");
    let named = readme.matches(&donation).count();
    assert_eq!(
        named, 1,
        "the README names the donation url {named} times; it carries the one badge \
         and nothing else",
    );
    let lines: Vec<&str> = readme.lines().collect();
    assert_eq!(lines.first().copied(), Some("# axiomd"));
    assert_eq!(
        lines.get(2).copied(),
        Some(
            format!(
                "[![Sponsor](https://img.shields.io/badge/sponsor-GitHub%20Sponsors-ea4aaa)]({donation})"
            )
            .as_str()
        ),
        "the sponsor badge is not the line under the README's title",
    );
}

/// The pictures a software centre shows are fetched from this repository over the
/// network, so nothing but this says whether they are there (issue #33).
///
/// The listing pointed at a `reading.png` that was never committed: the metainfo was
/// valid AppStream, the gate was green, and every visitor to the listing got a broken
/// image. What that costs is a URL away from what the file tree says, so the URL is
/// taken apart here and held to the tree — including the size each entry declares,
/// which a catalogue lays its page out with before it has fetched anything.
///
/// The other direction too: a picture nobody publishes is a picture nobody looks at
/// and nobody regenerates, so an unreferenced file under `data/screenshots` fails as
/// well.
#[test]
fn the_metainfo_publishes_pictures_this_repository_really_has() {
    let published = published_screenshots();
    assert!(
        published.len() >= 2,
        "a listing shows the app on a light desktop and on a dark one; this metainfo \
         publishes {} picture(s)",
        published.len(),
    );
    assert_eq!(
        published.iter().filter(|shot| shot.default).count(),
        1,
        "exactly one screenshot is the one a listing leads with",
    );

    let directory = repository().join("data/screenshots");
    let mut referenced = Vec::new();
    for shot in &published {
        assert!(
            !shot.caption.is_empty(),
            "the screenshot at {} has no caption to read under it",
            shot.url,
        );
        let path = shot.path();
        assert!(
            path.starts_with("data/screenshots/"),
            "{path} is published as a screenshot but is not one of the files under \
             data/screenshots",
        );

        let file = shot.file();
        let picture = gtk::gdk_pixbuf::Pixbuf::from_file(&file).unwrap_or_else(|error| {
            panic!("the listing publishes {path}, which is not a picture here: {error}")
        });
        assert_eq!(
            (picture.width(), picture.height()),
            shot.declared,
            "{path} is not the size the metainfo declares it to be",
        );
        referenced.push(file);
    }

    let mut unpublished: Vec<String> = std::fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("read {directory:?}: {error}"))
        .map(|entry| entry.expect("a file under data/screenshots").path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "png"))
        .filter(|path| !referenced.contains(path))
        .map(|path| path.display().to_string())
        .collect();
    unpublished.sort();
    assert!(
        unpublished.is_empty(),
        "these pictures are committed but published nowhere: {}",
        unpublished.join(", "),
    );
}

/// The pair is only a pair if the two are the light and the dark of the same view: a
/// software centre picks between them by the desktop the reader is on, so a dark entry
/// showing the light window is worse than no dark entry at all.
///
/// Asserted of the pixels rather than of the file names, because the name is exactly
/// what a regeneration that lost the theme would keep.
#[test]
fn the_picture_the_metainfo_calls_dark_is_the_dark_one() {
    let published = published_screenshots();
    let dark = published
        .iter()
        .find(|shot| shot.environment.contains("dark"))
        .expect("a listing on a dark desktop needs a screenshot marked as one");
    let light = published
        .iter()
        .find(|shot| !shot.environment.contains("dark"))
        .expect("a listing on a light desktop needs a screenshot that is not the dark one");

    let (dark, light) = (dark.file(), light.file());
    let (dim, bright) = (brightness(&dark), brightness(&light));

    assert!(
        bright > 0.7,
        "{} is published as the light picture and is {bright:.2} bright",
        light.display(),
    );
    assert!(
        dim < 0.3,
        "{} is published as the dark picture and is {dim:.2} bright",
        dark.display(),
    );
}

/// The step that turns an installed prefix into what a software centre reads, and the
/// step the flatpak build ends with: everything installed has to hold together well
/// enough for AppStream to compose a catalogue entry out of it.
///
/// It fails if the metainfo is unreadable, if the desktop entry it points at is
/// missing, or if the icon cannot be rendered — the three ways a package can install
/// successfully and still be a package nothing will show. `--components` makes a
/// dropped entry a failure rather than an empty success: composing with a filter that
/// matches nothing is an error.
#[test]
fn an_installed_prefix_composes_into_an_appstream_catalogue_entry() {
    let installed = Installed::new("compose");
    let out = Scratch::new("composed");

    let output = tool("appstreamcli", "sudo dnf install appstream")
        .arg("compose")
        .arg("--no-net")
        .arg("--prefix=/")
        .arg("--origin=axiomd")
        .arg(format!("--result-root={}", out.path.display()))
        .arg(format!(
            "--data-dir={}",
            out.path.join("catalogue").display()
        ))
        .arg(format!("--icons-dir={}", out.path.join("icons").display()))
        .arg(format!("--components={APP_ID}"))
        .arg("--print-report=full")
        .arg(installed.prefix())
        .output()
        .expect("run appstreamcli compose");

    assert!(
        output.status.success(),
        "the installed prefix does not compose into a catalogue entry:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// `cargo install` places a binary and nothing else. Everything else an installed
/// axiomd needs is placed by `scripts/install.sh`, and the one that bites hardest if
/// it is missing is the compiled settings schema: without it the first preference read
/// aborts the process, so a package that installs cleanly still cannot start.
#[test]
fn installing_leaves_everything_an_installed_axiomd_reads() {
    let installed = Installed::new("prefix");
    let prefix = installed.prefix();

    for file in [
        "bin/axiomd",
        &format!("share/applications/{APP_ID}.desktop"),
        &format!("share/metainfo/{APP_ID}.metainfo.xml"),
        &format!("share/glib-2.0/schemas/{APP_ID}.gschema.xml"),
        "share/glib-2.0/schemas/gschemas.compiled",
        &format!("share/icons/hicolor/scalable/apps/{APP_ID}.svg"),
        &format!("share/icons/hicolor/symbolic/apps/{APP_ID}-symbolic.svg"),
    ] {
        assert!(
            prefix.join(file).is_file(),
            "an installed axiomd has no {file}",
        );
    }

    // The compiled schema has to be the schema installed beside it, not a stale one:
    // this is the file the running application reads its preferences out of.
    let compiled = std::fs::read(prefix.join("share/glib-2.0/schemas/gschemas.compiled"))
        .expect("read the compiled schemas");
    let key = b"reading-width";
    assert!(
        compiled
            .windows(key.len())
            .any(|window| window == key.as_slice()),
        "the compiled schema does not contain axiomd's settings",
    );
}

/// The sandbox reaches the host read-only and no other way: `host:ro` is the one
/// filesystem grant the owner sanctioned (issue #23, 2026-08-03), so that the pictures
/// an author keeps beside a document are there when the document is opened from Files.
///
/// Pinned rather than merely asserted about: the manifest's `finish-args` have to add
/// up to exactly `build-aux/flatpak/permissions.pinned`, so widening the sandbox is a
/// failing test and not a diff nobody read. The check below is what makes the *next*
/// widening fail even if somebody moves the pin with it: `host` without the suffix is
/// write access to everything the reader has, and axiomd writes the one document it was
/// given.
#[test]
fn the_manifest_grants_exactly_the_pinned_permissions_and_no_writable_filesystem() {
    let mut granted = manifest_array("finish-args");
    let mut pinned = pinned_finish_args();
    granted.sort();
    pinned.sort();

    assert_eq!(
        granted, pinned,
        "the manifest's finish-args are no longer the pinned permission set.\n  \
         Widening the sandbox is a decision recorded in build-aux/flatpak/permissions.pinned,\n  \
         and `--filesystem=host:ro` is the whole of what was ruled (issue #23).",
    );

    let filesystems: Vec<&String> = granted
        .iter()
        .filter(|argument| argument.starts_with("--filesystem="))
        .collect();
    assert_eq!(
        filesystems,
        vec!["--filesystem=host:ro"],
        "the sandbox's filesystem access is `host:ro` and nothing else; anything more \
         is a decision for the project owner",
    );
}

/// The runtime is pinned, and pinned to the one the code's GTK and libadwaita feature
/// use is written against. Bumping it is one human-approved change that moves the
/// runtime and those pins together (issue #14), so this test exists to make a lone
/// runtime bump fail.
#[test]
fn the_manifest_pins_the_runtime_the_code_is_written_against() {
    assert_eq!(manifest_value("id"), APP_ID);
    assert_eq!(manifest_value("runtime"), "org.gnome.Platform");
    assert_eq!(manifest_value("runtime-version"), "49");
    assert_eq!(manifest_value("sdk"), "org.gnome.Sdk");
    assert_eq!(manifest_value("command"), "axiomd");
    assert_eq!(
        manifest_array("sdk-extensions"),
        vec!["org.freedesktop.Sdk.Extension.rust-stable".to_owned()],
        "the Rust toolchain comes from the SDK extension, whose branch the SDK itself \
         resolves to its freedesktop base",
    );
}

/// The two manifests, split at the one place they are allowed to differ.
///
/// `build-aux/flatpak/io.github.etf.axiomd.json` builds from a directory, which is what
/// a development machine and the gate want and what Flathub cannot take;
/// `io.github.etf.axiomd.release.json` is the same package built from a tag of the
/// public repository, which is what a submission is. Everything else about them — every
/// module, finish-arg, build-option, cleanup entry, the runtime and its version — has to
/// be the same package or the thing readers install is not the thing this project tests.
///
/// So the release manifest is not maintained; it is *held equal*. This reads both of
/// them with a real JSON parser rather than the string scanning the rest of this file
/// uses, because "equal in structure" is a claim about parsed documents and not about
/// bytes: a reordered key or a rewrapped array must not read as a difference, and a
/// moved module must. `python3` is the parser because this suite already insists on it
/// for the offline mirror below, and because a JSON crate would be a dependency the
/// application itself has no use for.
struct Split {
    /// The manifest with the axiomd module's `sources` removed, keys sorted, printed
    /// one way — so two of these compare as documents.
    everything_but_the_axiomd_sources: String,
    /// Those sources, printed the same way.
    axiomd_sources: String,
}

/// Where the two halves are cut apart in the reader's output, and in this test's.
const SPLIT_MARKER: &str = "--- the axiomd module's sources ---";

impl Split {
    fn of(manifest: &str) -> Split {
        let script = format!(
            "import json, sys\n\
             manifest = json.load(open(sys.argv[1]))\n\
             modules = [m for m in manifest['modules'] if isinstance(m, dict)]\n\
             axiomd = [m for m in modules if m.get('name') == 'axiomd']\n\
             if len(axiomd) != 1:\n\
             \x20   raise SystemExit('the manifest has no single axiomd module')\n\
             sources = axiomd[0].pop('sources')\n\
             print(json.dumps(manifest, sort_keys=True, indent=2))\n\
             print({SPLIT_MARKER:?})\n\
             print(json.dumps(sources, sort_keys=True, indent=2))\n"
        );
        let path = repository().join("build-aux/flatpak").join(manifest);
        assert!(
            path.is_file(),
            "{manifest} is missing. The submission manifest lives beside the development \
             one and is held equal to it by this test; see docs/RELEASE.md.",
        );
        let read = tool("python3", "sudo dnf install python3")
            .arg("-c")
            .arg(&script)
            .arg(&path)
            .output()
            .expect("run the manifest reader");
        assert!(
            read.status.success(),
            "{manifest} could not be read as a flatpak manifest:\n{}",
            String::from_utf8_lossy(&read.stderr),
        );
        let read = String::from_utf8(read.stdout).expect("the manifest reader's output");
        let (everything_else, sources) = read
            .split_once(SPLIT_MARKER)
            .expect("the manifest reader prints both halves");
        Split {
            everything_but_the_axiomd_sources: everything_else.trim().to_owned(),
            axiomd_sources: sources.trim().to_owned(),
        }
    }
}

/// The submission manifest is the development manifest, sources aside (issue #56).
///
/// This is the whole mechanism that keeps one manifest from drifting away from the
/// other: a runtime bump, a new module, a widened permission or a changed build command
/// lands in one file and fails here until it lands in both. Nothing regenerates the
/// release manifest — the fix is to make the change twice, which is why the difference
/// between them is kept to the four lines below and no comment is allowed to grow in
/// either that the other does not have.
#[test]
fn the_release_manifest_is_the_development_manifest_built_from_a_tag() {
    let development = Split::of("io.github.etf.axiomd.json");
    let release = Split::of("io.github.etf.axiomd.release.json");

    assert_eq!(
        release.everything_but_the_axiomd_sources, development.everything_but_the_axiomd_sources,
        "io.github.etf.axiomd.release.json is no longer the same package as \
         io.github.etf.axiomd.json. The two differ outside the axiomd module's sources, \
         which is the only place they may: make the change in both.",
    );
    assert_ne!(
        release.axiomd_sources, development.axiomd_sources,
        "the release manifest still builds from a directory. Flathub builds from a tag \
         of the public repository; see docs/RELEASE.md.",
    );
}

/// The token standing in for the commit a tag does not have yet.
///
/// The tag is derived — `v` and the workspace version — so it can be asserted here; the
/// commit it will point at cannot exist until the owner cuts the tag, and inventing one
/// would be worse than saying so. `docs/RELEASE.md` is where it gets filled in.
const UNRELEASED_COMMIT: &str = "TAG-COMMIT-SHA";

/// The submission manifest builds this repository, at this version's tag (issue #56).
///
/// Both halves are derived rather than written twice: the URL is the repository the
/// metainfo already publishes as its `vcs-browser`, so a project that moves cannot leave
/// a manifest pointing at where it used to be, and the tag is `v` and the workspace
/// version, so a version bump that forgot the manifest fails here rather than at
/// submission.
#[test]
fn the_release_manifest_names_this_repository_at_this_versions_tag() {
    let sources = Split::of("io.github.etf.axiomd.release.json").axiomd_sources;

    let commit = between(&sources, "\"commit\": \"", "\"");
    assert!(
        commit == UNRELEASED_COMMIT
            || (commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit())),
        "the release manifest's commit is {commit:?}, which is neither a git commit nor \
         the {UNRELEASED_COMMIT} that stands in for one until the tag is cut.",
    );

    let repository = between(&metainfo(), "<url type=\"vcs-browser\">", "</url>");
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        sources,
        format!(
            "[\n  {{\n    \"commit\": \"{commit}\",\n    \"tag\": \"v{version}\",\n    \"type\": \
             \"git\",\n    \"url\": \"{repository}.git\"\n  }},\n  \"cargo-sources.json\"\n]"
        ),
        "the release manifest does not build {repository} at v{version} with the committed \
         offline mirror beside it. The URL comes from the metainfo's vcs-browser and the \
         tag from the workspace version; see docs/RELEASE.md.",
    );
}

/// A tag that is already cut and a manifest pinned to something else is the one
/// mechanical mistake in `docs/RELEASE.md` that a reviewer cannot see: Flathub would
/// build a commit nobody meant to release, from a manifest that names the right version.
///
/// So when this checkout has the tag the release manifest names, the commit beside it has
/// to be the commit that tag points at. Before the tag is cut the commit is the
/// placeholder and there is nothing to compare — which is the state this repository is in
/// until the owner releases, and is why the assertion is written as the pairing rather
/// than as a demand that a sha be there.
#[test]
fn the_release_manifest_is_pinned_to_the_tag_it_names_once_that_tag_exists() {
    let sources = Split::of("io.github.etf.axiomd.release.json").axiomd_sources;
    let commit = between(&sources, "\"commit\": \"", "\"");
    let tag = between(&sources, "\"tag\": \"", "\"");
    if commit == UNRELEASED_COMMIT {
        return;
    }

    let tagged = Command::new("git")
        .arg("-C")
        .arg(repository())
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{tag}^{{commit}}"))
        .output()
        .expect("ask git what this repository's tags point at");
    let tagged = String::from_utf8_lossy(&tagged.stdout).trim().to_owned();
    if tagged.is_empty() {
        return;
    }

    assert_eq!(
        commit, tagged,
        "the release manifest pins {tag} to {commit}, but {tag} is {tagged} in this \
         repository. Flathub would build the wrong commit; see docs/RELEASE.md.",
    );
}

/// Every package `Cargo.lock` fetches from a registry, as `name version`.
///
/// Workspace members have no `source` of their own and are not among them: they arrive
/// with the repository rather than from crates.io.
fn locked_registry_packages() -> Vec<String> {
    let path = repository().join("Cargo.lock");
    let lock = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    lock.split("[[package]]")
        .skip(1)
        .filter(|package| package.contains("\nsource = \""))
        .map(|package| {
            format!(
                "{} {}",
                between(package, "\nname = \"", "\""),
                between(package, "\nversion = \"", "\""),
            )
        })
        .collect()
}

/// Every crate the committed offline mirror carries, as `name version`.
///
/// Read out of the download URL each archive entry names — `.../crates/<name>/<name>-<version>.crate`
/// — because that URL is what the build actually fetches, and a mirror that lists a
/// crate under one name and downloads another is the failure this is looking for.
fn mirrored_crates() -> Vec<String> {
    let path = repository().join("build-aux/flatpak/cargo-sources.json");
    let sources = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let prefix = "\"url\": \"https://static.crates.io/crates/";
    sources
        .split(prefix)
        .skip(1)
        .map(|entry| {
            let crate_path = &entry[..entry.find('"').expect("an unterminated url in the mirror")];
            let (name, file) = crate_path
                .split_once('/')
                .expect("a crate url naming its crate");
            let version = file
                .strip_prefix(&format!("{name}-"))
                .and_then(|version| version.strip_suffix(".crate"))
                .unwrap_or_else(|| panic!("{crate_path} is not <name>/<name>-<version>.crate"));
            format!("{name} {version}")
        })
        .collect()
}

/// The offline mirror carries the locked dependencies — all of them, and nothing else
/// (issue #56).
///
/// The build inside a flatpak has no network: every crate comes from
/// `build-aux/flatpak/cargo-sources.json`, which is generated from `Cargo.lock` and
/// committed beside it. A dependency change that did not regenerate it is a build that
/// fails on Flathub's builders, long after the change that caused it and with nothing on
/// this machine to say so.
///
/// The test below the generator (`the_offline_cargo_sources_are_the_lock_file_this_build_uses`)
/// asks a different question: it regenerates the mirror and compares bytes, so it also
/// catches a hand-edited one. It cannot catch a generator that drops packages, because
/// a mirror regenerated by that generator matches it. This one reads the two files
/// against each other and needs no generator at all.
#[test]
fn the_offline_mirror_carries_exactly_the_locked_dependencies() {
    let mut locked = locked_registry_packages();
    let mut mirrored = mirrored_crates();
    assert!(
        locked.len() > 100,
        "only {} locked dependencies were read out of Cargo.lock; this workspace has \
         hundreds, so the lock file was not understood",
        locked.len(),
    );
    locked.sort();
    mirrored.sort();

    let missing: Vec<&String> = locked.iter().filter(|p| !mirrored.contains(p)).collect();
    let stale: Vec<&String> = mirrored.iter().filter(|p| !locked.contains(p)).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "build-aux/flatpak/cargo-sources.json is out of step with Cargo.lock.\n  \
         locked but not mirrored (the build would fail offline): {missing:?}\n  \
         mirrored but not locked (the mirror is stale): {stale:?}\n  \
         Regenerate it:\n    build-aux/flatpak/cargo-sources.py Cargo.lock \
         -o build-aux/flatpak/cargo-sources.json",
    );
}

/// A flatpak build has no network, so every crate has to be a source the build
/// downloads beforehand. That mirror is generated from `Cargo.lock` and committed —
/// which means it goes stale the moment a dependency moves, and a stale mirror is a
/// build that fails with a missing crate long after the change that caused it.
#[test]
fn the_offline_cargo_sources_are_the_lock_file_this_build_uses() {
    let repository = repository();
    let generated = tool("python3", "sudo dnf install python3")
        .arg(repository.join("build-aux/flatpak/cargo-sources.py"))
        .arg(repository.join("Cargo.lock"))
        .output()
        .expect("run the cargo sources generator");
    assert!(
        generated.status.success(),
        "the cargo sources generator failed:\n{}",
        String::from_utf8_lossy(&generated.stderr),
    );

    let committed = std::fs::read(repository.join("build-aux/flatpak/cargo-sources.json"))
        .expect("read the committed cargo sources");

    assert!(
        generated.stdout == committed,
        "build-aux/flatpak/cargo-sources.json is not what Cargo.lock generates.\n  \
         Regenerate it:\n    build-aux/flatpak/cargo-sources.py Cargo.lock \
         -o build-aux/flatpak/cargo-sources.json",
    );
}

// ---------------------------------------------------------------------------
// The per-user install — the recommended way to run axiomd (issue #25).
//
// Every one of these runs `scripts/install.sh --user` against a home directory of the
// test's own, so the machine running the suite is never installed into and never
// uninstalled from, and two of them can run at once.
// ---------------------------------------------------------------------------

/// Exactly what a per-user install leaves in the reader's home: the files installed,
/// and the three caches the desktop reads *about* them.
const USER_INSTALL_LAYOUT: [&str; 9] = [
    ".local/bin/axiomd",
    ".local/share/applications/io.github.etf.axiomd.desktop",
    ".local/share/applications/mimeinfo.cache",
    ".local/share/glib-2.0/schemas/gschemas.compiled",
    ".local/share/glib-2.0/schemas/io.github.etf.axiomd.gschema.xml",
    ".local/share/icons/hicolor/icon-theme.cache",
    ".local/share/icons/hicolor/scalable/apps/io.github.etf.axiomd.svg",
    ".local/share/icons/hicolor/symbolic/apps/io.github.etf.axiomd-symbolic.svg",
    ".local/share/metainfo/io.github.etf.axiomd.metainfo.xml",
];

/// axiomd installed with `--user`, into a home directory of this test's own.
struct UserInstalled {
    home: Scratch,
    said: String,
}

impl UserInstalled {
    /// Installs into a home nothing else has touched, with the prefix's `bin` absent
    /// from the PATH the installer sees — the state a reader installing for the first
    /// time is usually in.
    fn new(label: &str) -> UserInstalled {
        UserInstalled::into_home(Scratch::new(label), false)
    }

    /// The same, for a reader who already has `~/.local/bin` on their PATH.
    fn with_bin_on_path(label: &str) -> UserInstalled {
        UserInstalled::into_home(Scratch::new(label), true)
    }

    fn into_home(home: Scratch, bin_on_path: bool) -> UserInstalled {
        let said = UserInstalled::run(
            &home,
            &["--user", "--binary", env!("CARGO_BIN_EXE_axiomd")],
            bin_on_path,
        );
        UserInstalled { home, said }
    }

    /// Takes the install back out, the way the reader who no longer wants it does.
    fn uninstall(&self) -> String {
        UserInstalled::run(&self.home, &["--uninstall", "--user"], false)
    }

    /// Runs the installer against this home and nothing else: the environment is
    /// cleared, so `--user` can only mean the home it is given, and a machine-wide
    /// `XDG_DATA_HOME` cannot quietly redirect it.
    fn run(home: &Scratch, arguments: &[&str], bin_on_path: bool) -> String {
        let path = std::env::var("PATH").expect("a PATH to find the packaging tools on");
        let path = match bin_on_path {
            true => format!("{}:{path}", home.path.join(".local/bin").display()),
            false => path,
        };

        let output = Command::new(repository().join("scripts/install.sh"))
            .env_clear()
            .env("PATH", path)
            .env("HOME", &home.path)
            .args(arguments)
            .output()
            .unwrap_or_else(|error| panic!("run scripts/install.sh {arguments:?}: {error}"));

        assert!(
            output.status.success(),
            "scripts/install.sh {arguments:?} failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).expect("the installer prints utf-8")
    }

    /// Where the installed axiomd runs from.
    fn prefix(&self) -> PathBuf {
        self.home.path.join(".local")
    }

    /// Every file under this home, named as the reader would name it — relative to the
    /// home, sorted, so the whole of an install is one comparison.
    fn files(&self) -> Vec<String> {
        let mut found = Vec::new();
        collect_files(&self.home.path, &self.home.path, &mut found);
        found.sort();
        found
    }

    /// Everything left under the prefix, directories as well as files: an uninstall
    /// that leaves a tree of empty directories in the reader's home has not quite taken
    /// itself back out.
    fn left_behind(&self) -> Vec<String> {
        let mut found = Vec::new();
        collect_entries(&self.prefix(), &self.prefix(), &mut found);
        found.sort();
        found
    }

    /// The keys GLib finds for `schema` when it looks at nothing but this home — the
    /// question an installed axiomd asks on its first preference read, asked of the
    /// installed prefix alone. Empty when GLib cannot find the schema at all.
    ///
    /// `XDG_DATA_HOME` is the home's own `share`, which is where a `--user` install
    /// puts things and where GLib looks for schemas (probed with GLib 2.86.5:
    /// `gsettings list-keys` finds a schema compiled under `XDG_DATA_HOME` with
    /// `XDG_DATA_DIRS` pointing nowhere). `XDG_DATA_DIRS` points at an empty directory
    /// so the system's own schemas — which on a developer's machine may well include
    /// an axiomd — cannot be what answers.
    fn keys_glib_finds(&self, schema: &str) -> Vec<String> {
        let nothing = Scratch::new("no-system-schemas");
        let output = tool("gsettings", "sudo dnf install glib2")
            .env_clear()
            .env("PATH", std::env::var("PATH").expect("a PATH"))
            .env("HOME", &self.home.path)
            .env("XDG_DATA_HOME", self.prefix().join("share"))
            .env("XDG_DATA_DIRS", &nothing.path)
            .args(["list-keys", schema])
            .output()
            .expect("run gsettings list-keys");

        if !output.status.success() {
            return Vec::new();
        }
        let mut keys: Vec<String> = String::from_utf8(output.stdout)
            .expect("gsettings prints utf-8")
            .lines()
            .map(str::to_owned)
            .collect();
        keys.sort();
        keys
    }
}

/// Every file under `directory`, relative to `root`.
fn collect_files(root: &Path, directory: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, found);
        } else {
            found.push(named_under(root, &path));
        }
    }
}

/// The same, counting the directories themselves.
fn collect_entries(root: &Path, directory: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        found.push(named_under(root, &path));
        if path.is_dir() {
            collect_entries(root, &path, found);
        }
    }
}

fn named_under(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .expect("a path under the root it was found in")
        .display()
        .to_string()
}

/// axiomd's settings schema, as it is in the repository — the source of both what an
/// installed prefix has to be able to answer and what it has to answer with.
fn declared_schema() -> String {
    std::fs::read_to_string(repository().join(format!("data/{APP_ID}.gschema.xml")))
        .expect("read axiomd's settings schema")
}

/// The keys axiomd's schema declares — the list the installed prefix has to be able to
/// answer with.
fn keys_the_schema_declares() -> Vec<String> {
    let schema = declared_schema();
    let mut keys: Vec<String> = schema
        .split("<key name=\"")
        .skip(1)
        .map(|key| {
            key.split('"')
                .next()
                .expect("a key name in the schema")
                .to_owned()
        })
        .collect();
    keys.sort();
    assert!(!keys.is_empty(), "axiomd's schema declares no keys at all");
    keys
}

/// What the schema says `key` is before the reader has ever changed it — read from the
/// schema rather than repeated here, so this is "what the installed settings say" and
/// not a number that has to be kept in step with them.
fn the_schema_default_for(key: &str) -> String {
    let schema = declared_schema();
    let declaration = schema
        .split_once(&format!("<key name=\"{key}\""))
        .unwrap_or_else(|| panic!("axiomd's schema has no {key}"))
        .1;
    let default = declaration
        .split_once("<default>")
        .expect("a key with no default")
        .1;
    default
        .split_once("</default>")
        .expect("an unterminated default")
        .0
        .trim()
        .to_owned()
}

/// Another application's files, already in the home a reader installs axiomd into.
///
/// The point of it: the desktop's caches are shared. Compiling schemas, rebuilding the
/// MIME cache and rebuilding the icon cache are all whole-directory operations, so an
/// uninstall that reaches for a directory rather than for its own files takes a
/// stranger's application with it.
struct Neighbour {
    files: Vec<String>,
}

impl Neighbour {
    const SCHEMA: &'static str = "io.example.neighbour";

    fn plant(home: &Path) -> Neighbour {
        let applications = home.join(".local/share/applications");
        let schemas = home.join(".local/share/glib-2.0/schemas");
        std::fs::create_dir_all(&applications).expect("create the neighbour's applications");
        std::fs::create_dir_all(&schemas).expect("create the neighbour's schemas");

        std::fs::write(
            applications.join(format!("{}.desktop", Self::SCHEMA)),
            "[Desktop Entry]\nType=Application\nName=Neighbour\nExec=neighbour %F\n\
             Terminal=false\nMimeType=text/x-neighbour;\n",
        )
        .expect("write the neighbour's desktop entry");
        std::fs::write(
            schemas.join(format!("{}.gschema.xml", Self::SCHEMA)),
            format!(
                "<schemalist>\n  <schema id=\"{}\" path=\"/io/example/neighbour/\">\n    \
                 <key name=\"borrowed-cup\" type=\"b\">\n      <default>true</default>\n    \
                 </key>\n  </schema>\n</schemalist>\n",
                Self::SCHEMA,
            ),
        )
        .expect("write the neighbour's schema");

        Neighbour {
            files: vec![
                format!(".local/share/applications/{}.desktop", Self::SCHEMA),
                ".local/share/applications/mimeinfo.cache".to_owned(),
                ".local/share/glib-2.0/schemas/gschemas.compiled".to_owned(),
                format!(".local/share/glib-2.0/schemas/{}.gschema.xml", Self::SCHEMA),
            ],
        }
    }

    /// What must still be there when axiomd has been uninstalled: the neighbour's own
    /// files, and the two caches that have to have been rebuilt around them.
    fn survivors(&self) -> Vec<String> {
        let mut files = self.files.clone();
        files.sort();
        files
    }
}

/// What a per-user install is, in the reader's own home: the binary, the four files the
/// desktop reads, and the three caches it reads them through — and not one thing
/// anywhere else.
#[test]
fn a_user_install_writes_the_whole_of_an_axiomd_into_the_home_it_is_given() {
    let installed = UserInstalled::new("layout");

    assert_eq!(
        installed.files(),
        USER_INSTALL_LAYOUT,
        "a per-user install is not the layout the desktop reads",
    );

    let binary = installed.prefix().join("bin/axiomd");
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&binary)
            .expect("the installed binary")
            .permissions(),
    );
    assert_eq!(
        mode & 0o111,
        0o111,
        "the installed axiomd is not something the reader can run",
    );
}

/// The preference read that aborts an axiomd with no schema, asked of the installed
/// prefix alone: GLib finds axiomd's schema under the home it was installed into, and
/// finds every key the application has.
///
/// This is the half of "preferences work" that the running application cannot prove on
/// a developer's machine — a copy built from this tree carries the schema its own build
/// compiled as a fallback, so it would start happily even from a prefix with none.
#[test]
fn the_settings_a_user_install_leaves_are_the_ones_glib_finds_under_that_home() {
    let installed = UserInstalled::new("schema");

    assert_eq!(
        installed.keys_glib_finds(APP_ID),
        keys_the_schema_declares(),
        "GLib does not find axiomd's settings under a per-user install, \
         so its first preference read would abort",
    );
}

/// The app grid's half: the entry a user install leaves starts the axiomd beside it
/// however the session's PATH is set — a per-user `bin` is on no PATH by default, and
/// an entry running a bare `axiomd` would be a launcher that does nothing.
#[test]
fn the_entry_a_user_install_leaves_starts_the_axiomd_beside_it() {
    let installed = UserInstalled::new("entry");
    let entry = installed
        .prefix()
        .join(format!("share/applications/{APP_ID}.desktop"));
    let text = std::fs::read_to_string(&entry).expect("read the installed desktop entry");

    let exec = text
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .expect("the installed entry has no Exec");
    let (command, _) = exec.split_once(' ').unwrap_or((exec, ""));
    assert_eq!(
        Path::new(command),
        installed.prefix().join("bin/axiomd"),
        "the installed entry does not start the installed axiomd",
    );
    assert!(
        Path::new(command).is_file(),
        "the installed entry starts something that is not there",
    );

    // Still an entry the desktop will read at all, after the installer has rewritten
    // it: `desktop-file-validate` is the authority on that, and it is silent when happy.
    let checked = tool(
        "desktop-file-validate",
        "sudo dnf install desktop-file-utils",
    )
    .arg(&entry)
    .output()
    .expect("run desktop-file-validate");
    let complaints = format!(
        "{}{}",
        String::from_utf8_lossy(&checked.stdout),
        String::from_utf8_lossy(&checked.stderr),
    );
    assert!(
        checked.status.success() && complaints.is_empty(),
        "desktop-file-validate is not happy with the installed entry:\n{complaints}",
    );

    // And an entry with a picture beside it: the name it gives its icon has to be an
    // icon the install put in the prefix's own theme, or the app grid draws nothing.
    let icon = text
        .lines()
        .find_map(|line| line.strip_prefix("Icon="))
        .expect("the installed entry names no icon");
    let drawn = installed
        .prefix()
        .join(format!("share/icons/hicolor/scalable/apps/{icon}.svg"));
    gtk::gdk_pixbuf::Pixbuf::from_file(&drawn).unwrap_or_else(|error| {
        panic!("the app grid has no icon to draw for the installed entry: {error}")
    });
}

/// UT-001 for a per-user install, as far as `docs/TESTING.md` category 2 goes: with
/// nothing installed but this, the desktop's own answer to "what opens Markdown" is
/// the axiomd in the reader's home.
///
/// Asked of that home alone — never of the session's own configuration, which the
/// suite must not depend on or change.
#[test]
fn the_desktop_opens_markdown_with_the_axiomd_a_user_install_left() {
    let installed = UserInstalled::new("mime");
    let elsewhere = Scratch::new("mime-config");
    let nothing = Scratch::new("no-system-applications");

    let output = tool("xdg-mime", "sudo dnf install xdg-utils")
        .env_clear()
        .env("PATH", std::env::var("PATH").expect("a PATH"))
        .env("HOME", &installed.home.path)
        .env("XDG_CURRENT_DESKTOP", "GNOME")
        .env("XDG_CONFIG_HOME", &elsewhere.path)
        .env("XDG_DATA_HOME", installed.prefix().join("share"))
        .env("XDG_DATA_DIRS", &nothing.path)
        .args(["query", "default", "text/markdown"])
        .output()
        .expect("run xdg-mime query default");

    let handler = String::from_utf8(output.stdout).expect("xdg-mime prints utf-8");
    assert_eq!(
        handler.trim(),
        format!("{APP_ID}.desktop"),
        "the desktop does not offer a per-user install for Markdown",
    );
}

/// The reader who runs `axiomd` in a terminal is told what to add, and the reader who
/// does not need to be told is not told anything.
#[test]
fn a_user_install_says_how_to_reach_axiomd_from_a_terminal_only_when_it_cannot_be() {
    let hinted = UserInstalled::new("path-hint");
    assert!(
        hinted
            .said
            .contains("export PATH=\"$HOME/.local/bin:$PATH\""),
        "an install into a prefix that is on no PATH did not say how to reach it:\n{}",
        hinted.said,
    );

    let quiet = UserInstalled::with_bin_on_path("path-quiet");
    assert!(
        !quiet.said.contains("PATH"),
        "an install into a prefix already on the PATH talked about the PATH anyway:\n{}",
        quiet.said,
    );
}

/// Uninstalling is the install undone: the home it was installed into is as empty as
/// it was before, caches and all.
#[test]
fn uninstalling_a_user_install_leaves_nothing_behind() {
    let installed = UserInstalled::new("uninstall");
    assert_eq!(installed.files(), USER_INSTALL_LAYOUT);

    installed.uninstall();

    assert_eq!(
        installed.left_behind(),
        Vec::<String>::new(),
        "uninstalling a per-user install left something behind",
    );
}

/// And it is *only* the install undone. The desktop's caches are shared, so the
/// dangerous way to write an uninstall is to reach for the directories rather than for
/// the files: this is the test that says a stranger's application is still installed,
/// still compiled and still the handler for its own documents afterwards.
#[test]
fn uninstalling_a_user_install_leaves_another_application_in_that_home_working() {
    let home = Scratch::new("uninstall-neighbour");
    let neighbour = Neighbour::plant(&home.path);
    let installed = UserInstalled::into_home(home, false);

    installed.uninstall();

    assert_eq!(
        installed.files(),
        neighbour.survivors(),
        "uninstalling axiomd did not leave the neighbouring application's home alone",
    );
    assert_eq!(
        installed.keys_glib_finds(Neighbour::SCHEMA),
        vec!["borrowed-cup".to_owned()],
        "uninstalling axiomd took the neighbour's settings out of the compiled schemas",
    );
    assert_eq!(
        installed.keys_glib_finds(APP_ID),
        Vec::<String>::new(),
        "axiomd's settings are still compiled into a home it was uninstalled from",
    );
}

/// The probe issue #25 asks for, in place of somebody installing axiomd and looking at
/// it: the copy a per-user install leaves is started from where it was installed, with
/// the prefix leading the data directories the desktop reads, and it opens a document
/// and offers the reader their preferences.
#[test]
fn the_axiomd_a_user_install_leaves_reads_a_document_and_offers_its_preferences() {
    let installed = UserInstalled::new("launch");
    let fixture = Fixture::new("user-install");
    let document = fixture.write("notes.md", "# Installed\n\nA paragraph.\n");

    let app = axiomd_e2e::launch_installed(&installed.prefix(), &document);

    assert_eq!(
        app.dom_text("h1"),
        "Installed",
        "the installed axiomd did not render the document it was opened with",
    );

    app.activate("app.preferences");
    assert_eq!(
        app.visible_dialog(),
        "Preferences",
        "the installed axiomd has no preferences to show",
    );
    assert_eq!(
        app.preference("Reading Width"),
        the_schema_default_for("reading-width"),
        "the installed axiomd is not reading its settings out of the schema it installed",
    );

    // And it is contained the way every launch of this harness is (issue #44): on the
    // compositor this test started, and on no session bus at all — a copy of axiomd that
    // could see the reader's own would have handed it this document instead of showing it.
    let where_it_is = app.whereabouts();
    assert!(
        where_it_is.display.starts_with(std::env::temp_dir()),
        "the installed axiomd is drawing on {}, which is not a compositor this test \
         started",
        where_it_is.display.display(),
    );
    assert_eq!(
        where_it_is.bus, None,
        "the installed axiomd registered on a session bus",
    );

    assert!(
        app.close().is_empty(),
        "the installed axiomd left something running",
    );
}

// ---------------------------------------------------------------------------
// The installed flatpak — probes, run by scripts/quality.d/40-flatpak.sh.
// ---------------------------------------------------------------------------

/// Fails with what to run rather than with a puzzling error, for anyone who runs one
/// of the probes below by hand without an installed flatpak.
fn installed_flatpak() {
    let installed = Command::new("flatpak")
        .args(["info", "--show-permissions", APP_ID])
        .output();
    let present = installed
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        present,
        "these probes drive the installed flatpak, and there is none installed.\n  \
         Build and install it, and run them, with:\n    ./scripts/quality.d/40-flatpak.sh",
    );
}

/// What the sandbox axiomd actually runs in is allowed to reach — read from the
/// installed application rather than from the manifest it was built from, because a
/// `flatpak override` on this machine would change one and not the other.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_sandbox_has_exactly_the_pinned_permissions() {
    installed_flatpak();

    let output = Command::new("flatpak")
        .args(["info", "--show-permissions", APP_ID])
        .output()
        .expect("run flatpak info --show-permissions");
    let shown = String::from_utf8(output.stdout).expect("flatpak prints utf-8");

    assert_eq!(
        permission_lines(&shown),
        pinned_permissions(),
        "the installed sandbox's permissions are not the pinned ones. \
         `flatpak info --show-permissions {APP_ID}` says:\n{shown}",
    );
    // And the rule the pin itself is held to, so that moving the pin is not enough to
    // grant the sandbox a way to write the reader's files: every filesystem axiomd is
    // given is read-only. `host:ro` is what the owner ruled (issue #23); `host` is not.
    for line in permission_lines(&shown) {
        let Some(filesystems) = line.strip_prefix("filesystems=") else {
            continue;
        };
        for granted in filesystems.split(';').filter(|value| !value.is_empty()) {
            assert!(
                granted.ends_with(":ro"),
                "the installed sandbox can write {granted}; axiomd writes the one \
                 document it was given and nothing else:\n{shown}",
            );
        }
    }
}

/// The probe `docs/TESTING.md` category 3 asks for, and the exit criterion of issue
/// #14: the packaged application, in its own sandbox, opens a document and renders it
/// — and a document full of remote images reaches the network only when the reader
/// presses one.
///
/// The counting is done by being the server (`support::Origin`), which is the only
/// honest way to assert an absence of requests. The origin listens on this machine's
/// loopback, which the sandbox shares because `--share=network` is what the placeholder
/// button needs; if that grant were ever used implicitly, this test sees it.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_renders_a_document_and_fetches_nothing_until_asked() {
    installed_flatpak();

    let origin = Origin::start();
    let fixture = Fixture::new("flatpak-sandbox");
    let document = fixture.write(
        "sandboxed.md",
        &format!(
            "# Sandboxed\n\nA paragraph.\n\n![a diagram]({})\n",
            origin.url("/diagram.png"),
        ),
    );

    let app = axiomd_e2e::launch_installed_flatpak(&document);

    assert_eq!(
        app.dom_text("h1"),
        "Sandboxed",
        "the packaged application did not render the document",
    );
    assert_eq!(
        app.dom("document.querySelectorAll('a.remote-image').length"),
        "1",
        "the remote image is not a placeholder card in the sandbox",
    );
    assert_eq!(
        origin.requests(),
        Vec::<String>::new(),
        "the sandboxed application reached the network without being asked",
    );

    app.click("a.remote-image");
    app.wait_until("document.querySelectorAll('img').length === 1");

    assert_eq!(
        origin.requests(),
        vec!["/diagram.png".to_owned()],
        "pressing the placeholder in the sandbox did not load the image the reader asked for",
    );
    assert_eq!(
        app.dom("document.querySelector('img').naturalWidth"),
        "40",
        "the image reached the page from inside the sandbox but never decoded",
    );

    // Last, because switching modes re-renders what everything above asserted about:
    // the controls the runtime has to draw, not only the document it renders. An icon
    // the sandbox's icon theme is missing is a missing-image glyph in the header, and
    // the reader inside the flatpak is the only one who would ever see it (issue #28).
    assert_eq!(
        app.mode_switch().icon,
        "document-edit-symbolic",
        "the packaged runtime has no icon for reading's face of the mode switch",
    );
    app.activate("win.mode");
    app.wait_until_mode("edit");
    assert_eq!(
        app.mode_switch().icon,
        "view-reveal-symbolic",
        "the packaged runtime has no icon for editing's face of the mode switch",
    );
}

/// Where the reader left off survives being closed and opened again *inside the
/// sandbox* (issue #51).
///
/// The store is written to `g_get_user_state_dir()`, which is one of the paths a
/// packaged application does not share with the host: a feature that worked on a
/// development build and silently forgot everything under flatpak would look exactly
/// like a feature that works. So this is asked of the installed package, with the whole
/// round trip inside it — a window reads a document to a section, closes, and a second
/// launch of the same package puts the reader back there.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_opens_a_document_where_the_reader_left_it() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-position");
    let preferences = Preferences::new("flatpak-position");
    let mut source = String::from("# Sandboxed\n\nThe opening words.\n\n");
    for chapter in 1..=6 {
        source.push_str(&format!("## Chapter {chapter}\n\n"));
        for paragraph in 1..=12 {
            source.push_str(&format!(
                "Chapter {chapter}, paragraph {paragraph}: a line of prose long enough \
                 to take up room on the page it is read on.\n\n"
            ));
        }
    }
    let document = fixture.write("sandboxed.md", &source);

    let at_the_section = "Math.round(Array.from(document.querySelectorAll('h2')) \
         .find(heading => heading.textContent === 'Chapter 3').getBoundingClientRect().top)";
    let scrolled = "Math.round(document.scrollingElement.scrollTop)";

    let reading = axiomd_e2e::launch_installed_flatpak_with(&document, &preferences);
    assert_eq!(
        reading.dom(scrolled),
        "0",
        "the packaged application did not open a fresh document at the top",
    );
    reading.press("Chapter 3");
    reading.wait_for("the document to arrive at the section", || {
        reading
            .dom(at_the_section)
            .parse::<i32>()
            .is_ok_and(|top| top.abs() <= 4)
    });
    reading.close_window();
    reading.wait_until_windows(0);
    assert!(
        reading.close().is_empty(),
        "the sandboxed launch left something running",
    );

    let again = axiomd_e2e::launch_installed_flatpak_with(&document, &preferences);
    assert_eq!(
        again.dom_text("h1"),
        "Sandboxed",
        "the second sandboxed launch is not showing the document",
    );
    let top: i32 = again
        .dom(at_the_section)
        .parse()
        .expect("where the section is on screen");
    assert!(
        top.abs() <= 4,
        "the packaged application forgot where the reader was: Chapter 3 is {top}px \
         from the top of the page",
    );
    assert!(
        again.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// The defect issue #22 reports: a document double-clicked in Files reaches a packaged
/// axiomd through the document portal, and it has to *render* — not be shown as its own
/// source.
///
/// Nothing about the route is faked. `--file-forwarding` is the flag the exported
/// desktop entry carries, so flatpak exports the document to the portal itself and the
/// application is launched with the fuse path it answers with, and the folder the
/// document is in is handed to the sandbox by nobody. What is asserted is what the
/// reader sees: rendered elements, and not one character of Markdown syntax left in the
/// page.
///
/// Two names, because the portal keeps the one the reader's file has (probed on flatpak
/// 1.16.2: forwarding `article.medium.md` arrives as
/// `/run/user/1000/doc/78e9eb22/article.medium.md`). The everyday name is the reported
/// case; the name with no extension at all is the one that would catch a build deciding
/// how to show a document from the shape of its path, which is what the report suspected.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_renders_a_document_opened_through_the_document_portal() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-portal");
    for name in ["article.medium.md", "article"] {
        let document = fixture.write(
            name,
            "# Through the portal\n\n## A section\n\nA paragraph with **bold**.\n",
        );

        // The portal is the route only while it is the *only* route: flatpak forwards
        // a file through the document portal when the sandbox cannot already reach it,
        // and since `host:ro` that turns on where the document is kept (issue #23,
        // RFC-001 Q5). This fixture is under `/tmp`, which a sandbox has its own of and
        // `host` does not carry — asserted rather than trusted, because a fixture moved
        // into the reader's home would leave this test passing and testing nothing.
        let reachable = in_the_sandbox(&format!("cat {}", document.display()));
        assert!(
            !reachable.status.success(),
            "the sandbox can read {} without the portal, so this test is no longer \
             about the portal",
            document.display(),
        );

        let app = axiomd_e2e::launch_installed_flatpak_from_the_desktop(&document);

        assert_eq!(
            app.window_title(),
            name,
            "the portal did not hand the sandbox the document the reader chose",
        );
        assert_eq!(
            app.mode(),
            "read",
            "{name} opened through the portal did not open in read mode",
        );
        assert_eq!(
            app.dom_text("h1"),
            "Through the portal",
            "{name} opened through the portal was not rendered",
        );
        assert_eq!(
            app.dom_text("h2"),
            "A section",
            "{name} opened through the portal was not rendered",
        );
        assert_eq!(
            app.dom("document.querySelectorAll('strong').length"),
            "1",
            "{name} opened through the portal was not rendered",
        );
        assert!(
            !app.dom("document.body.textContent").contains('#'),
            "{name} opened through the portal is showing its own Markdown source",
        );

        // Issue #24: the window said `/run/user/1000/doc/d8ded700` about a document the
        // reader keeps somewhere else entirely. The whole of the resolution runs here —
        // a sandboxed axiomd, a document it can only reach by the portal's fuse path,
        // and the desktop asked over the session bus — and what it must produce is the
        // folder this test wrote the file into.
        let header = app.header();
        assert_eq!(
            header.title, name,
            "the header is not naming the document the reader opened",
        );
        assert_eq!(
            header.where_it_lives,
            document
                .parent()
                .expect("the document has a folder")
                .display()
                .to_string(),
            "the sandbox did not resolve the portal's document back to the reader's \
             own folder",
        );
        assert_eq!(
            header.in_full,
            document.display().to_string(),
            "hovering the title does not give the reader their own path in full",
        );
        for said in [&header.title, &header.where_it_lives, &header.in_full] {
            assert!(
                !said.contains("/run/user") && !said.contains("/doc/"),
                "the window is showing the reader a portal path: {said:?}",
            );
        }

        assert!(
            app.close().is_empty(),
            "the sandboxed launch left something running",
        );
    }
}

/// Runs `script` in the installed sandbox and answers with what it did.
///
/// Nothing is granted for the occasion: no `--filesystem`, no socket, no environment —
/// what this shell can reach is exactly what the packaged axiomd can reach, which is
/// the only reason its answer is worth anything. The shell is the runtime's own:
/// org.gnome.Platform//49 has an `sh` and `--command=sh` runs it (probed 2026-08-04).
fn in_the_sandbox(script: &str) -> std::process::Output {
    axiomd_e2e::in_the_installed_sandbox(script)
}

/// Issue #23, and the scenario the owner met the flatpak with: a document kept among
/// the reader's own files with a picture beside it, opened the way Files opens it, and
/// the picture is *there*.
///
/// Nothing about the route is arranged. The launch is the one the exported desktop
/// entry makes — `--file-forwarding`, the flag a double-click in Files goes through —
/// and what the sandbox is handed is whatever flatpak decides to hand it: since
/// `host:ro` that is the document's own host path rather than a portal one, because
/// flatpak forwards through the document portal only what the sandbox cannot already
/// reach (probed; RFC-001 Q5). The folder the document is in is granted by nobody: this
/// launch grants only the harness's own directory, and the sandbox reads the reader's
/// files because the *package* carries `--filesystem=host:ro`. That is the whole of
/// what makes the picture arrive.
///
/// The second picture is the other half of the ruling. `host:ro` let axiomd read
/// everything the reader can read; it did not let a *document* reach past its own
/// folder. `elsewhere/secret.png` is a real file, and this test proves the sandbox can
/// read it before asserting that the document cannot.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_shows_the_picture_kept_beside_the_document() {
    installed_flatpak();

    let kept = Scratch::in_the_readers_own_files("beside");
    let beside = kept.write("article/diagram.png", support::png());
    let outside = kept.write("elsewhere/secret.png", support::png());
    let document = kept.write(
        "article/article.md",
        "# Beside\n\n![a diagram](diagram.png)\n\n![somewhere else](../elsewhere/secret.png)\n",
    );

    let reachable = in_the_sandbox(&format!("cat {}", outside.display()));
    assert!(
        reachable.status.success() && reachable.stdout == support::png(),
        "the sandbox cannot read {}, so what this test asserts about the document \
         reaching it would prove nothing",
        outside.display(),
    );

    let app = axiomd_e2e::launch_installed_flatpak_from_the_desktop(&document);

    // `complete` is true whether a picture decoded or failed to, so waiting on it is
    // what makes the sizes below the answer rather than a race (`links.rs`).
    app.wait_until(
        "document.querySelectorAll('img').length === 2 && \
         [...document.querySelectorAll('img')].every(picture => picture.complete)",
    );

    assert_eq!(
        app.dom("document.querySelectorAll('img')[0].naturalWidth"),
        "40",
        "the picture the author kept beside the document is broken in the package — \
         the whole of issue #23",
    );
    assert_eq!(
        app.dom("document.querySelectorAll('img')[1].naturalWidth"),
        "0",
        "a document reached a file outside its own folder; `host:ro` is what the \
         sandbox may read, never what a document may name",
    );
    assert_eq!(
        std::fs::read(&beside).expect("read the picture back"),
        support::png(),
        "showing the picture changed it",
    );

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// The other half of the ruling, asked of the sandbox rather than read off a permission
/// listing: `host:ro` is read capability and nothing more.
///
/// A listing that says `host:ro` is a string. What it has to mean is that the reader's
/// files can be read and cannot be changed, and that is asserted on the files
/// themselves — through a shell with exactly the package's own permissions, so what it
/// may do is what axiomd may do.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_sandbox_reads_the_readers_files_and_writes_none_of_them() {
    installed_flatpak();

    let kept = Scratch::in_the_readers_own_files("read-only");
    let beside = kept.write("beside.md", "# Beside\n");

    let read = in_the_sandbox(&format!("cat {}", beside.display()));
    assert!(
        read.status.success() && read.stdout == b"# Beside\n",
        "the sandbox cannot read the reader's own files, which is what the owner \
         ruled it may do (issue #23): {}",
        String::from_utf8_lossy(&read.stderr),
    );

    // Over a file the reader has, and beside it: the two ways a write would land
    // somewhere no portal ever granted.
    for scribbling in [
        format!("echo scribbled >> {}", beside.display()),
        format!("echo scribbled > {}/invented.md", kept.path.display()),
    ] {
        let refused = in_the_sandbox(&scribbling);
        assert!(
            !refused.status.success(),
            "the sandbox wrote the reader's files: `{scribbling}` succeeded",
        );
    }
    assert_eq!(
        std::fs::read_to_string(&beside).expect("read the file back"),
        "# Beside\n",
        "the sandbox changed a file beside the document",
    );
    assert!(
        !kept.path.join("invented.md").exists(),
        "the sandbox left a file of its own among the reader's",
    );
}

/// What a reader meets when the document they opened is one the package may read and
/// not write — which, since `host:ro`, is every document Files hands a packaged axiomd
/// from the reader's own home.
///
/// Probed on flatpak 1.16.6, 2026-08-04: `--file-forwarding` — the flag the exported
/// desktop entry carries — puts a file in the document portal *only when the sandbox
/// cannot already reach it*. Before `host:ro` that was every document, and the fuse
/// path the portal answered with was writable; now a document under the reader's home
/// arrives as its own host path, and that path is read-only. A document under `/tmp`,
/// which `host` does not carry, still arrives through the portal.
///
/// So Ctrl+S on a document opened from Files cannot reach the file, and what this pins
/// is that it fails the way this project requires a failure to look (invariant 12): the
/// reader is told where they are looking, their work is still in front of them, and the
/// file is untouched — no dialog, and nothing half-written. **Whether that is where the
/// story ends is an open question for the owner: RFC-001 Q5.** Settling it will change
/// this test, which is the point of writing it down.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn a_save_the_package_cannot_make_is_said_inline_and_costs_the_reader_nothing() {
    installed_flatpak();

    let kept = Scratch::in_the_readers_own_files("unwritable");
    let document = kept.write("article.md", "# Kept\n\nA paragraph.\n");

    let app = axiomd_e2e::launch_installed_flatpak_from_the_desktop(&document);
    app.activate("win.mode");
    app.wait_until_mode("edit");
    app.type_text("Edited in the sandbox.\n\n");
    app.activate("win.save");

    let said = app.wait_for_banner("article.md");
    assert!(
        said.contains("Could not save article.md"),
        "the reader was not told their document did not reach the file: {said:?}",
    );
    assert_eq!(
        std::fs::read_to_string(&document).expect("read the document back"),
        "# Kept\n\nA paragraph.\n",
        "the file changed although the save failed",
    );
    let mut left_behind: Vec<String> = std::fs::read_dir(&kept.path)
        .expect("read the folder back")
        .map(|entry| entry.expect("a file in the folder").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    left_behind.sort();
    assert_eq!(
        left_behind,
        vec!["article.md".to_owned()],
        "a failed save left something of its own beside the reader's document",
    );
    assert_eq!(
        app.window_title(),
        "• article.md",
        "the window says the document is saved when it is not",
    );

    // And the work itself is still in hand: the reader can go on reading what they
    // typed, and take it somewhere writable with Save As.
    app.activate("win.mode");
    app.wait_until_mode("read");
    app.wait_until("document.body.textContent.includes('Edited in the sandbox.')");

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// The mechanism issue #24 rests on, asked of the desktop's own document portal rather
/// than described: a document exported to the portal resolves back to the path the
/// reader keeps it at.
///
/// `flatpak document-export` puts a real file into the portal exactly as opening it
/// from Files does, and prints the fuse path the portal answers with. What is asserted
/// is that `Home` turns that path back into the one this test wrote — through
/// `org.freedesktop.portal.Documents.GetHostPaths`, over the session bus, with nothing
/// mocked and nothing assumed about the shape of the answer.
///
/// It is a probe rather than an ordinary test because it needs the desktop it is
/// probing: a document portal on the session bus, and `flatpak` to put something in it.
/// `scripts/quality.d/40-flatpak.sh` is where that is guaranteed.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_document_portal_says_where_a_forwarded_document_really_lives() {
    use axiomd_doc::Home;

    let fixture = Fixture::new("portal-host-path");
    let document = fixture.write("article.medium.md", "# Through the portal\n");
    let exported = Exported::of(&document);

    assert!(
        exported.fuse.starts_with("/run/user/"),
        "the portal did not answer with a path of its own, so this probe proves \
         nothing: {:?}",
        exported.fuse,
    );

    let home = Home::of(&exported.fuse);

    assert_eq!(
        home.path(),
        exported.fuse,
        "the path axiomd has to open the document by was lost",
    );
    assert_eq!(
        home.full(),
        document.display().to_string(),
        "the portal's document was not resolved back to the reader's own file",
    );
    assert_eq!(
        home.folder(),
        document.parent(),
        "a picture beside the document would resolve against the portal's folder",
    );
    for said in [home.shown(), home.full()] {
        assert!(
            !said.contains("/run/user"),
            "a window would show the reader a portal path: {said:?}",
        );
    }
}

/// A file put into the document portal for as long as one test needs it, and taken out
/// again afterwards — the portal's registry outlives the process, and a suite that grew
/// it every run would be leaving the reader's desktop worse than it found it.
struct Exported {
    fuse: PathBuf,
    document: PathBuf,
}

impl Exported {
    fn of(document: &Path) -> Exported {
        let exported = tool("flatpak", "sudo dnf install flatpak")
            .args(["document-export", "--app"])
            .arg(APP_ID)
            .arg(document)
            .output()
            .expect("run flatpak document-export");
        assert!(
            exported.status.success(),
            "flatpak document-export refused {document:?}: {}",
            String::from_utf8_lossy(&exported.stderr),
        );
        Exported {
            fuse: PathBuf::from(
                String::from_utf8(exported.stdout)
                    .expect("flatpak prints utf-8")
                    .trim(),
            ),
            document: document.to_path_buf(),
        }
    }
}

impl Drop for Exported {
    fn drop(&mut self) {
        let _ = Command::new("flatpak")
            .arg("document-unexport")
            .arg(&self.document)
            .status();
    }
}

/// A document read in the packaged application is in the desktop's recent documents,
/// under the path the reader keeps it at (issue #52).
///
/// Asked of the package because both halves of the answer are things a development
/// build cannot show. The list lives under `g_get_user_data_dir()`, which inside the
/// sandbox is the package's own directory rather than the host's — a feature that fed
/// the desktop on a development build and fed nothing under flatpak would look exactly
/// like a feature that works. And the document arrives here through the **document
/// portal**, as a `/run/user/<uid>/doc/<id>/…` path that the desktop mints afresh for
/// every open: an entry spelled with it would name nothing at all by the time the
/// reader pressed it, so what has to be registered is the host path the portal answers
/// `GetHostPaths` with (`axiomd-doc`).
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_registers_the_host_path_with_the_desktop() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-recent");
    let document = fixture.write("notes.md", "# Sandboxed\n\nA paragraph.\n");

    // The portal is the route only while it is the *only* route (see the portal
    // rendering probe above): a fixture the sandbox could reach by itself would leave
    // this test passing while asserting nothing about portal paths.
    let reachable = in_the_sandbox(&format!("cat {}", document.display()));
    assert!(
        !reachable.status.success(),
        "the sandbox can read {} without the portal, so this test is no longer about \
         the path the desktop is given",
        document.display(),
    );

    let app = axiomd_e2e::launch_installed_flatpak_from_the_desktop(&document);

    let entry = app.wait_until_recent(&document);
    assert_eq!(
        entry.kind, "text/markdown",
        "the packaged application told the desktop its document is something else",
    );
    assert!(
        entry.applications.iter().any(|name| name == APP_ID),
        "nothing registered the document, so Open With has nothing to offer for it: {:?}",
        entry.applications,
    );
    assert!(
        !app.recent_documents()
            .iter()
            .any(|entry| entry.document.starts_with("/run/user")),
        "the packaged application registered the portal's own path, which names nothing \
         the next time the reader opens the document: {:?}",
        app.recent_documents(),
    );

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// UT-001 for the packaged application, as far as the boundary in `docs/TESTING.md`
/// category 2 goes: with the flatpak installed, the desktop's own answer to "what
/// opens Markdown" is axiomd.
///
/// Asked of the flatpak installation's exported entries alone, never of the session's
/// own configuration: the suite must not depend on — or change — what the machine
/// running it opens Markdown with.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_is_what_the_desktop_opens_markdown_with() {
    installed_flatpak();

    let exports = dirs_flatpak_exports();
    let home = Scratch::new("mime-home");
    std::fs::create_dir_all(home.path.join("config")).expect("create a scratch config home");
    std::fs::create_dir_all(home.path.join("data")).expect("create a scratch data home");

    let output = tool("xdg-mime", "sudo dnf install xdg-utils")
        .env_clear()
        .env("PATH", std::env::var("PATH").expect("a PATH"))
        .env("HOME", &home.path)
        .env("XDG_CURRENT_DESKTOP", "GNOME")
        .env("XDG_CONFIG_HOME", home.path.join("config"))
        .env("XDG_DATA_HOME", home.path.join("data"))
        .env("XDG_DATA_DIRS", &exports)
        .args(["query", "default", "text/markdown"])
        .output()
        .expect("run xdg-mime query default");

    let handler = String::from_utf8(output.stdout).expect("xdg-mime prints utf-8");
    assert_eq!(
        handler.trim(),
        format!("{APP_ID}.desktop"),
        "the desktop does not offer the installed flatpak for Markdown; \
         it was asked about {exports}",
    );
}

/// Where a user installation exports the desktop entries and MIME associations of the
/// applications installed into it.
fn dirs_flatpak_exports() -> String {
    let data_home = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| {
        format!(
            "{}/.local/share",
            std::env::var("HOME").expect("a home directory"),
        )
    });
    format!("{data_home}/flatpak/exports/share")
}

// ---------------------------------------------------------------------------
// The papercuts a flatpak is expected to have, proven absent (issue #57).
//
// The reader's fonts, the desktop's light and dark, and a command line typed in a
// terminal: three things that work without anybody arranging them on a native build and
// that a sandbox is where they quietly stop working. Each is asked of the *installed*
// package, in the same `#[ignore]` + `40-flatpak.sh` pattern as the probes above, and
// each is arranged so that the sandbox is the only thing that could make it work.
//
// What the sandbox is proven to do — these and everything above — is written down for
// the Flathub review in `docs/RELEASE.md`.
// ---------------------------------------------------------------------------

/// A font family no runtime has, because this suite invents it: the face planted among
/// the reader's own fonts is a copy of one the host has, renamed to this.
///
/// Invented rather than borrowed so that an answer naming it can only have come from the
/// planted file. A family the runtime happens to carry would leave a probe passing
/// whether or not a single host font reached the sandbox.
const PROBE_FACE: &str = "Axiomd Probe Face";

/// A real, working font under the name above — one of the host's own, with its name
/// table rewritten.
///
/// Cut from a font rather than built from nothing because it has to be a font the
/// sandbox can *lay text out with*, not merely one fontconfig will list: the second
/// probe below measures text in it.
fn probe_face() -> Vec<u8> {
    let base = a_scalable_font_the_host_has();
    let font =
        std::fs::read(&base).unwrap_or_else(|error| panic!("read {}: {error}", base.display()));
    renamed(&font, PROBE_FACE)
}

/// A font file on this machine that can be renamed: an sfnt with outlines and one set of
/// names, rather than a collection or a variable font whose named instances live in the
/// name table this rewrites.
fn a_scalable_font_the_host_has() -> PathBuf {
    let mut tried = Vec::new();
    for pattern in ["sans-serif", "serif", "DejaVu Sans", "Liberation Sans"] {
        let found = tool("fc-match", "sudo dnf install fontconfig")
            .args(["--format=%{file}", pattern])
            .output()
            .expect("run fc-match");
        let path = PathBuf::from(String::from_utf8_lossy(&found.stdout).trim().to_owned());
        if path.as_os_str().is_empty() {
            continue;
        }
        let font = std::fs::read(&path).unwrap_or_default();
        match unsuitable(&font) {
            None => return path,
            Some(why) => tried.push(format!("{} ({why})", path.display())),
        }
    }
    panic!(
        "this machine has no font this probe can cut a face from; it tried:\n  {}",
        tried.join("\n  "),
    );
}

/// Why `font` cannot have its names rewritten, or `None` when it can.
fn unsuitable(font: &[u8]) -> Option<String> {
    if font.len() < 12 {
        return Some("not a font".to_owned());
    }
    let kind = &font[..4];
    if kind != b"\x00\x01\x00\x00" && kind != b"OTTO" {
        return Some(format!(
            "{} is not a single sfnt",
            String::from_utf8_lossy(kind)
        ));
    }
    let tables = read_u16(font, 4) as usize;
    if 12 + tables * 16 > font.len() {
        return Some("a truncated table directory".to_owned());
    }
    let named =
        |tag: &[u8]| (0..tables).any(|index| &font[12 + index * 16..16 + index * 16] == tag);
    if named(b"fvar") {
        return Some(
            "a variable font, whose instances are named in the table this rewrites".to_owned(),
        );
    }
    (!named(b"name")).then(|| "no name table".to_owned())
}

fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// `font` with every name in it replaced by `family` — the same outlines, the same
/// metrics, under a name nothing else on the machine answers to.
///
/// The whole of the edit is the `name` table, which is where fontconfig and FreeType read
/// a family from (`FcFreeTypeQuery`). The file is written out afresh around it because
/// the new table is a different size: every other table's bytes are copied unchanged, the
/// directory is rewritten with the offsets they landed at, and each entry's checksum is
/// recomputed. `head`'s `checkSumAdjustment` is left as it was — FreeType does not verify
/// it, and the probes below are what say whether this font really loads.
fn renamed(font: &[u8], family: &str) -> Vec<u8> {
    assert!(unsuitable(font).is_none(), "this font cannot be renamed");
    let tables = read_u16(font, 4) as usize;
    let names = name_table(family);

    // Every table, in the order the file already keeps them, so the copy is laid out
    // like the original.
    let mut entries: Vec<(usize, [u8; 4], usize, usize)> = (0..tables)
        .map(|index| {
            let at = 12 + index * 16;
            let mut tag = [0u8; 4];
            tag.copy_from_slice(&font[at..at + 4]);
            (
                index,
                tag,
                read_u32(font, at + 8) as usize,
                read_u32(font, at + 12) as usize,
            )
        })
        .collect();
    entries.sort_by_key(|(_, _, offset, _)| *offset);

    let start = 12 + tables * 16;
    let mut body: Vec<u8> = Vec::new();
    let mut placed = vec![(0usize, 0usize); tables];
    for (index, tag, offset, length) in &entries {
        while !(start + body.len()).is_multiple_of(4) {
            body.push(0);
        }
        let data: &[u8] = match tag {
            b"name" => &names,
            _ => font.get(*offset..*offset + *length).unwrap_or_else(|| {
                panic!(
                    "the font's {} table runs past its end",
                    String::from_utf8_lossy(tag)
                )
            }),
        };
        placed[*index] = (start + body.len(), data.len());
        body.extend_from_slice(data);
    }

    let mut out = font[..start].to_vec();
    for (index, (offset, length)) in placed.iter().enumerate() {
        let at = 12 + index * 16;
        let data = &body[offset - start..offset - start + length];
        out[at + 4..at + 8].copy_from_slice(&checksum(data).to_be_bytes());
        out[at + 8..at + 12].copy_from_slice(&(*offset as u32).to_be_bytes());
        out[at + 12..at + 16].copy_from_slice(&(*length as u32).to_be_bytes());
    }
    out.extend_from_slice(&body);
    out
}

/// An sfnt table checksum: the table's bytes read as big-endian words, zero-padded to a
/// whole number of them, added up and allowed to wrap.
fn checksum(data: &[u8]) -> u32 {
    let mut padded = data.to_vec();
    while !padded.len().is_multiple_of(4) {
        padded.push(0);
    }
    padded
        .as_chunks::<4>()
        .0
        .iter()
        .fold(0u32, |total, word| total.wrapping_add(read_u32(word, 0)))
}

/// A format-0 `name` table saying `family` and nothing else, in both encodings a font is
/// read by: Macintosh Roman and Windows Unicode.
fn name_table(family: &str) -> Vec<u8> {
    let postscript: String = family
        .chars()
        .filter(|letter| !letter.is_whitespace())
        .collect();
    // Family, subfamily, unique identifier, full name, PostScript name — the five a
    // font is identified by, and the set FreeType reads a family out of.
    let said = |id: u16| match id {
        2 => "Regular".to_owned(),
        6 => postscript.clone(),
        _ => family.to_owned(),
    };

    // Sorted by platform, encoding, language and name, which is what the format asks for.
    let mut records: Vec<(u16, u16, u16, u16, Vec<u8>)> = Vec::new();
    for id in [1u16, 2, 3, 4, 6] {
        records.push((1, 0, 0, id, said(id).into_bytes()));
    }
    for id in [1u16, 2, 3, 4, 6] {
        records.push((
            3,
            1,
            0x0409,
            id,
            said(id).encode_utf16().flat_map(u16::to_be_bytes).collect(),
        ));
    }

    let count = records.len();
    let strings_at = 6 + count * 12;
    let mut table: Vec<u8> = Vec::new();
    table.extend_from_slice(&0u16.to_be_bytes());
    table.extend_from_slice(&(count as u16).to_be_bytes());
    table.extend_from_slice(&(strings_at as u16).to_be_bytes());
    let mut strings: Vec<u8> = Vec::new();
    for (platform, encoding, language, id, text) in &records {
        for value in [
            *platform,
            *encoding,
            *language,
            *id,
            text.len() as u16,
            strings.len() as u16,
        ] {
            table.extend_from_slice(&value.to_be_bytes());
        }
        strings.extend_from_slice(text);
    }
    table.extend_from_slice(&strings);
    table
}

/// Fonts (1 of 2): a font the reader keeps in their own home is a font the packaged
/// application's fontconfig finds — through flatpak's own binding of the host's font
/// directories, which no permission in `permissions.pinned` grants and which this suite
/// exists not to take on trust.
///
/// The face is planted where a reader's fonts live and nowhere else: inside the world
/// this launch's home is, which the sandbox reaches by no filesystem grant at all. The
/// only route from there to `fc-match` inside the package is `/run/host/user-fonts`,
/// which flatpak binds by itself (probed 2026-09-07: `/run/host/font-dirs.xml` remaps
/// the user font directory of the home flatpak was started with).
///
/// Red before green, in the test: the runtime is asked about the face before there is
/// one, and has to answer with something else.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_sandbox_finds_the_fonts_the_reader_keeps_on_the_host() {
    installed_flatpak();

    let desktop = Preferences::new("flatpak-fonts");

    let without = desktop.font_resolved_in_the_sandbox(PROBE_FACE);
    assert_ne!(
        without, PROBE_FACE,
        "the runtime already answers to {PROBE_FACE:?}, so finding it later would \
         prove nothing about the reader's own fonts",
    );

    desktop.install_font("axiomd-probe-face.ttf", &probe_face());

    assert_eq!(
        desktop.font_resolved_in_the_sandbox(PROBE_FACE),
        PROBE_FACE,
        "the packaged application cannot see the fonts the reader installed: fontconfig \
         inside the sandbox falls back to {without:?}",
    );
}

/// Fonts (2 of 2): and the webview lays a document out in it.
///
/// fontconfig listing a file is not the same as the reader seeing their font. What is
/// asserted here is the width of text the *packaged WebKit* laid out: sixteen `i`s and
/// sixteen `M`s, in the planted face with `monospace` behind it. A family the sandbox
/// cannot find falls back to `monospace`, where both strings are exactly as wide as each
/// other — so the two widths being different is the planted face being used, and the
/// same measurement over a face nobody ever installed is the control that says so.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_packaged_webview_lays_a_document_out_in_the_readers_own_font() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-webfonts");
    let desktop = Preferences::new("flatpak-webfonts");
    desktop.install_font("axiomd-probe-face.ttf", &probe_face());
    let document = fixture.write("notes.md", "# Fonts\n\nA paragraph.\n");

    let app = axiomd_e2e::launch_installed_flatpak_with(&document, &desktop);

    let width = |family: &str, text: &str| {
        app.dom(&format!(
            "(() => {{ const span = document.createElement('span'); \
               span.style.cssText = 'position:absolute;visibility:hidden;\
               white-space:pre;font-size:64px'; \
               span.style.fontFamily = {family:?}; \
               span.textContent = {text:?}; \
               document.body.appendChild(span); \
               const width = span.getBoundingClientRect().width; \
               span.remove(); \
               return Math.round(width); }})()"
        ))
        .parse::<i32>()
        .expect("a width in pixels")
    };
    let narrow = "iiiiiiiiiiiiiiii";
    let wide = "MMMMMMMMMMMMMMMM";

    // The control: a family nothing has, so the runtime's own monospace lays both out.
    let absent = "'Axiomd Absent Face', monospace";
    assert_eq!(
        width(absent, narrow),
        width(absent, wide),
        "a family the sandbox cannot find did not fall back to monospace, so the \
         measurement below would not say which face was used",
    );

    let planted = format!("'{PROBE_FACE}', monospace");
    assert_ne!(
        width(&planted, narrow),
        width(&planted, wide),
        "the packaged webview laid the document out in monospace: the font the reader \
         installed never reached WebKit",
    );

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// Style: the installed flatpak follows the desktop from light to dark and back, while
/// the reader is reading — the window's own chrome and the document in it together.
///
/// The route is the real one and the only one there is. Inside a sandbox
/// `org.gnome.desktop.interface` is the *application's* settings, not the desktop's: the
/// reader's dconf is not in there and nothing axiomd is granted would put it there. A
/// desktop publishes its style to a sandbox through `org.freedesktop.portal.Settings`,
/// so this launch's own session carries that portal, reading the store this test writes
/// (`Preferences::with_a_settings_portal`). Nothing in axiomd is told anything: the
/// `theme` preference is left at `system`, which is what makes this a test of following.
///
/// Both halves are asserted because a reader sees both: the colour the page is painted,
/// and how bright the whole window is — the same weighting the metainfo screenshots are
/// told apart by, and no new imaging.
///
/// The window's own chrome is read apart from the rest of it, and first, because it is
/// what says which half of the chain broke when one does. The chrome is libadwaita's
/// answer to the settings portal with nothing else in the way; the document's colour is
/// the palette axiomd states from that same answer (`palette.rs`, issue #60 — the
/// packaged WebKit resolves `prefers-color-scheme` once per web process and then stops,
/// so the page is told rather than asked). A window light all over is the style manager
/// not hearing the desktop; a dark window around a white document is the palette not
/// reaching the page. Both are read off the one picture, at the one moment.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_follows_the_desktop_from_light_to_dark_and_back() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-style");
    let desktop = Preferences::new("flatpak-style").with_a_settings_portal();
    desktop.set_dark(false);
    let document = fixture.write(
        "notes.md",
        "# Style\n\nA paragraph, and enough of one to colour a window with.\n",
    );

    /// The window as it is now, written out as a PNG the way a person taking a picture
    /// of the application would, and answered with where it was left.
    fn published(app: &axiomd_e2e::App, pictures: &Scratch, moment: &str) -> PathBuf {
        let path = pictures.path.join(format!("{moment}.png"));
        app.capture_window(&path);
        path
    }

    /// What one window of the packaged application was last seen as: the colour the
    /// document resolved, how bright the window's own chrome was, and how bright the
    /// window was altogether — all three off one picture, so they are the same moment.
    struct Seen {
        page: String,
        chrome: f64,
        window: f64,
    }

    /// Watches the window until the document is `wanted` and the window in the picture
    /// is `repainted` to match, and answers with what it was last seen as whether it
    /// got there or not.
    ///
    /// Bounded exactly like [`axiomd_e2e::App::wait_until`], and for the same reason —
    /// a desktop's change reaches a sandboxed application through a portal and a style
    /// manager, which is not instant. What this adds is the evidence on the way out: a
    /// document that never followed is a different defect depending on what the chrome
    /// beside it did, and an assertion cannot say which unless both were read at the
    /// same moment (issue #60).
    ///
    /// Which is also why the picture has to be waited for and not only the document. A
    /// picture is one frame, and the frame at the instant the document's own colour
    /// flips can be a window half way through repainting: a gate run caught one at
    /// 0.39, between the 0.97 of a light window and the 0.14 of a dark one, with the
    /// chrome already light and the document already white. The window these assertions
    /// are about is the window the reader ends up looking at, so both signals are
    /// waited for, inside the one deadline. A window that never catches up still fails,
    /// with the brightness it was stuck at.
    fn seen(
        app: &axiomd_e2e::App,
        pictures: &Scratch,
        moment: &str,
        page_colour: &str,
        wanted: &str,
        repainted: impl Fn(&Seen) -> bool,
    ) -> Seen {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let picture = published(app, pictures, moment);
            let seen = Seen {
                page: app.dom(page_colour),
                chrome: chrome_brightness(&picture),
                window: brightness(&picture),
            };
            if (seen.page == wanted && repainted(&seen)) || std::time::Instant::now() >= deadline {
                return seen;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    /// A window that has finished going dark, and one that has finished coming back:
    /// the chrome and the window itself on the side of the 0.5 the assertions below
    /// hold them to.
    fn gone_dark(seen: &Seen) -> bool {
        seen.chrome < 0.5 && seen.window < 0.5
    }
    fn come_back_to_light(seen: &Seen) -> bool {
        seen.chrome > 0.5 && seen.window > 0.5
    }

    let page_colour = "getComputedStyle(document.body).backgroundColor";
    let app = axiomd_e2e::launch_installed_flatpak_with(&document, &desktop);
    let pictures = Scratch::new("flatpak-style");

    assert_eq!(
        app.dom(page_colour),
        "rgb(255, 255, 255)",
        "the desktop is a light one and the packaged application did not open on it",
    );
    let in_the_light = brightness(&published(&app, &pictures, "light"));
    assert!(
        in_the_light > 0.5,
        "the packaged window is not a light one on a light desktop: {in_the_light}",
    );

    desktop.set_dark(true);
    let dark = seen(
        &app,
        &pictures,
        "dark",
        page_colour,
        "rgb(29, 29, 32)",
        gone_dark,
    );
    // The chrome first, because it is what says which half of the chain broke. It is
    // libadwaita's own answer to the settings portal, arrived at without WebKit in the
    // way: a header still light means the style manager never saw the desktop change
    // inside the sandbox, and nothing about the document below it can be read until
    // that is ruled out.
    assert!(
        dark.chrome < 0.5,
        "the reader's desktop went dark and the packaged window's own chrome stayed \
         light ({chrome:.2}), with the document at {page}: libadwaita's style manager \
         did not see the settings portal's change inside the sandbox",
        chrome = dark.chrome,
        page = dark.page,
    );
    assert_eq!(
        dark.page,
        "rgb(29, 29, 32)",
        "the packaged window's own chrome went dark ({chrome:.2}) and the document in \
         it stayed {page}: libadwaita followed the desktop and the palette axiomd \
         states from it did not reach the page (issue #60)",
        chrome = dark.chrome,
        page = dark.page,
    );
    assert!(
        dark.window < 0.5,
        "the reader's desktop went dark and the packaged window stayed light: \
         {window}",
        window = dark.window,
    );

    // And back, because a window that can only go one way has not followed anything.
    desktop.set_dark(false);
    let light_again = seen(
        &app,
        &pictures,
        "light-again",
        page_colour,
        "rgb(255, 255, 255)",
        come_back_to_light,
    );
    assert!(
        light_again.chrome > 0.5,
        "the reader's desktop came back to light and the packaged window's own chrome \
         stayed dark ({chrome:.2}), with the document at {page}: libadwaita's style \
         manager did not see the settings portal's change inside the sandbox",
        chrome = light_again.chrome,
        page = light_again.page,
    );
    assert_eq!(
        light_again.page,
        "rgb(255, 255, 255)",
        "the packaged window's own chrome came back to light ({chrome:.2}) and the \
         document in it stayed {page}: libadwaita followed the desktop and the palette \
         axiomd states from it did not reach the page (issue #60)",
        chrome = light_again.chrome,
        page = light_again.page,
    );
    assert!(
        light_again.window > 0.5,
        "the reader's desktop came back to light and the packaged window stayed dark: \
         {window}",
        window = light_again.window,
    );

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// Style (2 of 2): a diagram in the installed flatpak is drawn in the palette the
/// desktop asks for, and drawn again when the desktop changes it.
///
/// The other half of what issue #60 broke, and the half nothing was watching. A drawn
/// diagram is a picture the library has to be *told* a palette for, and the plugin read
/// that palette from the page's `prefers-color-scheme` — the one question the packaged
/// WebKit answers when a web process starts and then stops answering. So a reader on a
/// dark desktop got a dark document with a diagram still drawn on white, and no probe
/// said so. It is asserted here rather than on the host because the host's WebKit
/// answers the query correctly: only the package can tell the stated palette apart from
/// the asked one.
///
/// The fill of a flowchart node is the one number that says which palette a diagram was
/// drawn in — the same number `mermaid.rs` holds the host to, and the same two colours.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_draws_a_diagram_in_the_palette_the_desktop_asks_for() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-diagram");
    let desktop = Preferences::new("flatpak-diagram").with_a_settings_portal();
    desktop.set_dark(false);
    let document = fixture.write(
        "notes.md",
        "# Diagram\n\n```mermaid\nflowchart TD\n  A[Start] --> B[Stop]\n```\n",
    );

    /// How many diagrams in the document the reader is looking at as pictures.
    const DRAWN: &str = "Array.from(document.querySelectorAll('div.plugin-mermaid')) \
         .filter(block => block.shadowRoot !== null && \
         block.shadowRoot.querySelector('svg') !== null).length";
    /// What a flowchart node is filled with, or `undrawn` while it is still source.
    const NODE_FILL: &str = "(() => { const root = document.querySelector('div.plugin-mermaid').shadowRoot; \
         const node = root === null ? null : \
         root.querySelector('.node rect, .node path, .node polygon'); \
         return node === null ? 'undrawn' : getComputedStyle(node).fill; })()";
    const LIGHT_NODE: &str = "rgb(236, 236, 255)";
    const DARK_NODE: &str = "rgb(31, 32, 32)";

    let app = axiomd_e2e::launch_installed_flatpak_with(&document, &desktop);

    app.wait_until(&format!("{DRAWN} === 1"));
    assert_eq!(
        app.dom(NODE_FILL),
        LIGHT_NODE,
        "the desktop is a light one and the packaged application drew the diagram in \
         some other palette",
    );

    desktop.set_dark(true);
    app.wait_until(&format!("({NODE_FILL}) !== '{LIGHT_NODE}'"));
    assert_eq!(
        app.dom(NODE_FILL),
        DARK_NODE,
        "the reader's desktop went dark and the diagram in the packaged window was not \
         drawn again in the dark palette (issue #60)",
    );

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// CLI (1 of 2): `flatpak run io.github.etf.axiomd notes.md`, typed in the folder the
/// document is in.
///
/// Two things could go wrong and neither is arranged away. `flatpak run` has to carry the
/// reader's working directory into the sandbox, or a relative name means a different file
/// or no file at all; and the folder is granted to this launch by nobody, so the only
/// reason the package can read it is `--filesystem=host:ro` (issue #23). The document is
/// among the reader's own files for that reason — `host` does not carry the machine's
/// `/tmp`.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_opens_the_relative_name_typed_in_the_readers_folder() {
    installed_flatpak();

    let kept = Scratch::in_the_readers_own_files("flatpak-relative");
    let folder = kept.path.join("notes");
    let document = kept.write("notes/todo.md", "# From a terminal\n\nA paragraph.\n");
    // Named so that a launch resolving the name against anything but the reader's own
    // working directory finds the wrong document, rather than none.
    kept.write("todo.md", "# The wrong one\n\nA paragraph.\n");

    let app = axiomd_e2e::launch_installed_flatpak_from_a_terminal(&folder, "todo.md");

    assert_eq!(
        app.dom_text("h1"),
        "From a terminal",
        "the packaged application resolved a relative name against something other than \
         the folder the reader typed it in",
    );
    assert_eq!(
        app.header().in_full,
        document.display().to_string(),
        "the window is not naming the document the reader asked for",
    );

    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );
}

/// CLI (2 of 2): and a path with spaces in it, relative and in full.
///
/// One argument, whatever is in it. A launch that let a shell or the exported command
/// split it would open `todo` and complain about `list.md`, which is the classic shape
/// of this papercut.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_opens_a_path_with_spaces_in_it() {
    installed_flatpak();

    let kept = Scratch::in_the_readers_own_files("flatpak-spaces");
    let folder = kept.path.join("my notes");
    let document = kept.write("my notes/todo list.md", "# Spaces\n\nA paragraph.\n");

    for named in ["todo list.md", &document.display().to_string()] {
        let app = axiomd_e2e::launch_installed_flatpak_from_a_terminal(&folder, named);

        assert_eq!(
            app.dom_text("h1"),
            "Spaces",
            "the packaged application did not open {named:?}",
        );
        assert_eq!(
            app.window_title(),
            "todo list.md",
            "the window is not naming the document the reader asked for",
        );
        assert_eq!(
            app.header().where_it_lives,
            folder.display().to_string(),
            "the window is not saying the folder the document is really in",
        );

        assert!(
            app.close().is_empty(),
            "the sandboxed launch left something running",
        );
    }
}

// ---------------------------------------------------------------------------
// Translations (issue #34).
//
// axiomd ships none today; what has to work is that installing a repository which has
// one puts the reader's language everywhere they read axiomd in it. So the test builds
// such a repository — the real installer, the real `data/`, and one translation of its
// own — rather than waiting for the first one to land.
// ---------------------------------------------------------------------------

/// An Esperanto translation of the three sentences the reader meets first: the two the
/// desktop shows before axiomd is started, and one from the window itself.
const ESPERANTO: &str = r#"
msgid ""
msgstr "Content-Type: text/plain; charset=UTF-8\n"

msgid "Markdown Viewer"
msgstr "Rigardilo de Markdown"

msgid "Read and write Markdown documents"
msgstr "Legu kaj skribu Markdown-dokumentojn"

msgid "Open Document"
msgstr "Malfermu Dokumenton"
"#;

/// A repository exactly like this one, with a translation in it — the real installer and
/// the real `data/`, so what is checked is what a release with a translation would do.
struct TranslatedRepository {
    scratch: Scratch,
}

impl TranslatedRepository {
    fn new(label: &str) -> TranslatedRepository {
        let scratch = Scratch::new(label);
        scratch.write("po/LINGUAS", "# a comment, and a blank line\n\neo\n");
        scratch.write("po/eo.po", ESPERANTO);

        // Pointed at rather than copied, and for two reasons. It is then demonstrably
        // *this* repository's installer rather than a copy that could go stale — and a
        // copy is a file something has just had open for writing, which another test
        // running beside this one inherits across `fork` and which makes `execve`
        // answer ETXTBSY. `install.sh` reads its own directory to find the repository
        // it belongs to, so a link in a scripts directory of this test's own is all it
        // takes to point it at the translation below.
        std::fs::create_dir_all(scratch.path.join("scripts")).expect("a scripts directory");
        std::os::unix::fs::symlink(
            repository().join("scripts/install.sh"),
            scratch.path.join("scripts/install.sh"),
        )
        .expect("point at this repository's installer");
        std::os::unix::fs::symlink(repository().join("data"), scratch.path.join("data"))
            .expect("point at this repository's data");

        TranslatedRepository { scratch }
    }

    fn run(&self, arguments: &[&str]) -> String {
        let output = self.attempt(arguments);
        assert!(
            output.status.success(),
            "install.sh {arguments:?} failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).expect("the installer prints utf-8")
    }

    fn install(&self) {
        self.run(&["--prefix", "/app", "--binary", env!("CARGO_BIN_EXE_axiomd")]);
    }

    fn uninstall(&self) {
        self.run(&["--uninstall", "--prefix", "/app"]);
    }

    fn attempt(&self, arguments: &[&str]) -> std::process::Output {
        Command::new(self.scratch.path.join("scripts/install.sh"))
            .args(arguments)
            .arg("--destdir")
            .arg(self.scratch.path.join("root"))
            .output()
            .expect("run the installer of a repository with a translation in it")
    }

    /// The same, installed the recommended way — into a home of this test's own.
    fn install_for_the_user(&self) -> PathBuf {
        let home = self.scratch.path.join("home");
        let path = std::env::var("PATH").expect("a PATH to find the packaging tools on");
        let output = Command::new(self.scratch.path.join("scripts/install.sh"))
            .env_clear()
            .env("PATH", path)
            .env("HOME", &home)
            .args(["--user", "--binary", env!("CARGO_BIN_EXE_axiomd")])
            .output()
            .expect("run the installer for a user");
        assert!(
            output.status.success(),
            "install.sh --user failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        home.join(".local")
    }

    fn prefix(&self) -> PathBuf {
        self.scratch.path.join("root/app")
    }
}

/// The catalogue itself, read back the way the C library reads it.
fn compiled_catalogue(prefix: &Path, language: &str) -> String {
    let path = prefix.join(format!("share/locale/{language}/LC_MESSAGES/axiomd.mo"));
    assert!(
        path.is_file(),
        "installing a repository with a translation left no catalogue at {}",
        path.display(),
    );
    let read = tool("msgunfmt", "sudo dnf install gettext")
        .arg(&path)
        .output()
        .expect("run msgunfmt");
    assert!(
        read.status.success(),
        "msgunfmt cannot read the installed catalogue: {}",
        String::from_utf8_lossy(&read.stderr),
    );
    String::from_utf8_lossy(&read.stdout).into_owned()
}

/// A reader whose language axiomd has been translated into meets it in three places, and
/// installing has to reach all three: the window's own words, the entry the shell draws
/// before axiomd is started, and the description a software centre shows before it is
/// installed.
#[test]
fn installing_a_translation_puts_it_where_the_reader_meets_axiomd() {
    let repository = TranslatedRepository::new("translated");
    repository.install();
    let prefix = repository.prefix();

    assert!(
        compiled_catalogue(&prefix, "eo").contains("Malfermu Dokumenton"),
        "the installed catalogue does not hold the words that were translated into it",
    );

    let entry =
        std::fs::read_to_string(prefix.join(format!("share/applications/{APP_ID}.desktop")))
            .expect("read the installed desktop entry");
    assert!(
        entry.contains("Comment[eo]=Legu kaj skribu Markdown-dokumentojn"),
        "the installed desktop entry says nothing in the language that was installed:\n{entry}",
    );
    assert!(
        entry.contains("GenericName[eo]=Rigardilo de Markdown"),
        "the installed desktop entry is missing a translated key:\n{entry}",
    );
    assert!(
        entry.contains("Comment=Read and write Markdown documents"),
        "merging a translation took the English away from readers who have no other",
    );

    let metainfo =
        std::fs::read_to_string(prefix.join(format!("share/metainfo/{APP_ID}.metainfo.xml")))
            .expect("read the installed metainfo");
    assert!(
        metainfo
            .contains("<summary xml:lang=\"eo\">Legu kaj skribu Markdown-dokumentojn</summary>"),
        "a software centre would show this reader English:\n{metainfo}",
    );

    // Still the files the desktop can read, translations and all.
    let complaints = tool(
        "desktop-file-validate",
        "sudo dnf install desktop-file-utils",
    )
    .arg(prefix.join(format!("share/applications/{APP_ID}.desktop")))
    .output()
    .expect("run desktop-file-validate");
    assert!(
        complaints.status.success(),
        "desktop-file-validate is not happy with the translated entry:\n{}{}",
        String::from_utf8_lossy(&complaints.stdout),
        String::from_utf8_lossy(&complaints.stderr),
    );
}

/// And takes them all back out again: an uninstall that left a catalogue behind would
/// leave a reader's next axiomd speaking a language it was never given.
#[test]
fn uninstalling_takes_the_translation_away_with_everything_else() {
    let repository = TranslatedRepository::new("translated-uninstall");
    repository.install();
    repository.uninstall();
    let prefix = repository.prefix();

    assert!(
        !prefix
            .join("share/locale/eo/LC_MESSAGES/axiomd.mo")
            .exists(),
        "uninstalling left the translation behind",
    );
    assert!(
        !prefix.join("share/locale").exists(),
        "uninstalling left an empty share/locale behind",
    );
    assert!(
        !prefix.join("bin/axiomd").exists(),
        "uninstalling a translated install did not remove the rest of it",
    );
}

/// This repository has no translation, and installing it must be exactly what it was
/// before any of this machinery existed: no `share/locale`, and an English entry that
/// carries no language keys at all.
#[test]
fn a_repository_with_no_translation_installs_exactly_what_it_used_to() {
    let installed = Installed::new("untranslated");
    let prefix = installed.prefix();

    assert!(
        !prefix.join("share/locale").exists(),
        "an install with nothing to translate made a locale directory anyway",
    );

    let entry =
        std::fs::read_to_string(prefix.join(format!("share/applications/{APP_ID}.desktop")))
            .expect("read the installed desktop entry");
    assert_eq!(
        entry,
        std::fs::read_to_string(repository().join(format!("data/{APP_ID}.desktop")))
            .expect("read the desktop entry in this repository"),
        "the installed entry is no longer the one this repository holds",
    );
}

/// A language named in `po/LINGUAS` with no translation beside it stops the install
/// before it has written anything.
///
/// Said plainly rather than skipped: `msgfmt` reads `LINGUAS` for itself when it merges
/// the desktop entry, so a language passed over here would fail there instead — halfway
/// through, leaving a prefix holding part of an axiomd.
#[test]
fn a_language_named_with_no_translation_stops_the_install_before_it_starts() {
    let repository = TranslatedRepository::new("translated-missing");
    std::fs::write(repository.scratch.path.join("po/LINGUAS"), "eo\nnonesuch\n")
        .expect("name a language with no translation");

    let attempt =
        repository.attempt(&["--prefix", "/app", "--binary", env!("CARGO_BIN_EXE_axiomd")]);
    let said = String::from_utf8_lossy(&attempt.stderr).into_owned();

    assert!(
        !attempt.status.success(),
        "the installer accepted a language it has no translation for",
    );
    assert!(
        said.contains("po/nonesuch.po"),
        "the installer did not say which translation is missing: {said}",
    );
    assert!(
        !repository.prefix().join("bin/axiomd").exists(),
        "the installer wrote part of an axiomd before refusing",
    );
}

/// The per-user install is the recommended one (issue #25), and it rewrites the desktop
/// entry to name the binary beside it. A translated entry has to come out of that with
/// both: the reader's language, and an `Exec` that starts the axiomd in their home.
///
/// The order is the whole of it — merging the translation writes the entry afresh, so a
/// merge after the rewrite would put the shipped `Exec=axiomd` back and leave the app
/// grid starting nothing at all.
#[test]
fn a_translated_user_install_keeps_both_its_language_and_its_exec() {
    let repository = TranslatedRepository::new("translated-user");
    let prefix = repository.install_for_the_user();

    let entry =
        std::fs::read_to_string(prefix.join(format!("share/applications/{APP_ID}.desktop")))
            .expect("read the installed desktop entry");

    assert!(
        entry.contains("Comment[eo]=Legu kaj skribu Markdown-dokumentojn"),
        "a per-user install lost the translation:\n{entry}",
    );
    assert!(
        entry.contains(&format!("Exec={}/bin/axiomd", prefix.display())),
        "a per-user install lost the path to the axiomd beside it:\n{entry}",
    );
    assert!(
        prefix
            .join("share/locale/eo/LC_MESSAGES/axiomd.mo")
            .is_file(),
        "a per-user install left no catalogue in the reader's own files",
    );
}

/// Issue #59, against the package: the corrections libspelling offers depend on
/// dictionaries and enchant providers that are the runtime's and not axiomd's, so a
/// development build that offers `sentence` for `sentance` says nothing about the
/// sandbox. And a word added to the dictionary is written inside the sandbox — its own
/// `~/.var/app/<id>/config/enchant` — and nowhere on the host.
#[test]
#[ignore = "drives the installed flatpak; run by scripts/quality.d/40-flatpak.sh"]
fn the_installed_flatpak_offers_corrections_and_keeps_added_words_in_its_sandbox() {
    installed_flatpak();

    let fixture = Fixture::new("flatpak-spelling");
    let preferences = Preferences::new("flatpak-spelling");
    let document = fixture.write("notes.md", "# Notes\n\nA sentance of prose to read.\n");

    let app = axiomd_e2e::launch_installed_flatpak_with(&document, &preferences);
    app.activate("win.mode");
    app.wait_until_mode("edit");
    app.wait_for("the misspelt word to be marked in the sandbox", || {
        app.misspelled() == vec!["sentance".to_owned()]
    });
    app.caret_on("sentance");
    assert!(
        app.press_key("<Shift>F10"),
        "Shift+F10 did not open the packaged source view's context menu",
    );
    let menu = app.context_menu();
    assert!(
        menu.open,
        "the packaged context menu did not open: {menu:?}"
    );
    assert!(
        menu.offers()
            .contains(&("sentence", "spelling.correct::sentence")),
        "the packaged application offered no \"sentence\" for \"sentance\", so the \
         sandbox has no dictionary or no provider to ask: {menu:?}",
    );

    app.press("Add to Dictionary");
    app.wait_for("the added word to stop being marked in the sandbox", || {
        app.misspelled().is_empty()
    });
    assert!(
        app.close().is_empty(),
        "the sandboxed launch left something running",
    );

    let added = |folder: &Path| {
        std::fs::read_dir(folder).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                std::fs::read_to_string(entry.path())
                    .is_ok_and(|words| words.lines().any(|word| word == "sentance"))
            })
        })
    };
    assert!(
        added(&preferences.personal_dictionary_in_the_sandbox()),
        "the word added in the sandbox is not in the sandbox's own personal dictionary \
         at {:?}",
        preferences.personal_dictionary_in_the_sandbox(),
    );
    assert!(
        !preferences.personal_dictionary().exists(),
        "the sandbox wrote a personal dictionary where a host launch keeps one",
    );
}
