pub mod config;
// Only the graphical backends set a window icon.
#[cfg(any(feature = "egui-backend", feature = "webview-backend"))]
pub mod icon;
pub mod image_validation;
pub mod links;
// The HTML pipeline exists for the webview backend; egui and tui render from
// the Markdown source directly.
#[cfg(feature = "webview-backend")]
pub mod markdown;
pub mod mermaid;
// Remote images are only inlined by the two graphical backends; tui fetches
// them itself, through the image crate.
#[cfg(any(feature = "egui-backend", feature = "webview-backend"))]
pub mod net;
pub mod paths;
// Untrusted HTML only reaches a real HTML engine in the webview backend.
#[cfg(feature = "webview-backend")]
pub mod sanitize;
pub mod slug;
/// Shared palette and type scale: only the two graphical backends draw a page.
#[cfg(any(feature = "egui-backend", feature = "webview-backend"))]
pub mod style;
#[cfg(any(
    feature = "egui-backend",
    feature = "webview-backend",
    feature = "tui-backend"
))]
pub mod svg;
pub mod toc;
pub mod watcher;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

static VERBOSE: AtomicBool = AtomicBool::new(false);

pub fn set_verbose(v: bool) {
    VERBOSE.store(v, Ordering::Relaxed);
}

pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

static OFFLINE: AtomicBool = AtomicBool::new(false);

/// Turn off every network access mdr would otherwise make (remote images).
pub fn set_offline(v: bool) {
    OFFLINE.store(v, Ordering::Relaxed);
}

#[cfg(any(
    feature = "egui-backend",
    feature = "webview-backend",
    feature = "tui-backend"
))]
pub fn offline() -> bool {
    OFFLINE.load(Ordering::Relaxed)
}

/// The cap on the document column, as `f32` bits: there is no atomic float.
static CONTENT_WIDTH: AtomicU32 = AtomicU32::new(0);

/// Whether a cap is set at all.
///
/// The value is written before this flag, and the flag is read with
/// `Acquire`: a reader that sees the cap sees the width it goes with.
static CONTENT_WIDTH_SET: AtomicBool = AtomicBool::new(false);

/// Set the cap on the document column.
///
/// `None` means no cap: the column takes the width of the pane. The cap is
/// opt-in (#73) — a document that fills the pane follows the window, and
/// anyone who wants a narrower column sets `content-width` in the config
/// file.
pub fn set_content_width(width: Option<f32>) {
    match width {
        Some(width) => {
            CONTENT_WIDTH.store(width.to_bits(), Ordering::Relaxed);
            CONTENT_WIDTH_SET.store(true, Ordering::Release);
        }
        None => CONTENT_WIDTH_SET.store(false, Ordering::Release),
    }
}

/// The cap on the document column, if one is set.
#[cfg(any(feature = "egui-backend", feature = "webview-backend"))]
pub fn content_width() -> Option<f32> {
    if CONTENT_WIDTH_SET.load(Ordering::Acquire) {
        Some(f32::from_bits(CONTENT_WIDTH.load(Ordering::Relaxed)))
    } else {
        None
    }
}

/// The stylesheet the reader wrote for themselves, read once at startup.
///
/// It is added to the one mdr writes, after it, so it has the last word. The
/// file is the reader's own: it is read from their configuration, with the
/// same trust as the configuration itself.
static CUSTOM_CSS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set the stylesheet of the reader, read from their configuration.
pub fn set_custom_css(css: String) {
    let _ = CUSTOM_CSS.set(css);
}

/// The stylesheet of the reader, if they wrote one.
#[cfg(feature = "webview-backend")]
pub fn custom_css() -> Option<&'static str> {
    CUSTOM_CSS.get().map(String::as_str)
}

/// Remote images above this size are refused.
///
/// `core::net` (graphical backends) and the terminal reader share it, so a
/// hostile document cannot make mdr download more than the cap whatever a
/// server sends. One byte past the cap is enough to notice; the body is not
/// read further. The decoded image has bounds of its own: the `image` crate
/// caps the memory a decoder may take.
#[cfg(any(
    feature = "egui-backend",
    feature = "webview-backend",
    feature = "tui-backend"
))]
pub(crate) const MAX_REMOTE_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Which colour scheme the rendering should assume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    /// Work it out from the environment, and fall back to dark.
    #[default]
    Auto,
    Dark,
    Light,
}

