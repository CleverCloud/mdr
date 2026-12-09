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

    if opens_externally(url) {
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

/// Whether mdr hands `url` to the system browser.
///
/// Only `http(s)` and `mailto`: the shell association opens anything it is
/// given, so what [`navigation_decision`] allows is checked again here, at
/// the point where the process is spawned.
fn opens_externally(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

/// Program and arguments that open `url` in the system browser on `os`.
///
/// `os` is `"macos"`, `"windows"` or anything else (Linux and the BSDs).
/// Kept separate from the spawn so the Windows command line can be tested
/// on the other platforms. Windows goes through `rundll32` and the shell
/// association: `explorer` does not open `mailto:`, and `cmd.exe` would
/// re-parse `&`, `|` and `^`.
fn browser_command(os: &str, url: &str) -> (String, Vec<String>) {
    let url = encode_url_for_a_command_line(url);
    if os == "macos" {
        ("open".to_string(), vec![url])
    } else if os == "windows" {
        (
            windows_rundll32(),
            vec!["url.dll,FileProtocolHandler".to_string(), url],
        )
    } else {
        ("xdg-open".to_string(), vec![url])
    }
}

/// The absolute path to `rundll32.exe`.
///
/// Windows resolves an unqualified name in the directory of the running
/// executable, then the current directory, then `PATH` — before `System32`.
/// mdr is often started from the folder of the document it shows, so a
/// `rundll32.exe` dropped there would be run instead of the real one.
fn windows_rundll32() -> String {
    match std::env::var("SystemRoot") {
        Ok(root) => format!("{root}\\System32\\rundll32.exe"),
        Err(_) => "rundll32".to_string(),
    }
}

/// Percent-encode the characters a command line would mangle.
///
/// Rust quotes an argument that contains a space or a tab, and escapes the
/// `"` with a backslash. `rundll32` does not re-parse the line — it hands
/// the rest of it to the entry point as it is — so the quotes would end up
/// inside the URL. A space is not a legal character in a URI anyway: it is
/// written `%20`.
fn encode_url_for_a_command_line(url: &str) -> String {
    let mut encoded = String::with_capacity(url.len());
    for ch in url.chars() {
        match ch {
            ' ' => encoded.push_str("%20"),
            '\t' => encoded.push_str("%09"),
            '"' => encoded.push_str("%22"),
            ch if ch.is_ascii_control() => {
                encoded.push_str(&format!("%{:02X}", ch as u32));
            }
            ch => encoded.push(ch),
        }
    }
    encoded
}

/// Open a URL with the system browser.
///
/// No crate is pulled in for this: the platform opener is spawned directly.
/// `Command` passes the URL as a single argument without a shell, so no shell
/// ever re-parses it — on Windows the characters a command line would mangle
/// are percent-encoded first. Only `http(s)` and `mailto` URLs get here.
pub fn open_in_system_browser(url: &str) {
    if !opens_externally(url) {
        crate::vlog!(
            "not opening {}: only http(s) and mailto urls are opened",
            url
        );
        return;
    }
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

    #[test]
    fn the_windows_opener_is_rundll32_with_the_url_as_one_argument() {
        // The program and its arguments are pinned: any other launcher would
        // have to be checked again before it could be trusted with a URL.
        let url = "https://example.com/a&calc.exe";
        let (program, args) = browser_command("windows", url);
        assert!(
            program == "rundll32" || program.ends_with("\\System32\\rundll32.exe"),
            "the opener must be the system rundll32, got: {program}"
        );
        assert_eq!(
            args,
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
            "the url must reach the shell association as one argument"
        );
    }

    #[test]
    fn a_url_with_a_space_or_a_quote_stays_one_argument() {
        // Rust quotes an argument that contains a space, and `rundll32` does
        // not re-parse the line: the quotes would become part of the URL.
        let (program, args) = browser_command("windows", "https://example.com/a b\"c");
        assert!(program.ends_with("rundll32.exe") || program == "rundll32");
        assert_eq!(
            args[1], "https://example.com/a%20b%22c",
            "the url must hold neither a space nor a quote"
        );
    }

    #[test]
    fn a_url_is_percent_encoded_for_the_command_line() {
        assert_eq!(
            encode_url_for_a_command_line("https://a.com/a b"),
            "https://a.com/a%20b"
        );
        // An already encoded URL is left alone: the `%` is not one of the
        // characters the command line mangles.
        assert_eq!(
            encode_url_for_a_command_line("https://a.com/a%20b"),
            "https://a.com/a%20b"
        );
        // UTF-8 survives.
        assert_eq!(
            encode_url_for_a_command_line("https://a.com/caf\u{e9}"),
            "https://a.com/caf\u{e9}"
        );
    }

    #[test]
    fn only_http_and_mailto_urls_are_opened_externally() {
        assert!(opens_externally("https://example.com"));
        assert!(opens_externally("http://example.com"));
        assert!(opens_externally("mailto:someone@example.com"));
        assert!(!opens_externally("file:///etc/passwd"));
        assert!(!opens_externally("javascript:alert(1)"));
        assert!(!opens_externally(""));
    }
}
