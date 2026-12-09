//! What a clicked link should do, shared by every backend.
//!
//! The web backend used to be the only one that opened a local Markdown file
//! in mdr and sent `http` to the system browser. The decision is pure so the
//! gui and the terminal can do the same thing, and so it can be tested without
//! a window.

use std::path::{Path, PathBuf};
use std::process::Command;

/// What the viewer should do when the user activates a link.
#[derive(Debug, PartialEq, Eq)]
pub enum NavDecision {
    /// The document mdr loaded itself: let it stay.
    Allow,
    /// A same-page `#anchor`: scroll, do not navigate.
    Anchor(String),
    /// Hand the URL to the system browser and keep the document on screen.
    OpenExternally(String),
    /// Another local Markdown file: load it in this window.
    OpenDocument(PathBuf),
    /// Anything else. Refused, so the document can never be replaced by a
    /// remote page the user cannot navigate back from.
    Block,
}

/// URLs that identify the page mdr loaded itself.
///
/// The web backend hands the HTML straight to the engine, which reports the
/// document as `about:blank`.
fn is_mdr_document_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.is_empty() || lower == "about:blank" || lower == "about:srcdoc" || lower == "about:"
}

pub(crate) fn has_scheme(url: &str) -> bool {
    match url.find(':') {
        None => false,
        Some(idx) => {
            let scheme = &url[..idx];
            !scheme.is_empty()
                && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                // `foo/bar:baz` is a relative path, not a scheme.
                && !url[..idx].contains(['/', '?', '#'])
        }
    }
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// Decode percent-encoded URL path components as UTF-8 (e.g. %C3%A9 -> é).
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                char::from(bytes[i + 1]).to_digit(16),
                char::from(bytes[i + 2]).to_digit(16),
            )
        {
            decoded.push((high * 16 + low) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Decide what to do with a navigation request, given the document on screen.
///
/// Pure on purpose: the effects (spawning a browser, swapping the document)
/// live in the caller so this can be tested without a window.
pub fn navigation_decision(url: &str, current_doc: &Path) -> NavDecision {
    let url = url.trim();

    // `#anchor`, possibly already resolved against the `about:blank` base URL.
    if let Some((base, fragment)) = url.split_once('#')
        && !fragment.is_empty()
        && is_mdr_document_url(base)
    {
        return NavDecision::Anchor(fragment.to_string());
    }
    if is_mdr_document_url(url) {
        return NavDecision::Allow;
    }

    let lower = url.to_ascii_lowercase();

    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return NavDecision::OpenExternally(url.to_string());
    }

    if lower.starts_with("file://") {
        let rest = &url["file://".len()..];
        // `file://localhost/x` is the same as `file:///x`.
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        let path = PathBuf::from(percent_decode(
            rest.split(['?', '#']).next().unwrap_or(rest),
        ));
        return if is_markdown_path(&path) {
            NavDecision::OpenDocument(path)
        } else {
            NavDecision::Block
        };
    }

    // A relative link, if the engine hands one over unresolved.
    if !has_scheme(url) && !url.is_empty() {
        let target = percent_decode(url.split(['?', '#']).next().unwrap_or(url));
        let path = current_doc
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&target);
        if is_markdown_path(&path) {
            return NavDecision::OpenDocument(path);
        }
    }

    NavDecision::Block
}

/// Program and arguments that open `url` in the system browser on `os`.
///
/// `os` is `"macos"`, `"windows"` or anything else (Linux and the BSDs).
/// Kept separate from the spawn so the Windows command line can be tested
/// on the other platforms. Windows goes through `rundll32` and the shell
/// association: `explorer` does not open `mailto:`, and `cmd.exe` would
/// re-parse `&`, `|` and `^`.
fn browser_command(os: &str, url: &str) -> (&'static str, Vec<String>) {
    if os == "macos" {
        ("open", vec![url.to_string()])
    } else if os == "windows" {
        (
            "rundll32",
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
        )
    } else {
        ("xdg-open", vec![url.to_string()])
    }
}

/// Open a URL with the system browser.
///
/// No crate is pulled in for this: the platform opener is spawned directly.
/// `Command` passes the URL as a single argument without a shell, so nothing in
/// it can be interpreted. Only `http(s)` and `mailto` URLs, which
/// [`navigation_decision`] alone produces, get here.
pub fn open_in_system_browser(url: &str) {
    crate::vlog!("opening in the system browser: {}", url);
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    let (program, args) = browser_command(os, url);
    let spawned = Command::new(program).args(args).spawn();
    if let Err(e) = spawned {
        crate::vlog!("could not open {}: {}", url, e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_opener_does_not_hand_the_url_to_cmd() {
        // `cmd /c start` re-parses the command line. Rust does not quote an
        // argument that has no space, so `&` in the URL starts a second command.
        let url = "https://example.com/a&calc.exe";
        let (program, args) = browser_command("windows", url);
        assert_ne!(program, "cmd", "cmd.exe re-parses & | ^ %");
        assert!(
            args.iter().any(|arg| arg == url),
            "the url must stay one argument, got: {args:?}"
        );
    }
}