impl Theme {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

static THEME: AtomicU8 = AtomicU8::new(0);

/// The zoom factors mdr accepts: a quarter of the normal size to five times
/// it. Outside that, the window is either unreadable or unusable.
pub const MIN_ZOOM: f32 = 0.25;
pub const MAX_ZOOM: f32 = 5.0;

/// Whether `zoom` is a factor mdr can render at.
pub fn is_valid_zoom(zoom: f32) -> bool {
    zoom.is_finite() && (MIN_ZOOM..=MAX_ZOOM).contains(&zoom)
}

/// The zoom the graphical backends render at, as `f32` bits: there is no
/// atomic float.
///
/// 1.0 is the normal size. The zoom scales the text *and* the column it is
/// drawn in, so the number of characters on a line stays the same.
static ZOOM: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

/// Set the zoom the graphical backends render at.
///
/// The terminal owns its font size, so the zoom is for `gui` and `web`.
pub fn set_zoom(zoom: f32) {
    ZOOM.store(zoom.to_bits(), Ordering::Relaxed);
}

/// The zoom the graphical backends render at.
#[cfg(any(feature = "egui-backend", feature = "webview-backend"))]
pub fn zoom() -> f32 {
    f32::from_bits(ZOOM.load(Ordering::Relaxed))
}

pub fn set_theme(theme: Theme) {
    THEME.store(
        match theme {
            Theme::Auto => 0,
            Theme::Dark => 1,
            Theme::Light => 2,
        },
        Ordering::Relaxed,
    );
}

/// Where a relative path in the document resolves from, when the document did
/// not come from a file the reader named.
///
/// `cat README.md | mdr` writes the document to a temp file, so its images
/// would otherwise be looked for next to that temp file — which is why a piped
/// README showed a broken image where its logo should be. The directory mdr was
/// run from is the one the reader meant.
static DOCUMENT_BASE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub fn set_document_base(dir: std::path::PathBuf) {
    let _ = DOCUMENT_BASE.set(dir);
}

/// Where the backends resolve a document's relative paths from.
///
/// The override when there is one, the document's own directory otherwise, and
/// the working directory when even that is unavailable.
#[cfg(any(
    feature = "egui-backend",
    feature = "webview-backend",
    feature = "tui-backend"
))]
pub fn document_base_dir(document: &std::path::Path) -> std::path::PathBuf {
    base_dir_of(
        document,
        DOCUMENT_BASE.get().map(std::path::PathBuf::as_path),
    )
}

/// The decision behind [`document_base_dir`], with the override passed in.
#[cfg(any(
    feature = "egui-backend",
    feature = "webview-backend",
    feature = "tui-backend",
    test
))]
fn base_dir_of(
    document: &std::path::Path,
    override_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    document.parent().map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        std::path::Path::to_path_buf,
    )
}

/// The colour scheme every backend renders with.
///
/// `Auto` means "ask the environment": the terminal backend reads `COLORFGBG`,
/// the two graphical ones follow the system setting. `Dark` and `Light` settle
/// it, which is the whole point of `--theme` — it used to reach the terminal
/// backend only, so `--theme light` did nothing at all in `gui` and `web`.
pub fn theme() -> Theme {
    match THEME.load(Ordering::Relaxed) {
        1 => Theme::Dark,
        2 => Theme::Light,
        _ => Theme::Auto,
    }
}

/// Log a message if verbose mode is enabled.
#[macro_export]
macro_rules! vlog {
    ($($arg:tt)*) => {
        if $crate::core::verbose() {
            eprintln!("[mdr] {}", format!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_document_resolves_relative_paths_next_to_itself() {
        assert_eq!(
            base_dir_of(Path::new("/home/me/project/README.md"), None),
            PathBuf::from("/home/me/project")
        );
    }

    #[test]
    fn a_piped_document_resolves_them_where_mdr_was_run() {
        // `cat README.md | mdr` writes the document to a temp file. Its images
        // were written against the directory the reader was in, not against
        // that temp file — which is why a piped README showed a broken image
        // where its logo should be.
        assert_eq!(
            base_dir_of(
                Path::new("/var/folders/tmp/mdr/stdin-1234.md"),
                Some(Path::new("/home/me/project")),
            ),
            PathBuf::from("/home/me/project")
        );
    }

    #[test]
    fn a_document_with_no_parent_falls_back_to_the_working_directory() {
        assert_eq!(
            base_dir_of(Path::new("/"), None),
            std::env::current_dir().unwrap_or_default()
        );
    }
}
