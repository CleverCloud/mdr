use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::Size;
use ratatui::prelude::*;
use ratatui::widgets::*;

use ratatui_image::Resize;
use ratatui_image::picker::Picker;
use ratatui_image::sliced::{SignedPosition, SlicedImage, SlicedProtocol};

use crate::core::toc::{self, TocEntry};
use crate::core::watcher::Watch;

/// One logical line of text together with its wrapped rendering.
///
/// The unwrapped `source` is kept so the line can be folded again when the
/// terminal is resized, and so search and TOC lookups keep working on the
/// original text rather than on whatever the current width happens to be.
struct WrappedText {
    source: Line<'static>,
    /// The line of the source file this came from, 1-based. Zero when the
    /// line has no source of its own.
    number: usize,
    /// One entry per span of `source`. `None` is ordinary text.
    source_urls: Vec<Option<String>>,
    lines: Vec<Line<'static>>,
    /// One entry per span of each wrapped row, aligned with `lines`.
    line_urls: Vec<Vec<Option<String>>>,
}

impl WrappedText {
    fn new(source: Line<'static>) -> Self {
        Self::with_links(source, Vec::new(), 0)
    }

    fn with_links(source: Line<'static>, urls: Vec<Option<String>>, number: usize) -> Self {
        let (lines, line_urls) = wrap_linked(&source, &urls, 0);
        Self {
            source,
            number,
            source_urls: urls,
            lines,
            line_urls,
        }
    }

    fn rewrap(&mut self, width: usize) {
        let (lines, line_urls) = wrap_linked(&self.source, &self.source_urls, width);
        self.lines = lines;
        self.line_urls = line_urls;
    }

    /// Rows this line occupies on screen once wrapped.
    fn height(&self) -> usize {
        self.lines.len().max(1)
    }

    /// The unwrapped text, without styling.
    fn text(&self) -> String {
        self.source
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect()
    }
}

/// Represents a single line element in the rendered content.
/// Lines can be either text (rendered as ratatui Lines) or images (rendered as `SlicedImage`).
enum ContentElement {
    TextLine(WrappedText),
    /// An image element that spans a number of rows in the terminal.
    /// Stores the encoded image, alt text (for fallback), and the height in rows.
    ///
    /// The image is drawn at its own size and clipped by the pane, so the rows
    /// that stay visible while the document scrolls are the rows the image had
    /// before the scroll (#13).
    ///
    /// The decoded image is kept next to the protocol, so the protocol can be
    /// encoded again when the pane width changes: the size of an image
    /// depends on that width. An encoded protocol keeps its source anyway,
    /// so this costs no more memory than before.
    Image {
        image: image::DynamicImage,
        /// The encoded image, for the width of the pane.
        protocol: Box<SlicedProtocol>,
        _alt: String,
        height: u16,
    },
    /// Fallback placeholder when image loading fails.
    ImagePlaceholder(WrappedText),
}

impl ContentElement {
    /// Returns the number of terminal rows this element occupies.
    /// How many rows this element occupies in the document.
    ///
    /// In `usize`, deliberately: a wrapped paragraph is as tall as its line
    /// count, which nothing bounds to the height of the terminal. Narrowing
    /// here used to wrap around silently past 65535 rows and corrupt the row
    /// arithmetic — the total height, the search offsets and the scrolling all
    /// derive from this. The conversion to `u16` belongs where a value has
    /// already been clipped to the viewport.
    fn row_height(&self) -> usize {
        match self {
            Self::TextLine(text) | Self::ImagePlaceholder(text) => text.height(),
            Self::Image { height, .. } => usize::from(*height),
        }
    }
}

/// Re-fold every text element to `width` columns. Images keep their own height.
fn rewrap_elements(elements: &mut [ContentElement], width: usize) {
    for element in elements.iter_mut() {
        if let ContentElement::TextLine(text) | ContentElement::ImagePlaceholder(text) = element {
            text.rewrap(width);
        }
    }
}

/// Display width of a string, in terminal columns.
fn str_width(s: &str) -> usize {
    Span::raw(s).width()
}

fn char_width(ch: char) -> usize {
    let mut buf = [0u8; 4];
    str_width(ch.encode_utf8(&mut buf))
}

/// Split `s` so that the first part is at most `width` columns wide.
fn split_at_width(s: &str, width: usize) -> (&str, &str) {
    let mut used = 0usize;
    for (idx, ch) in s.char_indices() {
        let cw = char_width(ch);
        if used + cw > width {
            return s.split_at(idx);
        }
        used += cw;
    }
    (s, "")
}

/// The prefix continuation lines get, so wrapped text keeps its visual column.
///
/// A code-block line repeats its `│ ` gutter verbatim, which keeps the drawn box
/// closed; every other marker (bullets, task boxes, blockquote bars, ordered
/// list numbers) is replaced by blanks so the continuation lines up under the
/// text of the first line instead of under its marker.
fn continuation_prefix(line: &Line<'_>) -> Span<'static> {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let indent_len = text.chars().take_while(|c| *c == ' ').count();
    let indent = " ".repeat(indent_len);
    let rest = &text[indent_len..];

    const GUTTER: &str = "│ ";
    if rest.starts_with(GUTTER) {
        // Keep the gutter, and its colour, on every folded row.
        let style = line.spans.first().map(|s| s.style).unwrap_or_default();
        return Span::styled(format!("{indent}{GUTTER}"), style);
    }

    const MARKERS: &[&str] = &["• ", "☑ ", "☐ ", "▎ ", "- ", "* "];
    for marker in MARKERS {
        if rest.starts_with(marker) {
            return Span::raw(format!("{}{}", indent, " ".repeat(str_width(marker))));
        }
    }

    // Ordered lists: "12. "
    if let Some(dot) = rest.find(". ") {
        let num = &rest[..dot];
        if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
            return Span::raw(format!("{}{}", indent, " ".repeat(dot + 2)));
        }
    }

    Span::raw(indent)
}

/// A run of characters sharing one style, either all blanks or none.
struct WrapToken {
    text: String,
    style: Style,
    is_space: bool,
    /// The link this run belongs to, if the user can activate it.
    url: Option<String>,
}

fn tokenize(line: &Line<'_>, urls: &[Option<String>]) -> Vec<WrapToken> {
    let mut tokens = Vec::new();
    for (span_index, span) in line.spans.iter().enumerate() {
        let url = urls.get(span_index).cloned().flatten();
        let mut chunk = String::new();
        let mut chunk_is_space = false;
        for ch in span.content.chars() {
            let is_space = ch == ' ' || ch == '\t';
            if !chunk.is_empty() && is_space != chunk_is_space {
                tokens.push(WrapToken {
                    text: std::mem::take(&mut chunk),
                    style: span.style,
                    is_space: chunk_is_space,
                    url: url.clone(),
                });
            }
            chunk_is_space = is_space;
            chunk.push(ch);
        }
        if !chunk.is_empty() {
            tokens.push(WrapToken {
                text: chunk,
                style: span.style,
                is_space: chunk_is_space,
                url,
            });
        }
    }
    tokens
}

/// One wrapped row, with a link target for each span.
#[derive(Default)]
struct FoldedRow {
    spans: Vec<Span<'static>>,
    urls: Vec<Option<String>>,
}

/// Fold a styled line that carries no links.
///
/// The tests for #54 call this so a line with no URL keeps the same fold as
/// before link targets were threaded through. Production folding goes through
/// [`wrap_linked`].
#[cfg(test)]
fn wrap_line(line: &Line<'static>, width: usize) -> Vec<Line<'static>> {
    wrap_linked(line, &[], width).0
}

/// Fold `line`, keeping each span's link target beside it.
///
/// A `width` of 0 means "unknown width" and leaves the line untouched. The
/// returned URL rows line up with the spans of the returned lines, so a click
/// can find the target after the fold (#75). An empty `urls` means no span is
/// a link.
fn wrap_linked(
    line: &Line<'static>,
    urls: &[Option<String>],
    width: usize,
) -> (Vec<Line<'static>>, Vec<Vec<Option<String>>>) {
    let mut urls = urls.to_vec();
    urls.resize(line.spans.len(), None);

    if width == 0 || line.width() <= width {
        return (vec![line.clone()], vec![urls]);
    }

    let prefix = continuation_prefix(line);
    let prefix_width = str_width(&prefix.content);
    // A prefix eating half the line would leave no usable room for the text.
    let (prefix, prefix_width) = if prefix_width * 2 >= width {
        (Span::raw(""), 0)
    } else {
        (prefix, prefix_width)
    };

    let mut folded: Vec<FoldedRow> = Vec::new();
    let mut current = FoldedRow::default();
    let mut current_width = 0usize;

    for token in tokenize(line, &urls) {
        let mut remaining: &str = &token.text;
        loop {
            let limit = if folded.is_empty() {
                width
            } else {
                width - prefix_width
            };

            if token.is_space {
                // Blanks never open a continuation line (the leading indent of
                // the very first line is text, not a fold artefact), and never
                // overflow one.
                let opens_a_fold = current.spans.is_empty() && !folded.is_empty();
                if !opens_a_fold && current_width + str_width(remaining) <= limit {
                    current_width += str_width(remaining);
                    current
                        .spans
                        .push(Span::styled(remaining.to_string(), token.style));
                    current.urls.push(token.url.clone());
                }
                break;
            }

            let token_width = str_width(remaining);
            if current_width + token_width <= limit {
                current
                    .spans
                    .push(Span::styled(remaining.to_string(), token.style));
                current.urls.push(token.url.clone());
                current_width += token_width;
                break;
            }

            if current_width > 0 {
                // Try the word again on a fresh line.
                folded.push(std::mem::take(&mut current));
                current_width = 0;
                continue;
            }

            // The word alone is wider than the line: split it mid-word, taking
            // at least one character so this never spins.
            let (head, tail) = split_at_width(remaining, limit);
            let (head, tail) = if head.is_empty() {
                let idx = remaining
                    .char_indices()
                    .nth(1)
                    .map_or(remaining.len(), |(i, _)| i);
                remaining.split_at(idx)
            } else {
                (head, tail)
            };
            current
                .spans
                .push(Span::styled(head.to_string(), token.style));
            current.urls.push(token.url.clone());
            folded.push(std::mem::take(&mut current));
            current_width = 0;
            remaining = tail;
            if remaining.is_empty() {
                break;
            }
        }
    }

    if !current.spans.is_empty() || folded.is_empty() {
        folded.push(current);
    }

    let rows = folded.into_iter().enumerate().map(|(i, row)| {
        if i == 0 || prefix_width == 0 {
            (Line::from(row.spans), row.urls)
        } else {
            let mut spans = Vec::with_capacity(row.spans.len() + 1);
            let mut row_urls = Vec::with_capacity(row.urls.len() + 1);
            spans.push(prefix.clone());
            row_urls.push(None);
            spans.extend(row.spans);
            row_urls.extend(row.urls);
            (Line::from(spans), row_urls)
        }
    });
    rows.unzip()
}

/// Point stdin back at the terminal when the document arrived through a pipe.
///
/// macOS only, because the defect is: with the document on stdin, crossterm
/// falls back to `/dev/tty` for the keyboard, and `/dev/tty` is a *clone*
/// device the kernel refuses to register with kqueue — `EVFILT_READ` returns
/// `EINVAL`. mio's registration fails, `UnixInternalEventSource::new` returns
/// an error crossterm swallows, and the first key read reports "Failed to
/// initialize input reader", after the document has already been drawn.
/// Opening the real device instead (`/dev/ttys004`) registers fine.
///
/// Linux is deliberately left alone: `/dev/tty` works with epoll there, and
/// this swap would replace the process's *controlling* terminal with whatever
/// terminal stdout happens to point at — not necessarily the same one.
///
/// Scope: this leaks the old descriptor 0 rather than restoring it, which is
/// fine for mdr — the piped document has already been read into a file, one
/// backend runs, and the process exits after it. It is not a routine something
/// else should call.
#[cfg(target_os = "macos")]
fn reattach_stdin_to_terminal() {
    use std::io::IsTerminal;

    if io::stdin().is_terminal() {
        return;
    }

    // `ttyname_r` rather than `ttyname`: POSIX does not require the latter to be
    // thread-safe, and it returns a pointer into a static buffer.
    let mut buffer = [0_i8; libc::PATH_MAX as usize];
    // SAFETY: the buffer is owned here and its real length is passed, so
    // `ttyname_r` cannot write past it.
    let rc = unsafe {
        libc::ttyname_r(
            libc::STDOUT_FILENO,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if rc != 0 {
        crate::vlog!("stdin not reattached: no terminal on stdout (ttyname_r: {rc})");
        return;
    }

    // SAFETY: `ttyname_r` returned success, so the buffer holds a NUL-terminated
    // path; the descriptor is closed unless it becomes stdin.
    unsafe {
        let fd = libc::open(buffer.as_ptr().cast(), libc::O_RDWR);
        if fd < 0 {
            crate::vlog!("stdin not reattached: {}", std::io::Error::last_os_error());
            return;
        }
        if libc::dup2(fd, libc::STDIN_FILENO) < 0 {
            crate::vlog!("stdin not reattached: {}", std::io::Error::last_os_error());
        } else {
            crate::vlog!(
                "stdin reattached to {}",
                std::ffi::CStr::from_ptr(buffer.as_ptr().cast()).to_string_lossy()
            );
        }
        if fd != libc::STDIN_FILENO {
            libc::close(fd);
        }
    }
}

pub fn run(file_path: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let content = std::fs::read_to_string(&file_path)?;
    let toc_entries = toc::extract_toc(&content);

    // Bail out if stdout is not a TTY. On Unix, enable_raw_mode() errors on a
    // pipe so the loop never starts; on Windows it succeeds and the event poll
    // would spin forever (which previously hung CI for 6h).
    if !io::stdout().is_terminal() {
        return Err("tui backend requires a terminal (stdout is not a TTY)".into());
    }

    // `cat doc.md | mdr --backend tui` leaves stdin on the pipe, and the keys
    // have to come from somewhere else.
    #[cfg(target_os = "macos")]
    reattach_stdin_to_terminal();

    // Setup terminal. Everything past this point runs with the terminal in raw
    // mode and on the alternate screen, so the restore has to happen on every
    // way out — including an early `?` and a panic, which a plain cleanup at the
    // end of the function misses. A failure to read an event used to leave the
    // user's shell raw and stuck on the alternate screen.
    enable_raw_mode()?;
    // Armed here, not after the `execute!` below: that call can fail, and it
    // would leave the terminal raw with nothing to put it back.
    let _restore = TerminalRestore;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // The picker is deliberately *not* initialized here: detecting the image
    // protocol means writing a query to the terminal and waiting for its answer,
    // which costs a full two-second timeout on terminals that never reply (#58).
    // The document is drawn first, and the query only happens for documents that
    // actually have something to draw.
    let needs_picker = document_needs_picker(&content);
    let rendered = build_content_elements(&content, &file_path, &None, 0);
    let watch = crate::core::watcher::watch_file(&file_path)?;

    let mut app = TuiApp {
        content,
        rendered,
        toc_entries,
        file_path,
        watch,
        picker: None,
        picker_queried: false,
        content_width: 0,
        content_height: 0,
        line_numbers: false,
        goto_mode: false,
        goto_input: String::new(),
        viewport: ContentViewport::default(),
        scroll_offset: 0,
        toc_selected: 0,
        focus_toc: false,
        should_quit: false,
        search_mode: false,
        search_query: String::new(),
        search_matches: Vec::new(),
        current_match_idx: 0,
    };

    // Show the document immediately, then pay for the capability query — and
    // only when the document has an image or a diagram to display.
    terminal.draw(|f| ui(f, &mut app))?;
    if needs_picker {
        ensure_picker(&mut app);
        if app.picker.is_some() {
            // Only worth re-rendering when the terminal can actually draw pixels.
            rebuild_rendered(&mut app);
        }
        // The query talks to the terminal behind ratatui's back; repaint from
        // scratch so a stray reply cannot be left on screen.
        terminal.clear()?;
    }

    // Main loop
    loop {
        terminal.draw(|f| ui(f, &mut app))?;

        // Check for file changes
        if app.watch.changes().try_recv().is_ok() {
            while app.watch.changes().try_recv().is_ok() {}
            if let Ok(new_content) = std::fs::read_to_string(&app.file_path) {
                app.toc_entries = toc::extract_toc(&new_content);
                if document_needs_picker(&new_content) {
                    ensure_picker(&mut app);
                }
                app.content = new_content;
                rebuild_rendered(&mut app);
            }
        }

        // Poll events with 100ms timeout for file watching
        if event::poll(std::time::Duration::from_millis(100))? {
            let ev = event::read()?;
            // Handle mouse scroll
            if let Event::Mouse(mouse) = &ev {
                match mouse.kind {
                    MouseEventKind::ScrollDown => {
                        app.scroll_offset = app.scroll_offset.saturating_add(3);
                    }
                    MouseEventKind::ScrollUp => {
                        app.scroll_offset = app.scroll_offset.saturating_sub(3);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let hit = content_cell(
                            mouse.column,
                            mouse.row,
                            app.viewport.area,
                            app.viewport.scroll,
                        )
                        .and_then(|(row, column)| link_under(&app.rendered, row, column));
                        if let Some(url) = hit {
                            follow_link(&mut app, &url);
                        }
                    }
                    _ => {}
                }
            }
            if let Event::Key(key) = ev {
                handle_key(&mut app, key);
            }
        }

        if app.should_quit {
            break;
        }
    }

    // Restore terminal
    // The terminal is restored by `_restore` going out of scope, here and on
    // every early return above it.
    Ok(())
}

/// Act on a key event.
///
/// Only a press and a repeat act. crossterm 0.29 delivers a release event for
/// every key on Windows (see its changelog: "Add key release event for
/// windows"), so acting on releases ran every action twice (#83). A repeat
/// still acts: holding a key down is how auto-repeat — and the kitty keyboard
/// protocol — scrolls a document.
/// The document row a line of the source file starts at.
///
/// The rows the elements before it take are the rows it starts after.
fn row_of_source_line(elements: &[ContentElement], line: usize) -> Option<usize> {
    let mut row = 0;
    for element in elements {
        if let ContentElement::TextLine(text) = element
            && text.number == line
        {
            return Some(row);
        }
        row += element.row_height();
    }
    None
}

/// How many rows a page of the document is.
///
/// The terminal decides how tall a page really is; this is the step the keys
/// use, and half of it is the half-page step.
const PAGE: usize = 20;

fn handle_key(app: &mut TuiApp, key: KeyEvent) {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return;
    }

    // A line number is being typed: every key goes to the prompt.
    if app.goto_mode {
        match key.code {
            KeyCode::Esc => {
                app.goto_mode = false;
                app.goto_input.clear();
            }
            KeyCode::Enter => {
                let wanted = app.goto_input.parse::<usize>().ok();
                app.goto_mode = false;
                app.goto_input.clear();
                if let Some(line) = wanted
                    && let Some(row) = row_of_source_line(&app.rendered, line)
                {
                    app.scroll_offset = row;
                }
            }
            KeyCode::Backspace => {
                app.goto_input.pop();
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                app.goto_input.push(c);
            }
            _ => {}
        }
        return;
    }

    if app.search_mode {
        match key.code {
            KeyCode::Esc => {
                app.search_mode = false;
                app.search_query.clear();
                app.search_matches.clear();
                app.current_match_idx = 0;
            }
            KeyCode::Enter => {
                if !app.search_matches.is_empty() {
                    app.current_match_idx = (app.current_match_idx + 1) % app.search_matches.len();
                    app.scroll_offset = app.search_matches[app.current_match_idx];
                }
            }
            KeyCode::Backspace => {
                app.search_query.pop();
                update_search_matches(app);
            }
            KeyCode::Char(c) => {
                app.search_query.push(c);
                update_search_matches(app);
            }
            _ => {}
        }
    } else {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            KeyCode::Char('t') if is_theme_toggle(key.code, key.modifiers) => {
                // The terminal owns its background, so a theme here
                // is the colours code blocks are highlighted in.
                // They are baked into the spans when the document
                // is built, so the flip has to rebuild it.
                toggle_syntax_theme();
                rebuild_rendered(app);
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.should_quit = true;
            }
            KeyCode::Char('/') => {
                app.search_mode = true;
            }
            // A line number to jump to, the way less takes one.
            KeyCode::Char(':') => {
                app.goto_mode = true;
                app.goto_input.clear();
            }
            // The source line numbers, in a gutter.
            KeyCode::Char('l') => {
                app.line_numbers = !app.line_numbers;
            }
            KeyCode::Char('n') => {
                if !app.search_matches.is_empty() {
                    app.current_match_idx = (app.current_match_idx + 1) % app.search_matches.len();
                    app.scroll_offset = app.search_matches[app.current_match_idx];
                }
            }
            KeyCode::Char('N') => {
                if !app.search_matches.is_empty() {
                    app.current_match_idx = if app.current_match_idx == 0 {
                        app.search_matches.len() - 1
                    } else {
                        app.current_match_idx - 1
                    };
                    app.scroll_offset = app.search_matches[app.current_match_idx];
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.focus_toc {
                    if app.toc_selected < app.toc_entries.len().saturating_sub(1) {
                        app.toc_selected += 1;
                    }
                } else {
                    app.scroll_offset = app.scroll_offset.saturating_add(1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if app.focus_toc {
                    app.toc_selected = app.toc_selected.saturating_sub(1);
                } else {
                    app.scroll_offset = app.scroll_offset.saturating_sub(1);
                }
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                app.scroll_offset = app.scroll_offset.saturating_add(PAGE);
            }
            KeyCode::PageUp => {
                app.scroll_offset = app.scroll_offset.saturating_sub(PAGE);
            }
            // Half a page, the way Emacs and less scroll.
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.scroll_offset = app.scroll_offset.saturating_add(PAGE / 2);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.scroll_offset = app.scroll_offset.saturating_sub(PAGE / 2);
            }
            // A page, the way less scrolls. `Ctrl+F` was the search here; it is
            // now a page down, and `/` still opens the search.
            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.scroll_offset = app.scroll_offset.saturating_sub(PAGE);
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.scroll_offset = app.scroll_offset.saturating_add(PAGE);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                app.scroll_offset = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                // The last *page*, not the last row: the offset is clamped to
                // the last page on every frame, so an offset past it would
                // sit there, and scrolling up would look like nothing
                // happened until it fell below the clamp on its own (#100).
                let total_rows = total_content_rows(&app.rendered);
                app.scroll_offset = total_rows.saturating_sub(app.content_height);
            }
            KeyCode::Tab => {
                app.focus_toc = !app.focus_toc;
            }
            KeyCode::Enter if app.focus_toc => {
                if let Some(offset) =
                    find_heading_row(&app.rendered, &app.toc_entries, app.toc_selected)
                {
                    app.scroll_offset = offset;
                    app.focus_toc = false;
                }
            }
            _ => {}
        }
    }
}

/// Puts the terminal back the way it was found, whatever happens on the way out.
struct TerminalRestore;

impl Drop for TerminalRestore {
    fn drop(&mut self) {
        // Nothing useful can be done about a failure here: the process is on its
        // way out, and the message would land on a terminal that may still be
        // raw. Each step is attempted regardless of the previous one's outcome.
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            crossterm::cursor::Show
        );
    }
}

struct TuiApp {
    content: String,
    rendered: Vec<ContentElement>,
    toc_entries: Vec<TocEntry>,
    file_path: PathBuf,
    /// Kept for its lifetime, not only its channel: dropping it stops the watch.
    watch: Watch,
    /// The terminal's image protocol, once it has been asked for. `None` means
    /// either "not asked yet" or "the terminal cannot display images"; the
    /// `picker_queried` flag tells the two apart.
    picker: Option<Picker>,
    picker_queried: bool,
    /// Width the text is currently wrapped to, in columns. 0 until the first
    /// frame tells us how wide the content panel really is.
    content_width: usize,
    /// Height of the content panel, in rows. 0 until the first frame tells
    /// us how tall it really is: the last page of the document depends on it.
    content_height: usize,
    /// Whether the source line numbers are drawn in a gutter.
    line_numbers: bool,
    /// Whether the reader is typing a line number to jump to.
    goto_mode: bool,
    /// The line number being typed.
    goto_input: String,
    /// Where the document was drawn on the last frame, and which document row
    /// sat at the top of that pane. A click is mapped through it.
    viewport: ContentViewport,
    scroll_offset: usize,
    toc_selected: usize,
    focus_toc: bool,
    should_quit: bool,
    search_mode: bool,
    search_query: String,
    search_matches: Vec<usize>,
    current_match_idx: usize,
}

/// Ask the terminal which image protocol it speaks, at most once per run.
///
/// `Picker::from_query_stdio()` writes an escape sequence and blocks until the
/// terminal answers — two seconds on terminals that never do. Calling it lazily
/// keeps that cost out of the startup path of text-only documents (#58).
fn ensure_picker(app: &mut TuiApp) {
    if app.picker_queried {
        return;
    }
    app.picker_queried = true;
    app.picker = Picker::from_query_stdio().ok();
}

/// Rebuild the rendered elements from the current document content.
fn rebuild_rendered(app: &mut TuiApp) {
    let content = std::mem::take(&mut app.content);
    app.rendered = build_content_elements(
        &content,
        &app.file_path,
        &app.picker,
        app.content_width as u16,
    );
    rewrap_elements(&mut app.rendered, app.content_width);
    app.content = content;
}

/// Row offsets of the lines matching `query`, in the current wrapped layout.
///
/// Offsets are counted in *rendered* rows, wrapped height included, so that
/// scrolling to a match lands on it (#54).
fn compute_search_matches(elements: &[ContentElement], query: &str) -> Vec<usize> {
    let mut matches = Vec::new();
    if query.is_empty() {
        return matches;
    }
    let query_lower = query.to_lowercase();
    let mut row_offset: usize = 0;
    for element in elements {
        if let ContentElement::TextLine(text) | ContentElement::ImagePlaceholder(text) = element
            && text.text().to_lowercase().contains(&query_lower)
        {
            matches.push(row_offset);
        }
        row_offset += element.row_height();
    }
    matches
}

fn update_search_matches(app: &mut TuiApp) {
    app.search_matches = compute_search_matches(&app.rendered, &app.search_query);
    app.current_match_idx = 0;
    // Auto-scroll to first match
    if !app.search_matches.is_empty() {
        app.scroll_offset = app.search_matches[0];
    }
}

/// Calculate the total number of terminal rows occupied by all content elements.
fn total_content_rows(elements: &[ContentElement]) -> usize {
    elements.iter().map(ContentElement::row_height).sum()
}

fn ui(f: &mut Frame, app: &mut TuiApp) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(30), Constraint::Min(1)])
        .split(f.area());

    // TOC sidebar
    let toc_items: Vec<ListItem> = app
        .toc_entries
        .iter()
        .map(|entry| {
            let indent = "  ".repeat((entry.level as usize).saturating_sub(1));
            let style = match entry.level {
                1 => Style::default().fg(Color::Cyan).bold(),
                2 => Style::default().fg(Color::Blue).bold(),
                3 => Style::default().fg(Color::White),
                _ => Style::default().fg(Color::DarkGray),
            };
            ListItem::new(format!("{}{}", indent, entry.text)).style(style)
        })
        .collect();

    let toc_border_style = if app.focus_toc {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let toc = List::new(toc_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(toc_border_style)
                .title(" TOC ")
                .title_style(Style::default().bold()),
        )
        .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::White))
        .highlight_symbol(">> ");

    let mut toc_state = ListState::default();
    if app.focus_toc {
        toc_state.select(Some(app.toc_selected));
    }
    f.render_stateful_widget(toc, chunks[0], &mut toc_state);

    // Main content area
    let content_area = chunks[1];
    let inner_area = Block::default()
        .borders(Borders::ALL)
        .border_style(if !app.focus_toc {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        })
        .title(format!(" {} ", app.file_path.display()))
        .title_style(Style::default().bold())
        .inner(content_area);

    // Fold the text to the panel width, and only when that width changes: the
    // wrapped height feeds every scroll offset below (#54).
    // The gutter, when the source line numbers are drawn: one column per
    // digit of the last line of the file, and a space after it.
    let gutter = if app.line_numbers {
        let last = app
            .rendered
            .iter()
            .filter_map(|element| match element {
                ContentElement::TextLine(text) => Some(text.number),
                _ => None,
            })
            .filter(|number| *number > 0)
            .max()
            .unwrap_or(1);
        last.to_string().len() as u16 + 1
    } else {
        0
    };
    // The text gets what the gutter does not: it is wrapped to the width it
    // really has.
    let text_area = Rect {
        x: inner_area.x + gutter,
        width: inner_area.width.saturating_sub(gutter),
        ..inner_area
    };

    if text_area.width as usize != app.content_width {
        app.content_width = text_area.width as usize;
        rewrap_elements(&mut app.rendered, app.content_width);
        // The images are encoded for the width of the pane, so they are
        // encoded again for the new one. Their height changes with it, and
        // that height feeds the scroll offsets too.
        reencode_images(&mut app.rendered, &app.picker, text_area.width);
        app.search_matches = compute_search_matches(&app.rendered, &app.search_query);
        if app.current_match_idx >= app.search_matches.len() {
            app.current_match_idx = 0;
        }
    }

    let content_height = inner_area.height as usize;
    // The last page of the document is the last row minus the height of the
    // panel, so the height is part of what the keys need.
    app.content_height = content_height;
    let total_rows = total_content_rows(&app.rendered);
    let max_scroll = total_rows.saturating_sub(content_height);
    let scroll = app.scroll_offset.min(max_scroll);
    app.viewport = ContentViewport {
        area: text_area,
        scroll,
    };

    // Draw the border block first
    let scroll_info = format!(" {}/{} ", scroll + 1, total_rows.max(1));
    let border_block = Block::default()
        .borders(Borders::ALL)
        .border_style(if !app.focus_toc {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        })
        .title(format!(" {} ", app.file_path.display()))
        .title_style(Style::default().bold())
        .title_bottom(Line::from(scroll_info).right_aligned());
    f.render_widget(border_block, content_area);

    // Now render content elements within the inner area, respecting scroll offset
    render_content_elements(
        f,
        inner_area,
        gutter,
        &mut app.rendered,
        scroll,
        &app.search_matches,
        app.current_match_idx,
    );

    // Bottom bar
    let bar_text = if app.goto_mode {
        format!(" :{}  [Enter: go | Esc: close]", app.goto_input)
    } else if app.search_mode {
        let match_info = if app.search_matches.is_empty() {
            if app.search_query.is_empty() {
                String::new()
            } else {
                " (no matches)".to_string()
            }
        } else {
            format!(
                " ({}/{})",
                app.current_match_idx + 1,
                app.search_matches.len()
            )
        };
        format!(
            " /{}{}  [Enter: next | Esc: close]",
            app.search_query, match_info
        )
    } else if !app.search_matches.is_empty() {
        format!(
            " Search: '{}' ({}/{})  [n/N: next/prev | /: search]",
            app.search_query,
            app.current_match_idx + 1,
            app.search_matches.len()
        )
    } else {
        help_bar(usize::from(content_area.width.saturating_sub(2)))
    };

    // The bar is one row inside the content area's borders, so it needs both a
    // row to sit on and a column to occupy: `y + height - 1` used to underflow
    // and panic on a terminal reporting a height of zero, and `x + 1` lands
    // outside an area no wider than its own borders.
    //
    // The width is a column count, so the bar is measured in columns rather
    // than in `str::len` bytes, which overstate anything outside ASCII. That is
    // visible, not merely pedantic: an accented search query used to give the
    // bar two cells per character more than it draws, and its background was
    // painted over them.
    let available = content_area.width.saturating_sub(2);
    if content_area.height > 0 && available > 0 {
        // Clipped to the available columns while still `usize`, so the result
        // is known to fit and the conversion cannot fail or saturate.
        let wanted = Line::from(bar_text.as_str()).width();
        let width = u16::try_from(wanted.min(usize::from(available)))
            .expect("clipped to a u16 above, so it fits");
        let help_area = Rect {
            x: content_area.x + 1,
            y: content_area.bottom() - 1,
            width,
            height: 1,
        };

        let bar_style = if app.search_mode || app.goto_mode {
            Style::default()
                .fg(Color::Yellow)
                .bg(Color::Rgb(40, 40, 40))
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let help_widget = Paragraph::new(bar_text).style(bar_style);
        f.render_widget(help_widget, help_area);
    }
}

/// Render content elements into the given area, handling scroll offset.
/// This function iterates through elements, skipping rows according to the scroll offset,
/// and renders visible text lines and images. Search matches are highlighted.
fn render_content_elements(
    f: &mut Frame,
    inner: Rect,
    gutter: u16,
    elements: &mut [ContentElement],
    scroll: usize,
    search_matches: &[usize],
    current_match: usize,
) {
    // The height of the panel is the height of the area it is drawn in.
    let content_height = inner.height as usize;
    // The text starts after the gutter, and the numbers are drawn in it.
    let area = Rect {
        x: inner.x + gutter,
        width: inner.width.saturating_sub(gutter),
        ..inner
    };
    let mut rows_skipped: usize = 0;
    let mut y_offset: u16 = 0;
    let available_height = content_height as u16;
    // Track absolute row offset for each element (independent of scroll)
    let mut absolute_row: usize = 0;

    for element in elements.iter_mut() {
        if y_offset >= available_height {
            break;
        }

        let elem_height = element.row_height();
        let current_absolute_row = absolute_row;
        absolute_row += elem_height;

        // Check if this element is before the scroll window
        if rows_skipped + elem_height <= scroll {
            rows_skipped += elem_height;
            continue;
        }

        // This element is at least partially visible
        let skip_within = scroll.saturating_sub(rows_skipped);
        rows_skipped += elem_height;

        match element {
            ContentElement::TextLine(text) | ContentElement::ImagePlaceholder(text) => {
                // A search hit is recorded at the first row of the logical line,
                // so every one of its wrapped rows is highlighted together.
                let is_match = search_matches.contains(&current_absolute_row);
                let is_current =
                    is_match && search_matches.get(current_match) == Some(&current_absolute_row);

                let mut first_row = true;
                for line in text.lines.iter().skip(skip_within) {
                    if y_offset >= available_height {
                        break;
                    }
                    // The number of the line of the file, on its first row.
                    if gutter > 0 && first_row && text.number > 0 {
                        let number = Rect {
                            x: inner.x,
                            y: area.y + y_offset,
                            width: gutter.saturating_sub(1),
                            height: 1,
                        };
                        f.render_widget(
                            Paragraph::new(text.number.to_string())
                                .right_aligned()
                                .style(Style::default().fg(Color::DarkGray)),
                            number,
                        );
                    }
                    first_row = false;
                    let line_area = Rect {
                        x: area.x,
                        y: area.y + y_offset,
                        width: area.width,
                        height: 1,
                    };
                    let rendered = if is_match {
                        highlight_line(line, is_current)
                    } else {
                        line.clone()
                    };
                    f.render_widget(Paragraph::new(rendered), line_area);
                    y_offset += 1;
                }
            }
            ContentElement::Image {
                protocol, height, ..
            } => {
                // The image is drawn at its own size and clipped by the pane:
                // the rows that stay visible are the rows the image had before
                // the scroll, instead of the picture being squeezed into the
                // strip that is left (#13).
                let visible_height = (*height as usize).saturating_sub(skip_within) as u16;
                if visible_height == 0 {
                    continue;
                }
                let remaining = available_height - y_offset;
                if remaining == 0 {
                    break;
                }
                let img_area = Rect {
                    x: area.x,
                    y: area.y + y_offset,
                    width: area.width,
                    height: remaining,
                };
                // The position is relative to the area: the rows of the image
                // that are above the pane are cut. The offset is bounded by
                // the height of the image, which `SignedPosition` holds as an
                // `i16`.
                let offset = skip_within.min(i16::MAX as usize) as i16;
                let position = SignedPosition::from((0, -offset));
                f.render_widget(SlicedImage::new(protocol, position), img_area);
                y_offset += visible_height.min(remaining);
            }
        }
    }
}

/// Repaint a line with the search highlight, keeping each span's own styling.
fn highlight_line(line: &Line<'static>, is_current: bool) -> Line<'static> {
    Line::from(
        line.spans
            .iter()
            .map(|s| {
                let style = if is_current {
                    s.style.bg(Color::Yellow).fg(Color::Black)
                } else {
                    s.style.bg(Color::Rgb(80, 80, 0))
                };
                Span::styled(s.content.clone(), style)
            })
            .collect::<Vec<_>>(),
    )
}

/// Find the row offset where a heading appears in the rendered output.
fn find_heading_row(
    elements: &[ContentElement],
    toc_entries: &[TocEntry],
    toc_index: usize,
) -> Option<usize> {
    let entry = toc_entries.get(toc_index)?;
    let search_text = &entry.text;
    let mut row_offset: usize = 0;

    for element in elements {
        if let ContentElement::TextLine(text) | ContentElement::ImagePlaceholder(text) = element
            && text.text().contains(search_text)
        {
            return Some(row_offset);
        }
        row_offset += element.row_height();
    }

    None
}

/// Where the document pane was drawn, so a mouse cell can be turned back into
/// a document position.
#[derive(Clone, Copy, Default)]
struct ContentViewport {
    area: Rect,
    /// Document row drawn at the top of `area`.
    scroll: usize,
}

/// The document row and column under a terminal cell, when that cell is inside
/// the content pane.
fn content_cell(column: u16, row: u16, area: Rect, scroll: usize) -> Option<(usize, usize)> {
    if area.width == 0 || area.height == 0 || column < area.x || row < area.y {
        return None;
    }
    let col = usize::from(column - area.x);
    let y = usize::from(row - area.y);
    if col >= usize::from(area.width) || y >= usize::from(area.height) {
        return None;
    }
    Some((scroll + y, col))
}

/// The link target drawn at `row`/`column` of the document, if that cell is a link.
fn link_under(elements: &[ContentElement], row: usize, column: usize) -> Option<String> {
    let mut y = 0usize;
    for element in elements {
        let height = element.row_height();
        if row < y + height {
            let within = row - y;
            let (line, urls) = match element {
                ContentElement::TextLine(text) | ContentElement::ImagePlaceholder(text) => {
                    (text.lines.get(within)?, text.line_urls.get(within)?)
                }
                ContentElement::Image { .. } => return None,
            };
            let mut x = 0usize;
            for (span, url) in line.spans.iter().zip(urls.iter()) {
                let width = span.width();
                if column < x + width {
                    return url.clone();
                }
                x += width;
            }
            return None;
        }
        y += height;
    }
    None
}

/// The row a `#fragment` should scroll to, using the same anchors as the TOC.
fn row_for_anchor(elements: &[ContentElement], toc: &[TocEntry], fragment: &str) -> Option<usize> {
    let index = toc.iter().position(|entry| entry.anchor == fragment)?;
    find_heading_row(elements, toc, index)
}

fn follow_link(app: &mut TuiApp, url: &str) {
    use crate::core::links::{NavDecision, navigation_decision, open_in_system_browser};
    match navigation_decision(url, &app.file_path) {
        NavDecision::OpenExternally(url) => open_in_system_browser(&url),
        NavDecision::OpenDocument(path) => open_linked_document(app, path),
        NavDecision::Anchor(fragment) => {
            if let Some(row) = row_for_anchor(&app.rendered, &app.toc_entries, &fragment) {
                app.scroll_offset = row;
                app.focus_toc = false;
            }
        }
        NavDecision::Allow | NavDecision::Block => {}
    }
}

fn open_linked_document(app: &mut TuiApp, path: PathBuf) {
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let Ok(content) = std::fs::read_to_string(&canonical) else {
        crate::vlog!("cannot open linked document: {}", canonical.display());
        return;
    };
    app.file_path = canonical;
    app.watch = crate::core::watcher::watch_file(&app.file_path).unwrap_or_else(|err| {
        crate::vlog!("cannot watch {}: {err}", app.file_path.display());
        Watch::idle()
    });
    app.toc_entries = toc::extract_toc(&content);
    app.scroll_offset = 0;
    app.toc_selected = 0;
    app.focus_toc = false;
    app.search_mode = false;
    app.search_query.clear();
    app.search_matches.clear();
    app.current_match_idx = 0;
    if document_needs_picker(&content) {
        ensure_picker(app);
    }
    app.content = content;
    rebuild_rendered(app);
}

/// The most rows an image may take in the document.
const MAX_IMAGE_ROWS: u16 = 40;

/// The width the images are encoded for before the pane width is known.
///
/// The pane width is only known after the first frame, and the images are
/// encoded before it: a nominal width keeps them sane until then.
const NOMINAL_IMAGE_WIDTH: u16 = 100;

/// The size, in cells, an image is drawn at.
///
/// The image keeps its proportions and is never enlarged: it is scaled down
/// to fit the width of the pane and to at most [`MAX_IMAGE_ROWS`] rows. The
/// size never depends on the scroll — the image is drawn once and clipped by
/// the pane, so what stays visible is what was there before the scroll.
fn image_cell_size(picker: &Picker, image: &image::DynamicImage, max_width: u16) -> Size {
    let natural = Resize::natural_size(image, picker.font_size());
    if natural.width == 0 || natural.height == 0 {
        return Size::new(1, 1);
    }
    let max_width = if max_width == 0 {
        NOMINAL_IMAGE_WIDTH
    } else {
        max_width
    };
    let width = natural.width.min(max_width);
    let height = natural.height.min(MAX_IMAGE_ROWS);
    // Scale down to fit the box, keeping the proportions. Never up.
    let scale = (f64::from(width) / f64::from(natural.width))
        .min(f64::from(height) / f64::from(natural.height))
        .min(1.0);
    Size::new(
        ((f64::from(natural.width) * scale).round() as u16).max(1),
        ((f64::from(natural.height) * scale).round() as u16).max(1),
    )
}

/// Encode an image for a pane of `width` columns.
///
/// The protocol is built once, for that size: it is what makes the image
/// clipped rather than re-fitted on every scroll.
fn encode_image(
    picker: &Picker,
    image: image::DynamicImage,
    width: u16,
) -> Option<(image::DynamicImage, Box<SlicedProtocol>, u16)> {
    let size = image_cell_size(picker, &image, width);
    let protocol =
        SlicedProtocol::new_with_resize(picker, image.clone(), size, Resize::Fit(None)).ok()?;
    let height = protocol.size().height;
    Some((image, Box::new(protocol), height))
}

/// Encode the images again for a new pane width.
///
/// The size of an image depends on the width of the pane, so the protocol is
/// built again. The decoded image is kept for that.
fn reencode_images(elements: &mut [ContentElement], picker: &Option<Picker>, width: u16) {
    let Some(picker) = picker else {
        return;
    };
    for element in elements.iter_mut() {
        if let ContentElement::Image {
            image,
            protocol,
            height,
            ..
        } = element
        {
            let Some((_, encoded, new_height)) = encode_image(picker, image.clone(), width) else {
                continue;
            };
            *height = new_height;
            *protocol = encoded;
        }
    }
}

/// Build content elements from markdown, loading images where possible.
fn build_content_elements(
    content: &str,
    file_path: &PathBuf,
    picker: &Option<Picker>,
    width: u16,
) -> Vec<ContentElement> {
    let text_lines = markdown_to_lines_with_images(content);
    let canonical_file = std::fs::canonicalize(file_path).unwrap_or_else(|_| {
        std::env::current_dir().map_or_else(|_| file_path.clone(), |cwd| cwd.join(file_path))
    });
    // A piped document lives in a temp file; its images do not.
    let base_dir = crate::core::document_base_dir(&canonical_file);
    let base_dir = base_dir.as_path();

    let mut elements = Vec::new();
    for item in text_lines {
        match item {
            ParsedLine::Text(text) => {
                elements.push(ContentElement::TextLine(WrappedText::with_links(
                    text.line,
                    text.urls,
                    text.number,
                )));
            }
            ParsedLine::MermaidRef { source } => {
                // Try to render mermaid diagram as an image
                match crate::core::mermaid::render_mermaid_to_svg(&source) {
                    Ok(svg) => {
                        match rasterize_svg(&svg) {
                            Ok(dyn_img) => {
                                if let Some(picker) = picker {
                                    match encode_image(picker, dyn_img, width) {
                                        Some((image, protocol, height)) => {
                                            elements.push(ContentElement::Image {
                                                image,
                                                protocol,
                                                _alt: "mermaid diagram".to_string(),
                                                height,
                                            });
                                        }
                                        None => {
                                            push_mermaid_fallback_code(&mut elements, &source);
                                        }
                                    }
                                } else {
                                    // No picker: fall back to code block display
                                    push_mermaid_fallback_code(&mut elements, &source);
                                }
                            }
                            Err(_) => {
                                push_mermaid_fallback_code(&mut elements, &source);
                            }
                        }
                    }
                    Err(_) => {
                        push_mermaid_fallback_code(&mut elements, &source);
                    }
                }
            }
            ParsedLine::ImageRef { alt, url } => {
                if let Some(picker) = picker {
                    match load_image(&url, base_dir) {
                        Ok(dyn_img) => {
                            // The image is encoded for the width of the pane, so
                            // it is drawn at its own size and clipped by the
                            // pane — the rows that stay visible while the
                            // document scrolls are the rows it had before.
                            match encode_image(picker, dyn_img, width) {
                                Some((image, protocol, height)) => {
                                    elements.push(ContentElement::Image {
                                        image,
                                        protocol,
                                        _alt: alt,
                                        height,
                                    });
                                }
                                None => push_image_placeholder(&mut elements, &alt),
                            }
                        }
                        Err(_) => {
                            push_image_placeholder(&mut elements, &alt);
                        }
                    }
                } else {
                    // No picker available (terminal doesn't support image protocols or detection failed)
                    push_image_placeholder(&mut elements, &alt);
                }
            }
        }
    }

    elements
}

/// Push the placeholder shown in place of an image that cannot be drawn.
fn push_image_placeholder(elements: &mut Vec<ContentElement>, alt: &str) {
    let label = if alt.is_empty() {
        "image".to_string()
    } else {
        alt.to_string()
    };
    elements.push(ContentElement::ImagePlaceholder(WrappedText::new(
        Line::from(Span::styled(
            format!("[Image: {label}]"),
            Style::default().fg(Color::Magenta).italic(),
        )),
    )));
}

/// Push a mermaid code block as fallback text when rendering fails or no picker is available.
fn push_mermaid_fallback_code(elements: &mut Vec<ContentElement>, source: &str) {
    elements.push(ContentElement::TextLine(WrappedText::new(Line::from(
        Span::styled(
            code_frame_top("mermaid"),
            Style::default().fg(Color::DarkGray),
        ),
    ))));
    for line in source.lines() {
        elements.push(ContentElement::TextLine(WrappedText::new(Line::from(
            Span::styled(format!("│ {line}"), Style::default().fg(Color::Green)),
        ))));
    }
    elements.push(ContentElement::TextLine(WrappedText::new(Line::from(
        Span::styled(CODE_FRAME_BOTTOM, Style::default().fg(Color::DarkGray)),
    ))));
    elements.push(ContentElement::TextLine(WrappedText::new(Line::from(""))));
}

/// What loading an image yields, however it was reached.
type LoadedImage = Result<image::DynamicImage, Box<dyn std::error::Error>>;

/// Load an image from a URL, data URI, or local file path.
/// SVG files are rasterized via resvg/usvg before returning.
fn load_image(
    url: &str,
    base_dir: &std::path::Path,
) -> Result<image::DynamicImage, Box<dyn std::error::Error>> {
    load_image_with(url, base_dir, crate::core::offline(), &load_image_from_http)
}

/// The body of [`load_image`], with the setting and the fetch passed in.
///
/// `--offline` promises that mdr makes no network access at all, and this
/// backend used to reach for a remote image anyway: `core::offline` was not
/// even compiled for it. Both are parameters so a test can prove the promise by
/// counting calls — rather than by pointing at a URL that happens to fail —
/// without touching the process-wide flag the rest of the suite reads.
fn load_image_with(
    url: &str,
    base_dir: &std::path::Path,
    offline: bool,
    fetch: &dyn Fn(&str) -> LoadedImage,
) -> LoadedImage {
    if url.starts_with("data:") {
        // data: URI - decode base64
        load_image_from_data_uri(url)
    } else if url.starts_with("http://") || url.starts_with("https://") {
        if offline {
            return Err("offline: remote images are not fetched".into());
        }
        fetch(url)
    } else {
        // Local file path (resolve relative to markdown file's directory)
        let path = if std::path::Path::new(url).is_absolute() {
            PathBuf::from(url)
        } else {
            base_dir.join(url)
        };
        // Path traversal protection: the image must stay inside the enclosing
        // project (see core::paths), so `../images/logo.png` from `docs/page.md`
        // works while `../../../etc/passwd` does not.
        if path.exists() && !crate::core::paths::is_within_image_root(&path, base_dir) {
            return Err("path traversal blocked: image path escapes the project directory".into());
        }
        crate::core::image_validation::validate_image_file(&path)
            .map_err(|e| format!("invalid image file: {e}"))?;
        // SVG files need rasterization
        if path.extension().and_then(|e| e.to_str()) == Some("svg") {
            let svg_data = std::fs::read_to_string(&path)?;
            return rasterize_svg(&svg_data);
        }
        let img = image::open(&path)?;
        Ok(img)
    }
}

/// Load an image from a data: URI by decoding the base64 payload.
/// Rejects data URIs larger than 50MB (base64-encoded) to prevent memory exhaustion.
fn load_image_from_data_uri(uri: &str) -> Result<image::DynamicImage, Box<dyn std::error::Error>> {
    const MAX_DATA_URI_LEN: usize = 50 * 1024 * 1024; // 50 MB
    if uri.len() > MAX_DATA_URI_LEN {
        return Err(format!(
            "data URI too large ({} bytes, max {})",
            uri.len(),
            MAX_DATA_URI_LEN
        )
        .into());
    }
    // Format: data:[<mediatype>][;base64],<data>
    let comma_pos = uri.find(',').ok_or("Invalid data URI: no comma found")?;
    let header = &uri[..comma_pos];
    let data_part = &uri[comma_pos + 1..];
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data_part)?;
    // SVG data URIs need rasterization
    if header.contains("image/svg") {
        let svg_str = String::from_utf8(decoded)?;
        return rasterize_svg(&svg_str);
    }
    let img = image::load_from_memory(&decoded)?;
    Ok(img)
}

/// Rasterize an SVG string to a `DynamicImage` using resvg/usvg.
fn rasterize_svg(svg_data: &str) -> Result<image::DynamicImage, Box<dyn std::error::Error>> {
    // Shared, so the resolver that refuses an SVG's own file
    // references is the one every rasteriser uses.
    let options = crate::core::svg::options();
    let tree = usvg::Tree::from_str(svg_data, &options)?;
    let size = tree.size();
    let (svg_w, svg_h) = (size.width(), size.height());

    // The document being rendered is untrusted, and its declared size decided
    // how large a buffer to allocate: an SVG claiming 100000x100000 asked for
    // forty gigabytes. The three other rasterisation paths already cap a side at
    // MAX_TEXTURE_SIZE; this one did not, and the terminal is the backend most
    // likely to be pointed at a file someone else wrote.
    const MAX_TEXTURE_SIZE: u32 = 8192;
    let scale = if svg_w > MAX_TEXTURE_SIZE as f32 || svg_h > MAX_TEXTURE_SIZE as f32 {
        let scale_w = MAX_TEXTURE_SIZE as f32 / svg_w;
        let scale_h = MAX_TEXTURE_SIZE as f32 / svg_h;
        scale_w.min(scale_h).min(1.0) // never scale up, only down
    } else {
        1.0
    };

    let width = (svg_w * scale) as u32;
    let height = (svg_h * scale) as u32;

    if width == 0 || height == 0 {
        return Err("SVG has zero dimensions".into());
    }

    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or("Failed to create pixmap")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );

    // Convert RGBA pixmap to DynamicImage
    let img = image::RgbaImage::from_raw(width, height, pixmap.data().to_vec())
        .ok_or("Failed to create image from pixmap")?;
    Ok(image::DynamicImage::ImageRgba8(img))
}

/// Load an image from an HTTP(S) URL using ureq (30s timeout).
fn load_image_from_http(url: &str) -> Result<image::DynamicImage, Box<dyn std::error::Error>> {
    use std::sync::OnceLock;
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(30)))
            .build()
            .into()
    });
    let response = agent.get(url).call()?;
    let mut bytes = Vec::new();
    // One byte past the shared cap, then refuse before decoding. A huge
    // non-image must be "too large", not a format error, and is not stored.
    let max = crate::core::MAX_REMOTE_IMAGE_BYTES;
    response
        .into_body()
        .into_reader()
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        // The reader stopped at `max + 1`, so the size read here is not the
        // size the server sent: only the cap is known.
        return Err(format!("remote image too large (more than {max} bytes)").into());
    }
    let img = image::load_from_memory(&bytes)?;
    Ok(img)
}

/// A rendered line and the link target of each of its spans.
struct TextLine {
    line: Line<'static>,
    urls: Vec<Option<String>>,
    /// The line of the source file this came from, 1-based.
    ///
    /// Zero when the line has no source of its own — a blank line the
    /// renderer added, or an image pulled out of its paragraph.
    number: usize,
}

impl TextLine {
    fn plain(line: Line<'static>) -> Self {
        let urls = vec![None; line.spans.len()];
        Self {
            line,
            urls,
            number: 0,
        }
    }
}

/// Intermediate representation for parsed markdown lines.
enum ParsedLine {
    Text(TextLine),
    ImageRef {
        alt: String,
        url: String,
    },
    /// A mermaid diagram source extracted from a fenced `mermaid` code block.
    MermaidRef {
        source: String,
    },
}

/// Whether this document has anything that has to be drawn as pixels: a
/// standalone image or a mermaid diagram.
///
/// This is the gate for the terminal capability query (#58). It is deliberately
/// built on the very same parser that produces the rendered elements, so the
/// answer can never disagree with what is actually displayed: an image written
/// inside a paragraph or a code block is shown as text and needs no picker.
fn document_needs_picker(content: &str) -> bool {
    markdown_to_lines_with_images(content).iter().any(|item| {
        matches!(
            item,
            ParsedLine::ImageRef { .. } | ParsedLine::MermaidRef { .. }
        )
    })
}

/// Whether a key press is the bare `t` that flips the theme.
///
/// Bare means bare: `Ctrl+T` and `Alt+T` are other people's shortcuts, and the
/// other two backends already refuse them. Shift is not tested because `T` is a
/// different `KeyCode::Char` and never reaches here.
fn is_theme_toggle(code: KeyCode, modifiers: KeyModifiers) -> bool {
    code == KeyCode::Char('t')
        && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// Shortcut hints for the bottom bar, most worth showing first.
///
/// The bar is drawn inside the content area, which the table of contents and
/// the borders leave about 32 columns narrower than the terminal — so on a
/// standard 80-column terminal there is room for four of these, not all six.
const HELP_HINTS: &[&str] = &[
    "q: quit",
    "j/k: scroll",
    "/: search",
    "t: theme",
    "Tab: focus",
    "Space/PgDn: page",
];

/// As many hints as fit in `columns`, joined.
///
/// Whole hints are dropped rather than the line being cut: the bar used to be
/// one fixed string clipped to the available width, which on an 80-column
/// terminal ended mid-item and hid everything after it — the theme toggle
/// included.
fn help_bar(columns: usize) -> String {
    let mut bar = String::new();
    for hint in HELP_HINTS {
        let separator = if bar.is_empty() { 0 } else { 3 };
        // The finished bar is padded with one space at each end.
        if str_width(&bar) + separator + str_width(hint) + 2 > columns {
            break;
        }
        if !bar.is_empty() {
            bar.push_str(" | ");
        }
        bar.push_str(hint);
    }
    if bar.is_empty() {
        bar
    } else {
        format!(" {bar} ")
    }
}

/// The bottom edge of a code block frame.
const CODE_FRAME_BOTTOM: &str = "└─────────────────────────────────────────┘";

/// The top edge, labelled and closed at exactly the width of the bottom one.
/// A named language used to leave the box open on the right.
fn code_frame_top(label: &str) -> String {
    let inner = str_width(CODE_FRAME_BOTTOM).saturating_sub(2);
    let opening = format!("─ {label} ");
    let fill = inner.saturating_sub(str_width(&opening));
    format!("┌{}{}┐", opening, "─".repeat(fill))
}

/// Whether the terminal says it has a light background.
///
/// `COLORFGBG` is the only signal available without talking to the terminal and
/// waiting for an answer — which is exactly the two-second stall #58 removed, so
/// it is not an option here. Terminals that do not set the variable simply give
/// no answer, and the caller falls back to dark.
///
/// The value is `fg;bg` or `fg;<something>;bg`; the background is the last
/// field, as an ANSI colour index. 0-6 and 8 are the dark half of the palette,
/// 7 and 9-15 the light half.
fn terminal_background_is_light(colorfgbg: Option<&str>) -> Option<bool> {
    let value = colorfgbg?;
    let bg = value.rsplit(';').next()?.trim();
    let index: u8 = bg.parse().ok()?;
    match index {
        0..=6 | 8 => Some(false),
        7 | 9..=15 => Some(true),
        _ => None,
    }
}

/// The syntect theme to highlight code with.
///
/// An explicit setting always wins; `auto` asks the terminal and falls back to
/// dark, which is what the overwhelming majority of terminals running a pager
/// actually are.
/// Whether code blocks should be highlighted for a light background.
fn syntax_prefers_light(setting: crate::core::Theme, colorfgbg: Option<&str>) -> bool {
    match setting {
        crate::core::Theme::Light => true,
        crate::core::Theme::Dark => false,
        crate::core::Theme::Auto => terminal_background_is_light(colorfgbg).unwrap_or(false),
    }
}

const LIGHT_SYNTAX_THEME: &str = "InspiredGitHub";
const DARK_SYNTAX_THEME: &str = "base16-ocean.dark";

/// Which of the two syntax themes is in use right now.
///
/// Resolved once from `--theme` and the terminal background, then flipped by
/// `t`. It is a global because [`highlight_code`] runs deep inside the document
/// builder, which carries no application state — the same reason the assets
/// below are one.
fn syntax_is_light() -> &'static std::sync::atomic::AtomicBool {
    use std::sync::OnceLock;
    static CURRENT: OnceLock<std::sync::atomic::AtomicBool> = OnceLock::new();
    CURRENT.get_or_init(|| {
        std::sync::atomic::AtomicBool::new(syntax_prefers_light(
            crate::core::theme(),
            std::env::var("COLORFGBG").ok().as_deref(),
        ))
    })
}

/// Flip the syntax theme, and report the one now in use.
///
/// The terminal owns its own background, so this is the whole of what a theme
/// means here: the colours code blocks are highlighted in. The caller has to
/// rebuild the document, because the colours are baked into the spans when it
/// is built.
fn toggle_syntax_theme() -> bool {
    flip(syntax_is_light())
}

/// Flip a flag and return its new value.
///
/// Takes the flag rather than reaching for the global one, so a test can
/// exercise it without changing what every other test in the binary is
/// highlighting with.
fn flip(flag: &std::sync::atomic::AtomicBool) -> bool {
    use std::sync::atomic::Ordering;
    let flipped = !flag.load(Ordering::Relaxed);
    flag.store(flipped, Ordering::Relaxed);
    flipped
}

/// Syntax highlighting assets, built once. `SyntaxSet` parsing is the expensive
/// part, so it is shared across every code block of every reload.
fn syntax_assets() -> &'static SyntaxAssets {
    use std::sync::OnceLock;
    static ASSETS: OnceLock<SyntaxAssets> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let syntaxes = syntect::parsing::SyntaxSet::load_defaults_newlines();
        let mut themes = syntect::highlighting::ThemeSet::load_defaults();
        // Both are kept, not just the one wanted at startup: `t` switches
        // between them, and reloading the set to do that would cost as much as
        // the parse this cache exists to avoid.
        let dark = themes.themes.remove(DARK_SYNTAX_THEME).unwrap_or_default();
        let light = themes
            .themes
            .remove(LIGHT_SYNTAX_THEME)
            .unwrap_or_else(|| dark.clone());
        SyntaxAssets {
            syntaxes,
            light,
            dark,
        }
    })
}

struct SyntaxAssets {
    syntaxes: syntect::parsing::SyntaxSet,
    light: syntect::highlighting::Theme,
    dark: syntect::highlighting::Theme,
}

impl SyntaxAssets {
    /// The theme for the colour scheme currently in use.
    fn theme(&self) -> &syntect::highlighting::Theme {
        if syntax_is_light().load(std::sync::atomic::Ordering::Relaxed) {
            &self.light
        } else {
            &self.dark
        }
    }
}

/// The background a code block paints behind itself.
///
/// A syntect theme picks its foregrounds for its own background, and the
/// terminal's is whatever the reader set. Without this the light theme is dark
/// text on a dark terminal — legible only by accident — and the dark theme has
/// the mirror problem on a light terminal. Painting the theme's own background
/// makes the block self-contained, which is also what `gui` and `web` do with
/// their `code_bg`.
fn syntax_background() -> Option<Color> {
    let bg = syntax_assets().theme().settings.background?;
    Some(Color::Rgb(bg.r, bg.g, bg.b))
}

/// The colour a code block draws text in when syntect has nothing to say about
/// it — an unlabelled fence, an unknown language, a highlighting failure.
fn syntax_foreground() -> Option<Color> {
    let fg = syntax_assets().theme().settings.foreground?;
    Some(Color::Rgb(fg.r, fg.g, fg.b))
}

/// Colour one code block, one `Vec<Span>` per source line (#59).
///
/// Falls back to a single span per line when the language is unknown or
/// highlighting fails, so an exotic fence never costs more than colour. That
/// fallback still takes the theme's own colours: a fence with no language is
/// the ordinary case, not an exotic one, and leaving it on the terminal's
/// colours would put unpainted text inside a painted block.
fn highlight_code(code: &str, lang: &str) -> Vec<Vec<Span<'static>>> {
    let plain = |code: &str| -> Vec<Vec<Span<'static>>> {
        let mut style = Style::default().fg(syntax_foreground().unwrap_or(Color::Green));
        if let Some(bg) = syntax_background() {
            style = style.bg(bg);
        }
        code.lines()
            .map(|l| vec![Span::styled(l.to_string(), style)])
            .collect()
    };

    let assets = syntax_assets();
    let (syntaxes, theme) = (&assets.syntaxes, assets.theme());
    let Some(syntax) = syntaxes
        .find_syntax_by_token(lang)
        .or_else(|| syntaxes.find_syntax_by_extension(lang))
    else {
        return plain(code);
    };

    let background = syntax_background();
    let mut highlighter = syntect::easy::HighlightLines::new(syntax, theme);
    let mut out = Vec::new();
    for line in code.lines() {
        // `load_defaults_newlines` expects the newline to be present.
        let with_newline = format!("{line}\n");
        match highlighter.highlight_line(&with_newline, syntaxes) {
            Ok(ranges) => out.push(
                ranges
                    .into_iter()
                    .map(|(style, text)| {
                        let c = style.foreground;
                        let mut span_style = Style::default().fg(Color::Rgb(c.r, c.g, c.b));
                        if let Some(bg) = background {
                            span_style = span_style.bg(bg);
                        }
                        Span::styled(text.trim_end_matches('\n').to_string(), span_style)
                    })
                    .filter(|s| !s.content.is_empty())
                    .collect(),
            ),
            Err(_) => return plain(code),
        }
    }
    out
}

/// How deep inside lists and block quotes a block sits.
#[derive(Clone, Copy, Default)]
struct BlockCtx {
    indent: usize,
    quote: usize,
    /// Inside a tight list, paragraphs must not be separated by a blank line —
    /// that is what "tight" means in `CommonMark`.
    tight: bool,
}

impl BlockCtx {
    fn indented(self, by: usize) -> Self {
        Self {
            indent: self.indent + by,
            ..self
        }
    }
    fn quoted(self) -> Self {
        Self {
            quote: self.quote + 1,
            ..self
        }
    }
    fn tight(self, tight: bool) -> Self {
        Self { tight, ..self }
    }
    /// The blanks and quote bars every line of this block starts with.
    fn prefix(self) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        if self.indent > 0 {
            spans.push(Span::raw(" ".repeat(self.indent)));
        }
        for _ in 0..self.quote {
            spans.push(Span::styled("▎ ", Style::default().fg(Color::DarkGray)));
        }
        spans
    }
}

/// Renders the comrak AST to terminal lines (#59).
///
/// The terminal output is derived from the very same parse the table of
/// contents and the other two backends use, so the three cannot drift apart on
/// what a heading, a list or a table is. That is what makes h5/h6, syntax
/// highlighting, aligned tables and footnotes fall out rather than being four
/// separate special cases.
struct MdRenderer {
    out: Vec<ParsedLine>,
    /// The line of the source file the block being rendered starts at.
    ///
    /// Zero when the block has no position of its own.
    line: usize,
    /// Footnote definitions, rendered together at the end of the document as
    /// the HTML backends do, whatever their position in the source.
    footnotes: Vec<(String, Vec<ParsedLine>)>,
}

type AstNode<'a> = comrak::arena_tree::Node<'a, std::cell::RefCell<comrak::nodes::Ast>>;

impl MdRenderer {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            line: 0,
            footnotes: Vec::new(),
        }
    }

    fn push(&mut self, ctx: BlockCtx, spans: Vec<Span<'static>>) {
        let urls = vec![None; spans.len()];
        self.push_linked(ctx, spans, urls);
    }

    fn push_linked(
        &mut self,
        ctx: BlockCtx,
        mut spans: Vec<Span<'static>>,
        mut urls: Vec<Option<String>>,
    ) {
        let prefix = ctx.prefix();
        let mut line_urls = vec![None; prefix.len()];
        urls.resize(spans.len(), None);
        line_urls.append(&mut urls);
        let mut line = prefix;
        line.append(&mut spans);
        self.out.push(ParsedLine::Text(TextLine {
            line: Line::from(line),
            urls: line_urls,
            number: self.line,
        }));
    }

    fn blank(&mut self) {
        // Never open on a blank line, and never repeat one.
        if matches!(self.out.last(), None | Some(ParsedLine::Text(_)))
            && self.plain_last().is_some_and(|t| t.trim().is_empty())
        {
            return;
        }
        if self.out.is_empty() {
            return;
        }
        self.out
            .push(ParsedLine::Text(TextLine::plain(Line::from(""))));
    }

    fn plain_last(&self) -> Option<String> {
        match self.out.last() {
            Some(ParsedLine::Text(text)) => {
                Some(text.line.spans.iter().map(|s| s.content.as_ref()).collect())
            }
            _ => None,
        }
    }

    fn children<'a>(&mut self, node: &'a AstNode<'a>, ctx: BlockCtx) {
        for child in node.children() {
            self.block(child, ctx);
        }
    }

    fn block<'a>(&mut self, node: &'a AstNode<'a>, ctx: BlockCtx) {
        use comrak::nodes::{ListType, NodeValue};

        // The line the block starts at, so the reader can be told which line
        // of the file a piece of text came from.
        self.line = node.data.borrow().sourcepos.start.line;
        let value = node.data.borrow().value.clone();
        match value {
            NodeValue::Document => self.children(node, ctx),

            NodeValue::FrontMatter(_) => {}

            NodeValue::Heading(h) => {
                let text: String = inline_text(node);
                let (spans, urls) = inlines(node, heading_style(h.level));
                if h.level <= 2 {
                    self.blank();
                }
                self.push_linked(ctx, spans, urls);
                if let Some(rule) = heading_rule(h.level, &text) {
                    self.push(ctx, vec![rule]);
                }
                self.blank();
            }

            NodeValue::Paragraph => {
                // A paragraph that is nothing but an image is the one case the
                // terminal can draw as pixels.
                if let Some(image) = lone_image(node) {
                    self.out.push(image);
                    return;
                }
                let (spans, urls) = inlines(node, Style::default());
                self.push_linked(ctx, spans, urls);
                if !ctx.tight {
                    self.blank();
                }
            }

            NodeValue::BlockQuote => {
                self.children(node, ctx.quoted());
                self.blank();
            }

            NodeValue::CodeBlock(code) => {
                let lang = code
                    .info
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
                if lang == "mermaid" {
                    self.out.push(ParsedLine::MermaidRef {
                        source: code.literal.trim_end().to_string(),
                    });
                    return;
                }
                // The block paints the syntax theme's own background, so the
                // frame and every line have to carry it too — otherwise the
                // panel is a ragged strip of colour behind the text only.
                let background = syntax_background();
                let mut gutter = Style::default().fg(Color::DarkGray);
                if let Some(bg) = background {
                    gutter = gutter.bg(bg);
                }
                let width = str_width(CODE_FRAME_BOTTOM);
                let label = if lang.is_empty() { "code" } else { &lang };
                self.push(ctx, vec![Span::styled(code_frame_top(label), gutter)]);
                for mut spans in highlight_code(code.literal.trim_end_matches('\n'), &lang) {
                    let mut line = vec![Span::styled("│ ", gutter)];
                    line.append(&mut spans);
                    // Pad to the frame width so the background forms a
                    // rectangle. A line longer than the frame is left alone:
                    // truncating it would hide code.
                    let drawn: usize = line.iter().map(|s| str_width(&s.content)).sum();
                    if let Some(missing) = width.checked_sub(drawn)
                        && missing > 0
                    {
                        line.push(Span::styled(" ".repeat(missing), gutter));
                    }
                    self.push(ctx, line);
                }
                self.push(ctx, vec![Span::styled(CODE_FRAME_BOTTOM, gutter)]);
                self.blank();
            }

            NodeValue::List(list) => {
                self.children(node, ctx.tight(list.tight));
                // `ctx` here is still the *enclosing* context: a list nested
                // inside a tight one must not add breathing room of its own.
                if !ctx.tight {
                    self.blank();
                }
            }

            NodeValue::Item(list) => {
                let marker = match list.list_type {
                    ListType::Bullet => "• ".to_string(),
                    ListType::Ordered => format!("{}. ", list.start),
                };
                self.list_item(node, ctx, marker);
            }

            NodeValue::TaskItem(task) => {
                let marker = if task.symbol.is_some() {
                    "☑ "
                } else {
                    "☐ "
                };
                self.list_item(node, ctx, marker.to_string());
            }

            NodeValue::ThematicBreak(_) => {
                self.push(
                    ctx,
                    vec![Span::styled(
                        "─".repeat(60),
                        Style::default().fg(Color::DarkGray),
                    )],
                );
                self.blank();
            }

            NodeValue::Table(table) => self.table(node, ctx, &table.alignments),

            NodeValue::FootnoteDefinition(def) => {
                let mut sub = Self::new();
                sub.children(node, BlockCtx::default());
                self.footnotes.push((def.name, sub.out));
            }

            NodeValue::HtmlBlock(html) => {
                // Raw HTML has no terminal rendering; show it as dim text rather
                // than dropping content the author wrote.
                for line in html.literal.lines() {
                    self.push(
                        ctx,
                        vec![Span::styled(
                            line.to_string(),
                            Style::default().fg(Color::DarkGray),
                        )],
                    );
                }
                self.blank();
            }

            // Anything else that can hold blocks is walked through.
            _ => self.children(node, ctx),
        }
    }

    fn list_item<'a>(&mut self, node: &'a AstNode<'a>, ctx: BlockCtx, marker: String) {
        let before = self.out.len();
        self.children(node, ctx.indented(marker.chars().count()));
        // The marker replaces the indent of the item's first line, so a wrapped
        // continuation lines up under the text (see `continuation_prefix`).
        if let Some(ParsedLine::Text(text)) = self.out.get_mut(before) {
            let indent = ctx.indent;
            let mut spans = std::mem::take(&mut text.line.spans);
            let mut urls = std::mem::take(&mut text.urls);
            if !spans.is_empty() && spans[0].content.chars().all(|c| c == ' ') {
                spans.remove(0);
                if !urls.is_empty() {
                    urls.remove(0);
                }
            }
            let mut prefixed = Vec::new();
            let mut prefixed_urls = Vec::new();
            if indent > 0 {
                prefixed.push(Span::raw(" ".repeat(indent)));
                prefixed_urls.push(None);
            }
            prefixed.push(Span::styled(marker, Style::default().fg(Color::Cyan)));
            prefixed_urls.push(None);
            prefixed.append(&mut spans);
            prefixed_urls.append(&mut urls);
            text.line = Line::from(prefixed);
            text.urls = prefixed_urls;
        }
    }

    fn table<'a>(
        &mut self,
        node: &'a AstNode<'a>,
        ctx: BlockCtx,
        alignments: &[comrak::nodes::TableAlignment],
    ) {
        use comrak::nodes::NodeValue;

        // First pass: render every cell, and measure the columns (#59).
        // Spans and their link targets travel together; a named alias keeps
        // the row type under clippy's complexity limit.
        type Cell = (Vec<Span<'static>>, Vec<Option<String>>);
        let mut rows: Vec<(bool, Vec<Cell>)> = Vec::new();
        for row in node.children() {
            let is_header = match &row.data.borrow().value {
                NodeValue::TableRow(meta) => meta.header,
                _ => continue,
            };
            let cells: Vec<Cell> = row
                .children()
                .map(|cell| {
                    let style = if is_header {
                        Style::default().bold()
                    } else {
                        Style::default()
                    };
                    inlines(cell, style)
                })
                .collect();
            rows.push((is_header, cells));
        }
        if rows.is_empty() {
            return;
        }

        let columns = rows.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
        let mut widths = vec![0usize; columns];
        for (_, cells) in &rows {
            for (i, (cell, _)) in cells.iter().enumerate() {
                let w: usize = cell.iter().map(ratatui::prelude::Span::width).sum();
                widths[i] = widths[i].max(w);
            }
        }

        let sep = Style::default().fg(Color::DarkGray);
        for (index, (is_header, cells)) in rows.iter().enumerate() {
            let mut line: Vec<Span<'static>> = Vec::new();
            let mut line_urls: Vec<Option<String>> = Vec::new();
            for (col, width) in widths.iter().enumerate() {
                if col > 0 {
                    line.push(Span::styled(" │ ", sep));
                    line_urls.push(None);
                }
                let empty = (Vec::new(), Vec::new());
                let (cell, cell_urls) = cells.get(col).unwrap_or(&empty);
                let used: usize = cell.iter().map(ratatui::prelude::Span::width).sum();
                let pad = width.saturating_sub(used);
                let align = alignments
                    .get(col)
                    .copied()
                    .unwrap_or(comrak::nodes::TableAlignment::None);
                let (left, right) = match align {
                    comrak::nodes::TableAlignment::Right => (pad, 0),
                    comrak::nodes::TableAlignment::Center => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                if left > 0 {
                    line.push(Span::raw(" ".repeat(left)));
                    line_urls.push(None);
                }
                line.extend(cell.iter().cloned());
                line_urls.extend(cell_urls.iter().cloned());
                if right > 0 {
                    line.push(Span::raw(" ".repeat(right)));
                    line_urls.push(None);
                }
            }
            self.push_linked(ctx, line, line_urls);

            if *is_header || (index == 0 && rows.len() > 1) {
                let rule: Vec<Span<'static>> = (0..columns)
                    .map(|col| {
                        let mut s = String::new();
                        if col > 0 {
                            s.push_str("─┼─");
                        }
                        s.push_str(&"─".repeat(widths[col]));
                        Span::styled(s, sep)
                    })
                    .collect();
                self.push(ctx, rule);
            }
        }
        self.blank();
    }

    fn finish(mut self) -> Vec<ParsedLine> {
        if !self.footnotes.is_empty() {
            let notes = std::mem::take(&mut self.footnotes);
            self.blank();
            self.push(
                BlockCtx::default(),
                vec![Span::styled(
                    "─".repeat(20),
                    Style::default().fg(Color::DarkGray),
                )],
            );
            for (name, body) in notes {
                let mut body = body.into_iter();
                if let Some(ParsedLine::Text(first)) = body.next() {
                    let mut spans = vec![Span::styled(
                        format!("[{name}] "),
                        Style::default().fg(Color::Yellow).bold(),
                    )];
                    let mut urls = vec![None];
                    spans.extend(first.line.spans);
                    urls.extend(first.urls);
                    self.out.push(ParsedLine::Text(TextLine {
                        line: Line::from(spans),
                        urls,
                        number: self.line,
                    }));
                }
                self.out.extend(body);
            }
        }
        // Never end on padding.
        while matches!(self.plain_last(), Some(t) if t.trim().is_empty()) {
            self.out.pop();
        }
        self.out
    }
}

fn heading_style(level: u8) -> Style {
    let base = Style::default().bold();
    match level {
        1 => base.fg(Color::Cyan).underlined(),
        2 => base.fg(Color::Blue),
        3 => base.fg(Color::Yellow),
        4 => base.fg(Color::Magenta),
        5 => base.fg(Color::Green),
        _ => base.fg(Color::Gray),
    }
}

/// The rule drawn under a heading, for the two levels that get one.
fn heading_rule(level: u8, text: &str) -> Option<Span<'static>> {
    let width = str_width(text);
    match level {
        1 => Some(Span::styled(
            "═".repeat(width.min(60)),
            Style::default().fg(Color::Cyan),
        )),
        2 => Some(Span::styled(
            "─".repeat(width.min(50)),
            Style::default().fg(Color::Blue),
        )),
        _ => None,
    }
}

/// The image of a paragraph that holds nothing else — the only shape the
/// terminal can draw as pixels. Anything else stays text.
fn lone_image<'a>(paragraph: &'a AstNode<'a>) -> Option<ParsedLine> {
    use comrak::nodes::NodeValue;
    let mut image = None;
    for child in paragraph.children() {
        match &child.data.borrow().value {
            NodeValue::Image(link) => {
                if image.is_some() {
                    return None;
                }
                image = Some((inline_text(child), link.url.clone()));
            }
            NodeValue::Text(t) if t.trim().is_empty() => {}
            NodeValue::SoftBreak => {}
            _ => return None,
        }
    }
    image.map(|(alt, url)| ParsedLine::ImageRef { alt, url })
}

/// The plain text of a node's inline content.
fn inline_text<'a>(node: &'a AstNode<'a>) -> String {
    use comrak::nodes::NodeValue;
    let mut out = String::new();
    for child in node.descendants() {
        match &child.data.borrow().value {
            NodeValue::Text(t) => out.push_str(t),
            NodeValue::Code(c) => out.push_str(&c.literal),
            NodeValue::SoftBreak | NodeValue::LineBreak => out.push(' '),
            _ => {}
        }
    }
    out
}

/// Render the inline children of `node` as styled spans.
///
/// The second vector lines up with the spans. A `Some` is the URL a click on
/// that span activates.
fn inlines<'a>(node: &'a AstNode<'a>, base: Style) -> (Vec<Span<'static>>, Vec<Option<String>>) {
    let mut spans = Vec::new();
    let mut urls = Vec::new();
    for child in node.children() {
        inline_into(child, base, &mut spans, &mut urls);
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
        urls.push(None);
    }
    (spans, urls)
}

fn emit(
    out: &mut Vec<Span<'static>>,
    urls: &mut Vec<Option<String>>,
    span: Span<'static>,
    url: Option<String>,
) {
    out.push(span);
    urls.push(url);
}

fn inline_into<'a>(
    node: &'a AstNode<'a>,
    style: Style,
    out: &mut Vec<Span<'static>>,
    urls: &mut Vec<Option<String>>,
) {
    use comrak::nodes::NodeValue;
    let value = node.data.borrow().value.clone();
    match value {
        NodeValue::Text(text) => emit(out, urls, Span::styled(text.to_string(), style), None),
        NodeValue::Code(code) => emit(
            out,
            urls,
            Span::styled(
                code.literal,
                style.fg(Color::Green).bg(Color::Rgb(40, 40, 40)),
            ),
            None,
        ),
        NodeValue::Emph(_) => descend(node, style.italic(), out, urls),
        NodeValue::Strong(_) => descend(node, style.bold(), out, urls),
        NodeValue::Strikethrough(_) => descend(node, style.crossed_out(), out, urls),
        NodeValue::Underline => descend(node, style.underlined(), out, urls),
        NodeValue::SoftBreak | NodeValue::LineBreak => {
            emit(out, urls, Span::styled(" ", style), None);
        }
        NodeValue::Link(link) => {
            let start = out.len();
            descend(node, style.fg(Color::Blue).underlined(), out, urls);
            for slot in &mut urls[start..] {
                *slot = Some(link.url.clone());
            }
        }
        NodeValue::Image(link) => {
            // An image sharing a paragraph with text cannot be drawn as pixels,
            // so it is named instead of dropped.
            let alt = inline_text(node);
            let label = if alt.is_empty() {
                link.url.clone()
            } else {
                alt
            };
            emit(
                out,
                urls,
                Span::styled(format!("[{label}]"), style.fg(Color::Magenta).italic()),
                None,
            );
        }
        NodeValue::FootnoteReference(fr) => emit(
            out,
            urls,
            Span::styled(format!("[{}]", fr.name), style.fg(Color::Yellow)),
            None,
        ),
        NodeValue::HtmlInline(html) => {
            emit(
                out,
                urls,
                Span::styled(html, style.fg(Color::DarkGray)),
                None,
            );
        }
        NodeValue::Escaped => descend(node, style, out, urls),
        _ => descend(node, style, out, urls),
    }
}

fn descend<'a>(
    node: &'a AstNode<'a>,
    style: Style,
    out: &mut Vec<Span<'static>>,
    urls: &mut Vec<Option<String>>,
) {
    for child in node.children() {
        inline_into(child, style, out, urls);
    }
}

/// Parse `content` and render it to terminal lines.
///
/// Uses exactly the comrak options `core::toc` and `core::markdown` use, so the
/// terminal, the table of contents and the two graphical backends agree on the
/// structure of the document (#59).
fn markdown_to_lines_with_images(content: &str) -> Vec<ParsedLine> {
    use comrak::{Arena, Options, parse_document};

    let arena = Arena::new();
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.footnotes = true;
    options.extension.front_matter_delimiter = Some("---".to_string());

    let root = parse_document(&arena, content, &options);
    let mut renderer = MdRenderer::new();
    renderer.block(root, BlockCtx::default());
    renderer.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an app with just enough state to draw a frame.
    fn app_for_drawing(content: &str) -> TuiApp {
        let (_tx, watch) = Watch::detached();
        TuiApp {
            content: content.to_string(),
            rendered: build_content_elements(content, &PathBuf::from("t.md"), &None, 0),
            toc_entries: crate::core::toc::extract_toc(content),
            file_path: PathBuf::from("t.md"),
            watch,
            picker: None,
            picker_queried: true,
            content_width: 0,
            content_height: 0,
            line_numbers: false,
            goto_mode: false,
            goto_input: String::new(),
            viewport: ContentViewport::default(),
            scroll_offset: 0,
            toc_selected: 0,
            focus_toc: false,
            should_quit: false,
            search_mode: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            current_match_idx: 0,
        }
    }

    /// How many cells on the bottom row carry the search bar's background.
    fn search_bar_width(query: &str) -> usize {
        let mut app = app_for_drawing("# Titre\n\nDu texte.\n");
        app.search_mode = true;
        app.search_query = query.to_string();

        let backend = ratatui::backend::TestBackend::new(80, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        let bottom = buffer.area.height - 1;
        (0..buffer.area.width)
            .filter(|x| buffer[(*x, bottom)].style().bg == Some(Color::Rgb(40, 40, 40)))
            .count()
    }

    /// Build an app with just enough state to draw a frame, with an image
    /// protocol so an image is drawn rather than replaced by its alt text.
    fn app_for_drawing_with_picker(content: &str, picker: Option<Picker>) -> TuiApp {
        let (_tx, watch) = Watch::detached();
        TuiApp {
            content: content.to_string(),
            rendered: build_content_elements(content, &PathBuf::from("t.md"), &picker, 0),
            toc_entries: crate::core::toc::extract_toc(content),
            file_path: PathBuf::from("t.md"),
            watch,
            picker,
            picker_queried: true,
            content_width: 0,
            content_height: 0,
            line_numbers: false,
            goto_mode: false,
            goto_input: String::new(),
            viewport: ContentViewport::default(),
            scroll_offset: 0,
            toc_selected: 0,
            focus_toc: false,
            should_quit: false,
            search_mode: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            current_match_idx: 0,
        }
    }

    /// A one-to-two PNG with a vertical gradient, as a data URI.
    ///
    /// The gradient is what makes a re-fit visible: an image re-fitted to a
    /// smaller area is scaled down, so the pixels of the rows that stay
    /// visible change, while an image that is only clipped keeps them.
    fn gradient_png_data_uri() -> String {
        let mut img = image::RgbaImage::new(40, 80);
        for y in 0..80 {
            let shade = (y * 255 / 80) as u8;
            for x in 0..40 {
                img.put_pixel(x, y, image::Rgba([shade, 255 - shade, 128, 255]));
            }
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png)
        )
    }

    /// The pane the document is drawn in.
    fn content_pane(width: u16, height: u16) -> Rect {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(30), Constraint::Min(1)])
            .split(Rect::new(0, 0, width, height));
        Block::default().borders(Borders::ALL).inner(chunks[1])
    }

    /// The rows of the content pane that hold an image, with their pixels.
    ///
    /// The half-block protocol paints every image cell with a colour of its
    /// own, while plain text keeps the buffer's default. Only the content
    /// pane is scanned: the border, the sidebar and the help bar are outside
    /// it, and they are coloured too.
    fn image_strip(buffer: &ratatui::buffer::Buffer, pane: Rect) -> Vec<Vec<(String, String)>> {
        let mut strip = Vec::new();
        for y in pane.top()..pane.bottom() {
            let row: Vec<(String, String)> = (pane.left()..pane.right())
                .filter(|x| buffer[(*x, y)].fg != Color::Reset)
                .map(|x| {
                    let cell = &buffer[(x, y)];
                    (cell.symbol().to_string(), format!("{:?}", cell.fg))
                })
                .collect();
            if !row.is_empty() {
                strip.push(row);
            }
        }
        strip
    }

    /// The document row the image starts at.
    fn image_row(app: &TuiApp) -> usize {
        let mut row = 0;
        for element in &app.rendered {
            if matches!(element, ContentElement::Image { .. }) {
                return row;
            }
            row += element.row_height();
        }
        panic!("the document holds no image");
    }

    #[test]
    fn the_elements_know_their_line_in_the_source_file() {
        let elements =
            build_content_elements("# Title\n\nsome text\n", &PathBuf::from("t.md"), &None, 0);
        let numbers: Vec<usize> = elements
            .iter()
            .filter_map(|element| match element {
                ContentElement::TextLine(text) => Some(text.number),
                _ => None,
            })
            .collect();

        assert!(
            numbers.contains(&1),
            "the heading is on line 1: {numbers:?}"
        );
        assert!(numbers.contains(&3), "the text is on line 3: {numbers:?}");
    }

    #[test]
    fn the_gutter_shows_the_line_numbers_of_the_file() {
        let mut app = app_for_drawing("# Title\n\nsome text\n");
        app.line_numbers = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();

        // The numbers are the only digits on the screen, and they are muted.
        let buffer = terminal.backend().buffer();
        let digits: Vec<String> = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .filter(|(x, y)| buffer[(*x, *y)].fg == Color::DarkGray)
            .map(|(x, y)| buffer[(x, y)].symbol().to_string())
            .filter(|symbol| symbol.chars().all(|c| c.is_ascii_digit()))
            .collect();
        assert!(
            digits.contains(&"1".to_string()),
            "the gutter must show the line numbers: {digits:?}"
        );
    }

    #[test]
    fn a_line_number_jumps_to_that_line_of_the_file() {
        let mut app = app_for_drawing("one\n\ntwo\n\nthree\n\nfour\n");
        let key =
            |code| crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);

        handle_key(&mut app, key(crossterm::event::KeyCode::Char(':')));
        assert!(app.goto_mode, "the colon opens the prompt");

        handle_key(&mut app, key(crossterm::event::KeyCode::Char('3')));
        assert_eq!(app.goto_input, "3");

        handle_key(&mut app, key(crossterm::event::KeyCode::Enter));
        assert!(!app.goto_mode, "the prompt closes");
        assert_eq!(
            app.scroll_offset,
            row_of_source_line(&app.rendered, 3).expect("line 3 is in the document"),
            "the view lands on the line that was asked for"
        );
    }

    #[test]
    fn the_page_and_half_page_keys_scroll_by_their_own_step() {
        let mut app =
            app_for_drawing("a\n\nb\n\nc\n\nd\n\ne\n\nf\n\ng\n\nh\n\ni\n\nj\n\nk\n\nl\n\nm\n\nn\n");
        let key = |c: char, ctrl: bool| {
            let mut modifiers = crossterm::event::KeyModifiers::NONE;
            if ctrl {
                modifiers |= crossterm::event::KeyModifiers::CONTROL;
            }
            crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char(c), modifiers)
        };

        handle_key(&mut app, key('d', true));
        assert_eq!(app.scroll_offset, 10, "Ctrl+D scrolls half a page down");

        handle_key(&mut app, key('u', true));
        assert_eq!(app.scroll_offset, 0, "Ctrl+U scrolls half a page up");

        handle_key(&mut app, key('b', true));
        assert_eq!(app.scroll_offset, 0, "Ctrl+B scrolls a page up");

        handle_key(&mut app, key('f', true));
        assert_eq!(app.scroll_offset, 20, "Ctrl+F scrolls a page down");

        handle_key(&mut app, key(' ', false));
        assert_eq!(app.scroll_offset, 40, "Space scrolls a page down");
    }
    #[test]
    fn scrolling_up_works_after_jumping_to_the_end() {
        // `G` used to put the offset on the last *row* of the document,
        // which is past the last *page*: the offset is clamped to the last
        // page on every frame, so it sat there and scrolling up looked like
        // nothing happened (#100).
        // Blank lines between them: consecutive lines are one paragraph, and
        // a paragraph shorter than the panel has nothing to scroll.
        let content = (0..40).map(|i| format!("line {i}\n\n")).collect::<String>();
        let mut app = app_for_drawing(&content);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();

        handle_key(
            &mut app,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('G'),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let bottom = app.viewport.scroll;
        assert!(
            bottom > 0,
            "G must take the reader to the end of the document"
        );

        handle_key(
            &mut app,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('k'),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        terminal.draw(|f| ui(f, &mut app)).unwrap();

        assert!(
            app.viewport.scroll < bottom,
            "scrolling up must move the view: {bottom} -> {}",
            app.viewport.scroll
        );
    }

    #[test]
    fn a_scrolled_image_is_clipped_from_the_top_and_not_frozen() {
        // The image used to be fitted to whatever was left of the pane, so
        // scrolling squeezed the whole picture into the visible strip and
        // then pinned it to the top of the pane. It must now be a window over
        // a picture of a fixed size: the rows that stay visible are the rows
        // the image had before the scroll.
        let picker = Picker::halfblocks();
        // The image, then enough text for the document to be scrollable.
        let tail = (0..12)
            .map(|i| format!("line {i}\n"))
            .collect::<Vec<_>>()
            .join("\n");
        let doc = format!("![gradient]({})\n\n{tail}\n", gradient_png_data_uri());
        let mut app = app_for_drawing_with_picker(&doc, Some(picker));

        let (width, height) = (80u16, 10u16);
        let pane = content_pane(width, height);

        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let top = image_strip(terminal.backend().buffer(), pane);
        assert!(!top.is_empty(), "the image must be drawn");

        // Scroll three rows into the image.
        app.scroll_offset = 3;
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let scrolled = image_strip(terminal.backend().buffer(), pane);
        assert!(
            !scrolled.is_empty(),
            "the image must still be drawn once it is scrolled into"
        );

        let overlap = scrolled.len().min(top.len().saturating_sub(3));
        assert!(
            overlap > 0,
            "the image must still be visible after the scroll"
        );
        assert_eq!(
            top[3..3 + overlap],
            scrolled[..overlap],
            "the image must move up with the document: what is left of it is the \
             tail of what was there before"
        );
    }

    #[test]
    fn an_image_entering_the_pane_is_not_refitted_to_the_visible_strip() {
        // The image used to be fitted to the strip of the pane that was left
        // for it, so the whole picture was squeezed into that strip and
        // changed shape as the strip grew. It must now be drawn at its own
        // size and clipped by the pane.
        let picker = Picker::halfblocks();
        let text = (0..12)
            .map(|i| format!("line {i}\n"))
            .collect::<Vec<_>>()
            .join("\n");
        let doc = format!("{text}\n![gradient]({})\n", gradient_png_data_uri());
        let mut app = app_for_drawing_with_picker(&doc, Some(picker));

        let (width, height) = (80u16, 10u16);
        let pane = content_pane(width, height);
        let row = image_row(&app);
        assert!(row >= 5, "the image must start below the pane: {row}");

        // Three rows of the image visible at the bottom of the pane.
        app.scroll_offset = row - 5;
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let narrow = image_strip(terminal.backend().buffer(), pane);
        assert!(!narrow.is_empty(), "the image must reach the pane");

        // Five rows of the image visible: the strip grew downwards.
        app.scroll_offset = row - 3;
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui(f, &mut app)).unwrap();
        let wide = image_strip(terminal.backend().buffer(), pane);

        assert_eq!(
            narrow,
            wide[..narrow.len()],
            "the image must keep its size: the rows already visible must not change"
        );
    }

    #[test]
    fn a_key_release_does_not_repeat_the_action() {
        // crossterm delivers a release event for every key on Windows (see
        // its changelog: "Add key release event for windows"), so the reader
        // acted twice on each keystroke. Only the press may act.
        let mut app = app_for_drawing("one\ntwo\nthree\n");

        handle_key(
            &mut app,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('j'),
                crossterm::event::KeyModifiers::NONE,
            ),
        );
        assert_eq!(app.scroll_offset, 1, "a key press scrolls once");

        handle_key(
            &mut app,
            crossterm::event::KeyEvent::new_with_kind(
                crossterm::event::KeyCode::Char('j'),
                crossterm::event::KeyModifiers::NONE,
                crossterm::event::KeyEventKind::Release,
            ),
        );
        assert_eq!(app.scroll_offset, 1, "a key release must not scroll again");
    }

    #[test]
    fn a_key_repeat_still_scrolls() {
        // A repeat is not a release: holding a key down is how auto-repeat —
        // and the kitty keyboard protocol — scrolls a document, so a repeat
        // must still act.
        let mut app = app_for_drawing("one\ntwo\nthree\n");

        handle_key(
            &mut app,
            crossterm::event::KeyEvent::new_with_kind(
                crossterm::event::KeyCode::Char('j'),
                crossterm::event::KeyModifiers::NONE,
                crossterm::event::KeyEventKind::Repeat,
            ),
        );
        assert_eq!(app.scroll_offset, 1, "a key repeat still scrolls");
    }

    #[test]
    fn an_oversized_svg_is_scaled_down_before_it_is_rasterised() {
        // The declared size used to decide the buffer size outright, so a
        // document could ask for an allocation of any size it liked.
        let huge = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40000" height="20000"><rect width="10" height="10"/></svg>"#;
        let img = rasterize_svg(huge).expect("an oversized SVG must still render");
        assert!(
            img.width() <= 8192 && img.height() <= 8192,
            "expected a capped surface, got {}x{}",
            img.width(),
            img.height()
        );
        assert!(
            img.width() > 0 && img.height() > 0,
            "the aspect ratio must survive the scaling"
        );

        // A small one is untouched: the cap only ever scales down.
        let small = r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="10" height="10"/></svg>"#;
        let img = rasterize_svg(small).expect("a small SVG must render");
        assert_eq!((img.width(), img.height()), (40, 20));
    }

    #[test]
    fn a_document_taller_than_u16_keeps_its_real_height() {
        // A wrapped paragraph is as tall as its line count, which nothing bounds
        // to the terminal. `row_height` used to narrow that to `u16`, so a very
        // long document wrapped around past 65535 rows and every offset derived
        // from it — total height, search matches, scrolling — went wrong.
        let tall = u16::MAX as usize + 10;
        let mut text = WrappedText::new(Line::from("x"));
        text.lines = vec![Line::from("x"); tall];
        let elements = vec![ContentElement::TextLine(text)];

        assert_eq!(elements[0].row_height(), tall);
        assert_eq!(
            total_content_rows(&elements),
            tall,
            "the document's height must survive being taller than a u16"
        );
    }

    #[test]
    fn the_bottom_bar_is_measured_in_columns_not_bytes() {
        // Two queries of the same length on screen, one outside ASCII. The bar
        // used to be sized from `str::len`, so the accented one claimed two
        // extra cells per character and painted its background over them.
        let ascii = search_bar_width("aa");
        let accented = search_bar_width("éé");
        assert!(ascii > 0, "the search bar should be drawn at all");
        assert_eq!(
            ascii, accented,
            "two queries that are the same width on screen must fill the same cells"
        );
    }

    #[test]
    fn drawing_into_a_terminal_with_no_rows_does_not_panic() {
        // A pty that reports 0x0 — `script -q /dev/null mdr --backend tui f.md`
        // on macOS is one — used to underflow the bottom bar's row and abort.
        let mut app = app_for_drawing("# Title\n\nText.\n");
        for (w, h) in [(0, 0), (1, 0), (0, 1), (1, 1), (2, 1), (2, 2), (3, 1)] {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| ui(f, &mut app)).unwrap();
        }
    }

    use std::io::Write;

    #[test]
    fn load_image_svg_local_file() {
        // Create a minimal SVG file in a temp directory
        let dir = std::env::temp_dir().join("mdr_test_svg");
        std::fs::create_dir_all(&dir).unwrap();
        let svg_path = dir.join("test.svg");
        let mut f = std::fs::File::create(&svg_path).unwrap();
        write!(f, r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect width="100" height="100" fill="red"/></svg>"#).unwrap();

        let result = load_image("test.svg", &dir);
        // This should succeed — SVG files must be rasterized before display
        assert!(
            result.is_ok(),
            "load_image should handle SVG files but got: {:?}",
            result.err()
        );
        let img = result.unwrap();
        assert!(img.width() > 0 && img.height() > 0);

        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_content_elements_with_local_svg() {
        // Create a temp dir with an SVG and a markdown file referencing it
        let dir = std::env::temp_dir().join("mdr_test_svg_content");
        std::fs::create_dir_all(&dir).unwrap();

        let svg_path = dir.join("logo.svg");
        let mut f = std::fs::File::create(&svg_path).unwrap();
        write!(f, r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect width="100" height="100" fill="red"/></svg>"#).unwrap();

        let md = "# Hello\n\n![my logo](logo.svg)\n\nSome text after.\n";
        let md_path = dir.join("test.md");
        std::fs::write(&md_path, md).unwrap();

        // Build content elements (without a picker, images become placeholders OR succeed via rasterize)
        let elements = build_content_elements(md, &md_path, &None, 0);

        // Should have parsed lines including the image reference
        // Without a picker, SVG falls back to placeholder — but the markdown parser should find it
        let has_image_ref = elements
            .iter()
            .any(|e| matches!(e, ContentElement::ImagePlaceholder(_)));
        assert!(
            has_image_ref,
            "Should find an image placeholder for the SVG reference"
        );

        // Now test load_image directly to confirm SVG rasterization works
        let img = load_image("logo.svg", &dir);
        assert!(
            img.is_ok(),
            "load_image should rasterize SVG, got: {:?}",
            img.err()
        );
        let img = img.unwrap();
        assert_eq!(img.width(), 100);
        assert_eq!(img.height(), 100);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_image_svg_data_uri() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="50" height="50"><circle cx="25" cy="25" r="20" fill="blue"/></svg>"#;
        let b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, svg.as_bytes());
        let data_uri = format!("data:image/svg+xml;base64,{b64}");

        let result = load_image(&data_uri, std::path::Path::new("."));
        assert!(
            result.is_ok(),
            "load_image should handle SVG data URIs but got: {:?}",
            result.err()
        );
    }

    #[test]
    fn mermaid_block_produces_mermaid_ref() {
        let md = "# Title\n\n```mermaid\ngraph LR\n  A-->B\n```\n\nSome text after.\n";
        let items = markdown_to_lines_with_images(md);

        let has_mermaid_ref = items
            .iter()
            .any(|item| matches!(item, ParsedLine::MermaidRef { .. }));
        assert!(
            has_mermaid_ref,
            "Mermaid code block should produce a MermaidRef variant"
        );

        // Verify the source is captured correctly
        let mermaid_source = items
            .iter()
            .find_map(|item| {
                if let ParsedLine::MermaidRef { source } = item {
                    Some(source.clone())
                } else {
                    None
                }
            })
            .expect("Should have a MermaidRef");
        assert!(
            mermaid_source.contains("graph LR"),
            "MermaidRef should contain the mermaid source, got: {mermaid_source}"
        );
        assert!(
            mermaid_source.contains("A-->B"),
            "MermaidRef should contain the diagram content"
        );
    }

    #[test]
    fn mermaid_block_not_rendered_as_code_text() {
        let md = "```mermaid\ngraph LR\n  A-->B\n```\n";
        let items = markdown_to_lines_with_images(md);

        // Should NOT have green code lines for mermaid content
        let has_green_code = items.iter().any(|item| {
            if let ParsedLine::Text(line) = item {
                let text: String = line.line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.contains("│ graph LR") || text.contains("│   A-->B")
            } else {
                false
            }
        });
        assert!(
            !has_green_code,
            "Mermaid content should NOT appear as regular code text"
        );
    }

    #[test]
    fn non_mermaid_code_block_unchanged() {
        let md = "```rust\nfn main() {}\n```\n";
        let items = markdown_to_lines_with_images(md);

        let has_mermaid_ref = items
            .iter()
            .any(|item| matches!(item, ParsedLine::MermaidRef { .. }));
        assert!(
            !has_mermaid_ref,
            "Non-mermaid code blocks should NOT produce MermaidRef"
        );

        // Should have regular code text
        let has_code_text = items.iter().any(|item| {
            if let ParsedLine::Text(line) = item {
                let text: String = line.line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.contains("│ fn main()")
            } else {
                false
            }
        });
        assert!(
            has_code_text,
            "Non-mermaid code should appear as regular code text"
        );
    }

    // --- #54: long lines must be wrapped, not cut off -------------------------

    fn plain_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn a_line_shorter_than_the_width_is_left_alone() {
        let line = Line::from("hello world");
        let out = wrap_line(&line, 40);
        assert_eq!(out.len(), 1);
        assert_eq!(plain_text(&out[0]), "hello world");
    }

    #[test]
    fn a_long_line_is_folded_at_word_boundaries() {
        let line = Line::from("the quick brown fox jumps over the lazy dog");
        let out = wrap_line(&line, 20);
        assert!(out.len() > 1, "a 43-column line must not fit in 20 columns");
        for l in &out {
            assert!(l.width() <= 20, "line too wide: {:?}", plain_text(l));
        }
        let joined = out
            .iter()
            .map(|l| plain_text(l).trim_end().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, "the quick brown fox jumps over the lazy dog");
    }

    #[test]
    fn a_word_longer_than_the_width_is_hard_split() {
        let line = Line::from("supercalifragilisticexpialidocious");
        let out = wrap_line(&line, 10);
        for l in &out {
            assert!(l.width() <= 10, "line too wide: {:?}", plain_text(l));
        }
        let joined: String = out.iter().map(|l| plain_text(l)).collect();
        assert_eq!(joined, "supercalifragilisticexpialidocious");
    }

    #[test]
    fn wrapping_keeps_the_style_of_every_span() {
        let line = Line::from(vec![
            Span::styled("aaaa bbbb ", Style::default().fg(Color::Red)),
            Span::styled("cccc dddd", Style::default().fg(Color::Blue)),
        ]);
        let out = wrap_line(&line, 12);
        assert!(out.len() > 1);

        let by_color = |color: Color| -> String {
            out.iter()
                .flat_map(|l| l.spans.iter())
                .filter(|s| s.style.fg == Some(color))
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .replace(' ', "")
        };
        assert_eq!(by_color(Color::Red), "aaaabbbb");
        assert_eq!(by_color(Color::Blue), "ccccdddd");
    }

    #[test]
    fn an_empty_line_stays_a_single_empty_line() {
        let out = wrap_line(&Line::from(""), 10);
        assert_eq!(out.len(), 1);
        assert_eq!(plain_text(&out[0]), "");
    }

    #[test]
    fn a_tiny_width_still_yields_the_whole_text() {
        let line = Line::from("alpha beta gamma");
        for width in 0..6 {
            let out = wrap_line(&line, width);
            assert!(!out.is_empty(), "width {width} produced no line at all");
            let joined: String = out.iter().map(|l| plain_text(l)).collect();
            assert!(
                joined.replace(' ', "").contains("alphabetagamma"),
                "width {width} lost text: {joined:?}"
            );
        }
    }

    #[test]
    fn a_wrapped_list_item_keeps_its_bullet_indent() {
        let line = Line::from(vec![
            Span::raw("  "),
            Span::styled("\u{2022} ", Style::default().fg(Color::Cyan)),
            Span::raw("one two three four five six seven eight"),
        ]);
        let out = wrap_line(&line, 20);
        assert!(out.len() > 1);
        let second = plain_text(&out[1]);
        assert!(
            second.starts_with("    "),
            "continuation must line up under the item text, got {second:?}"
        );
        assert!(
            !second.contains('\u{2022}'),
            "the bullet must not be repeated: {second:?}"
        );
    }

    #[test]
    fn a_wrapped_code_line_keeps_its_gutter() {
        let line = Line::from(Span::styled(
            "\u{2502} let x = some_very_long_expression_here();",
            Style::default().fg(Color::Green),
        ));
        let out = wrap_line(&line, 20);
        assert!(out.len() > 1);
        assert!(
            plain_text(&out[1]).starts_with("\u{2502} "),
            "the code gutter must be repeated, got {:?}",
            plain_text(&out[1])
        );
    }

    #[test]
    fn wrapped_lines_count_towards_the_scroll_height() {
        let md = "a bb ccc dddd eeeee ffffff ggggggg hhhhhhhh iiiiiiiii jjjjjjjjjj\n";
        let path = std::path::PathBuf::from("/tmp/mdr_wrap_height.md");
        let mut elements = build_content_elements(md, &path, &None, 0);
        let unwrapped = total_content_rows(&elements);
        rewrap_elements(&mut elements, 20);
        let wrapped = total_content_rows(&elements);
        assert!(
            wrapped > unwrapped,
            "wrapping must be reflected in the scroll height ({unwrapped} -> {wrapped})"
        );
    }

    #[test]
    fn search_offsets_follow_the_wrapped_layout() {
        let md = "aaaa bbbb cccc dddd eeee ffff gggg hhhh\n\nneedle\n";
        let path = std::path::PathBuf::from("/tmp/mdr_wrap_search.md");
        let mut elements = build_content_elements(md, &path, &None, 0);
        rewrap_elements(&mut elements, 12);

        let matches = compute_search_matches(&elements, "needle");
        assert_eq!(matches.len(), 1, "exactly one line holds the needle");

        // The offset must be the sum of the *wrapped* heights of everything
        // above it, otherwise jumping to a match scrolls to the wrong place.
        let mut expected = 0usize;
        for element in &elements {
            if let ContentElement::TextLine(text) = element
                && text.text().contains("needle")
            {
                break;
            }
            expected += element.row_height();
        }
        assert_eq!(matches[0], expected);
        assert!(
            expected >= 4,
            "the wrapped paragraph should push the match down, got {expected}"
        );
    }

    // --- #58: the terminal capability query must not delay the first frame ----

    #[test]
    fn a_document_without_images_needs_no_picker() {
        let md =
            "# Title\n\nJust text with `code` and a [link](https://example.com).\n\n- a\n- b\n";
        assert!(!document_needs_picker(md));
    }

    #[test]
    fn a_document_with_a_local_image_needs_a_picker() {
        assert!(document_needs_picker("# T\n\n![logo](images/logo.png)\n"));
    }

    #[test]
    fn a_document_with_a_remote_image_needs_a_picker() {
        assert!(document_needs_picker(
            "![logo](https://example.com/logo.png)\n"
        ));
    }

    #[test]
    fn a_document_with_a_mermaid_diagram_needs_a_picker() {
        assert!(document_needs_picker(
            "```mermaid\ngraph LR\n  A-->B\n```\n"
        ));
    }

    #[test]
    fn an_image_inside_a_paragraph_needs_no_picker() {
        // Inline images are rendered as `[Image: alt]` text, never as pixels.
        assert!(!document_needs_picker("see ![logo](logo.png) in context\n"));
    }

    #[test]
    fn an_image_written_inside_a_code_block_needs_no_picker() {
        assert!(!document_needs_picker("```md\n![logo](logo.png)\n```\n"));
    }

    // --- #61: images living outside the document's own directory -------------

    /// Write a tiny valid SVG, the cheapest file `validate_image_file` accepts.
    fn write_svg(path: &std::path::Path) {
        std::fs::write(
            path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="red"/></svg>"#,
        )
        .unwrap();
    }

    #[test]
    fn an_image_in_a_sibling_directory_of_the_project_is_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        std::fs::create_dir_all(proj.join("docs")).unwrap();
        std::fs::create_dir_all(proj.join("images")).unwrap();
        write_svg(&proj.join("images/schema.svg"));

        let img = load_image("../images/schema.svg", &proj.join("docs"));
        assert!(
            img.is_ok(),
            "an image from a parent directory inside the project must load, got: {:?}",
            img.err()
        );
    }

    #[test]
    fn an_image_outside_the_project_is_still_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        std::fs::create_dir_all(proj.join("docs")).unwrap();
        write_svg(&tmp.path().join("secret.svg"));

        let img = load_image("../../secret.svg", &proj.join("docs"));
        assert!(
            img.is_err(),
            "an image outside the enclosing project must stay refused"
        );
    }

    #[test]
    fn mermaid_build_content_elements_fallback_without_picker() {
        // Without a picker, mermaid should fall back to code block display
        let md = "```mermaid\ngraph LR\n  A-->B\n```\n";
        let md_path = std::path::PathBuf::from("/tmp/test_mermaid.md");
        let elements = build_content_elements(md, &md_path, &None, 0);

        // Without picker, mermaid rendering should either produce TextLines (fallback)
        // or ImagePlaceholder - but NOT be empty
        assert!(
            !elements.is_empty(),
            "Should produce content elements for mermaid block"
        );

        // Check that we have some text lines (the fallback code display)
        let has_text = elements
            .iter()
            .any(|e| matches!(e, ContentElement::TextLine(_)));
        assert!(has_text, "Mermaid fallback should produce text lines");
    }

    /// The text of one wrapped row, so a column in a test is a character index.
    fn row_text(elements: &[ContentElement], row: usize) -> String {
        let mut y = 0usize;
        for element in elements {
            let height = element.row_height();
            if row < y + height {
                let within = row - y;
                let (ContentElement::TextLine(text) | ContentElement::ImagePlaceholder(text)) =
                    element
                else {
                    return String::new();
                };
                return text
                    .lines
                    .get(within)
                    .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                    .unwrap_or_default();
            }
            y += height;
        }
        String::new()
    }

    /// A click on the link text returns its target. The words and the space
    /// around it do not (#75).
    #[test]
    fn a_click_on_link_text_returns_its_target() {
        let elements = build_content_elements(
            "See [the other page](other.md) for more.\n",
            &PathBuf::from("docs/t.md"),
            &None,
            0,
        );
        let first = row_text(&elements, 0);
        assert!(
            first.starts_with("See "),
            "a document must not open on a blank row: {first:?}"
        );

        assert_eq!(link_under(&elements, 0, 0), None, "See");
        let link_at = first.find("the other page").expect("link text");
        assert_eq!(&first[link_at - 1..link_at], " ");
        assert_eq!(
            link_under(&elements, 0, link_at - 1),
            None,
            "the space before the link"
        );
        let other_at = first.find("other").expect("other");
        assert_eq!(
            link_under(&elements, 0, other_at).as_deref(),
            Some("other.md")
        );
    }

    /// Folding a link must not drop its target: both halves stay clickable,
    /// and the blank line after the paragraph stays a blank line (#75).
    #[test]
    fn a_wrapped_link_is_clickable_on_both_rows() {
        let mut elements = build_content_elements(
            "[abcdefghij](notes/other.md)\n\nend\n",
            &PathBuf::from("docs/t.md"),
            &None,
            0,
        );
        assert!(
            row_text(&elements, 0).starts_with("abcdefghij"),
            "a paragraph must not be preceded by a blank row: {:?}",
            row_text(&elements, 0)
        );

        rewrap_elements(&mut elements, 6);

        let top = row_text(&elements, 0);
        assert!(top.starts_with("abcdef"), "{top:?}");
        assert_eq!(
            link_under(&elements, 0, 0).as_deref(),
            Some("notes/other.md")
        );
        assert_eq!(
            link_under(&elements, 1, 0).as_deref(),
            Some("notes/other.md")
        );

        let blank_at = elements[0].row_height();
        assert!(
            row_text(&elements, blank_at).trim().is_empty(),
            "the blank after a paragraph must survive the wrap: {:?}",
            row_text(&elements, blank_at)
        );
        assert_eq!(link_under(&elements, blank_at, 0), None);
    }

    /// `https` leaves the document and goes to the system browser. The test
    /// stops at the decision: spawning `open` is not part of it (#75).
    #[test]
    fn an_https_link_is_opened_externally() {
        use crate::core::links::{NavDecision, navigation_decision};

        let elements = build_content_elements(
            "Read [the docs](https://example.com/mdr).\n",
            &PathBuf::from("t.md"),
            &None,
            0,
        );
        let row = row_text(&elements, 0);
        let at = row.find("docs").expect("docs");
        let url = link_under(&elements, 0, at).expect("url");
        assert_eq!(
            navigation_decision(&url, std::path::Path::new("t.md")),
            NavDecision::OpenExternally("https://example.com/mdr".to_string())
        );
    }

    /// A `#fragment` names the heading above the link, by the TOC anchor (#75).
    #[test]
    fn a_fragment_link_scrolls_to_the_heading_above_it() {
        let md = "# Hello\n\n[down](#hello)\n";
        let elements = build_content_elements(md, &PathBuf::from("t.md"), &None, 0);
        let toc = toc::extract_toc(md);
        assert_eq!(toc[0].anchor, "hello");

        let link_row = (0..total_content_rows(&elements))
            .find(|row| row_text(&elements, *row).contains("down"))
            .expect("link row");
        assert_eq!(
            link_under(&elements, link_row, 0).as_deref(),
            Some("#hello")
        );

        let heading = row_for_anchor(&elements, &toc, "hello").expect("heading");
        assert!(
            heading < link_row,
            "the heading row {heading} must sit above the link row {link_row}"
        );
    }

    /// The bullet is painted by the list, not by the link. Only the item text
    /// carries the target (#75).
    #[test]
    fn a_list_marker_is_not_part_of_the_link() {
        let elements =
            build_content_elements("- [item](./a.md)\n", &PathBuf::from("docs/t.md"), &None, 0);
        let row = row_text(&elements, 0);
        assert!(row.starts_with("• "), "{row:?}");
        assert_eq!(link_under(&elements, 0, 0), None);
        assert_eq!(link_under(&elements, 0, 1), None);
        let item_at = row.find("item").expect("item");
        assert_eq!(link_under(&elements, 0, item_at).as_deref(), Some("./a.md"));
    }

    #[test]
    fn content_cell_stays_inside_the_pane() {
        let area = Rect {
            x: 10,
            y: 4,
            width: 5,
            height: 2,
        };
        assert_eq!(content_cell(10, 4, area, 0), Some((0, 0)));
        assert_eq!(content_cell(14, 5, area, 3), Some((4, 4)));
        assert_eq!(content_cell(9, 4, area, 0), None);
        assert_eq!(content_cell(15, 4, area, 0), None);
        assert_eq!(content_cell(10, 3, area, 0), None);
        assert_eq!(content_cell(10, 6, area, 0), None);
        assert_eq!(content_cell(0, 0, Rect::default(), 0), None);
    }
}

#[cfg(test)]
mod fidelity_tests {
    use super::*;

    /// The plain text of every rendered line, in order.
    fn rendered(md: &str) -> Vec<String> {
        markdown_to_lines_with_images(md)
            .into_iter()
            .filter_map(|item| match item {
                ParsedLine::Text(line) => {
                    Some(line.line.spans.iter().map(|s| s.content.as_ref()).collect())
                }
                _ => None,
            })
            .collect()
    }

    /// Every distinct foreground colour used across the rendered lines.
    fn colours(md: &str) -> std::collections::BTreeSet<String> {
        markdown_to_lines_with_images(md)
            .into_iter()
            .filter_map(|item| match item {
                ParsedLine::Text(line) => Some(line.line),
                _ => None,
            })
            .flat_map(|line| {
                line.spans
                    .iter()
                    .map(|s| format!("{:?}", s.style.fg))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    // --- code frame and syntax theme (0.5.1) ---

    /// The frame around a code block used to be left open on the right as soon
    /// as the fence named a language: `┌─ rust ─────────` with no `┐`.
    #[test]
    fn the_code_frame_is_closed_and_square_whatever_the_label() {
        for label in [
            "code",
            "rust",
            "mermaid",
            "",
            "a-very-long-language-name-indeed",
        ] {
            let top = code_frame_top(label);
            assert!(top.starts_with('┌'), "{top:?}");
            assert!(
                top.ends_with('┐'),
                "top edge left open for {label:?}: {top:?}"
            );
            assert_eq!(
                str_width(&top),
                str_width(CODE_FRAME_BOTTOM),
                "top and bottom edges must line up for {label:?}: {top:?}"
            );
        }
    }

    #[test]
    fn a_named_language_still_appears_in_the_frame() {
        assert!(code_frame_top("rust").contains("rust"));
    }

    /// `COLORFGBG` is `fg;bg`, sometimes with a middle field. The background is
    /// the last one, as an ANSI palette index.
    #[test]
    fn the_terminal_background_is_read_from_colorfgbg() {
        assert_eq!(terminal_background_is_light(Some("15;0")), Some(false));
        assert_eq!(terminal_background_is_light(Some("0;15")), Some(true));
        assert_eq!(
            terminal_background_is_light(Some("15;default;0")),
            Some(false)
        );
        assert_eq!(
            terminal_background_is_light(Some("0;default;7")),
            Some(true)
        );
        // Nothing usable: no answer, so the caller keeps its default.
        assert_eq!(terminal_background_is_light(None), None);
        assert_eq!(terminal_background_is_light(Some("")), None);
        assert_eq!(terminal_background_is_light(Some("15;default")), None);
        assert_eq!(terminal_background_is_light(Some("0;99")), None);
    }

    #[test]
    fn an_explicit_theme_always_wins_over_the_terminal() {
        use crate::core::Theme;
        // A light terminal, overridden to dark, and the other way round.
        assert!(
            !syntax_prefers_light(Theme::Dark, Some("0;15")),
            "an explicit dark theme must not follow a light terminal"
        );
        assert!(
            syntax_prefers_light(Theme::Light, Some("15;0")),
            "an explicit light theme must not follow a dark terminal"
        );
    }

    #[test]
    fn auto_follows_the_terminal_and_falls_back_to_dark() {
        use crate::core::Theme;
        assert!(syntax_prefers_light(Theme::Auto, Some("0;15")));
        assert!(!syntax_prefers_light(Theme::Auto, Some("15;0")));
        // A terminal that says nothing must not cost a query, and dark is the
        // safe assumption for a pager.
        assert!(!syntax_prefers_light(Theme::Auto, None));
    }

    #[test]
    fn the_theme_toggle_flips_and_reports_the_one_in_use() {
        // `t` has to change something in the terminal too, or the shortcut
        // would be listed and do nothing. What it changes is the syntax
        // highlighting: the terminal owns the rest of its colours.
        use std::sync::atomic::{AtomicBool, Ordering};
        for start in [true, false] {
            let flag = AtomicBool::new(start);
            assert_eq!(flip(&flag), !start, "each press must flip the theme");
            assert_eq!(
                flag.load(Ordering::Relaxed),
                !start,
                "the reported theme must be the one actually stored"
            );
            assert_eq!(flip(&flag), start, "a second press must come back");
        }
    }

    #[test]
    fn the_two_syntax_themes_are_both_kept_in_the_cache() {
        // Only one used to be loaded, chosen at startup. Switching would have
        // meant reloading the set, which is the parse this cache exists to
        // avoid — so both are resolved once and picked between.
        let assets = syntax_assets();
        assert_ne!(
            assets.light.name, assets.dark.name,
            "the light and dark themes must be two different themes"
        );
    }

    /// Both theme names must exist in syntect's defaults, or highlighting would
    /// silently fall back to an empty theme.
    #[test]
    fn both_themes_exist_in_syntect_defaults() {
        let themes = syntect::highlighting::ThemeSet::load_defaults();
        for name in [DARK_SYNTAX_THEME, LIGHT_SYNTAX_THEME] {
            assert!(
                themes.themes.contains_key(name),
                "syntect has no theme {:?}; available: {:?}",
                name,
                themes.themes.keys().collect::<Vec<_>>()
            );
        }
    }

    // --- regressions found while writing the AST renderer ---

    /// `CommonMark` "tight" vs "loose": a list written without blank lines
    /// between its items must not gain any, and one written with them must
    /// keep them. Both directions broke at different points of the rewrite.
    #[test]
    fn a_tight_list_does_not_breathe_and_a_loose_one_does() {
        let tight = rendered("- un\n- deux\n- trois\n");
        let blanks = tight.iter().filter(|l| l.trim().is_empty()).count();
        assert_eq!(
            blanks, 0,
            "a tight list must not gain blank lines: {tight:?}"
        );

        let loose = rendered("- un\n\n- deux\n\n- trois\n");
        let blanks = loose.iter().filter(|l| l.trim().is_empty()).count();
        assert!(blanks >= 2, "a loose list must keep its spacing: {loose:?}");
    }

    /// A list nested inside a tight list must not add spacing of its own.
    #[test]
    fn a_nested_list_inside_a_tight_list_stays_tight() {
        let lines = rendered("- un\n- deux\n  - imbriqué\n- trois\n");
        assert!(
            !lines.iter().any(|l| l.trim().is_empty()),
            "no blank line belongs inside a tight list: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  ") && l.contains("imbriqué")),
            "the nested item must keep its indent: {lines:?}"
        );
    }

    /// `find_heading_row` scrolls the TOC by looking for the entry's text
    /// inside a rendered line. If the renderer ever decorated headings in a way
    /// that broke that `contains`, TOC navigation would silently stop working.
    #[test]
    fn every_toc_entry_can_still_be_found_in_the_rendered_lines() {
        let md = "# Un\n\ntexte\n\n## Deux trois\n\ntexte\n\n##### Cinq\n\ntexte\n";
        let lines = rendered(md);
        for entry in crate::core::toc::extract_toc(md) {
            assert!(
                lines.iter().any(|l| l.contains(&entry.text)),
                "TOC entry {:?} has no rendered line containing it: {:?}",
                entry.text,
                lines
            );
        }
    }

    /// Inline markup must not reach the screen as raw syntax.
    #[test]
    fn inline_markup_is_styled_not_printed() {
        let lines = rendered("A **b** *c* ~~d~~ `e` [f](http://x) end\n");
        let joined = lines.join(" ");
        for raw in ["**", "~~", "`", "](", "http://x"] {
            assert!(
                !joined.contains(raw),
                "raw {raw:?} reached the screen: {joined:?}"
            );
        }
        for word in ["b", "c", "d", "e", "f", "end"] {
            assert!(joined.contains(word), "{word:?} was dropped: {joined:?}");
        }
    }

    /// Column alignment markers are honoured, not just the width.
    #[test]
    fn table_alignment_markers_are_honoured() {
        let md = "| l | c | r |\n|:--|:-:|--:|\n| x | x | x |\n";
        let body = rendered(md)
            .into_iter()
            .find(|l| l.matches('x').count() == 3)
            .expect("body row");
        let cells: Vec<&str> = body.split('│').collect();
        assert_eq!(cells.len(), 3, "expected three cells: {body:?}");
        assert!(cells[0].starts_with('x'), "left column: {:?}", cells[0]);
        assert!(
            cells[2].trim_start().ends_with('x'),
            "right column: {:?}",
            cells[2]
        );
    }

    // #59, symptom 1: headings deeper than #### are printed raw.
    #[test]
    fn h5_and_h6_are_rendered_as_headings_not_raw_text() {
        for (md, title) in [("##### Deep\n", "Deep"), ("###### Deeper\n", "Deeper")] {
            let lines = rendered(md);
            assert!(
                lines.iter().any(|l| l.trim() == title),
                "expected a line holding just {title:?}, got {lines:?}"
            );
            assert!(
                !lines.iter().any(|l| l.contains('#')),
                "the hashes must not reach the screen, got {lines:?}"
            );
        }
    }

    // #59, symptom 2: code blocks have no syntax highlighting.
    #[test]
    fn offline_mode_makes_no_request_at_all() {
        // `--offline` says "never access the network". This backend used to
        // fetch anyway — `core::offline` was not even compiled for it — so the
        // documentation promised something the code did not do. Counting the
        // calls is the only way to show none were made; a URL that fails would
        // pass either way.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let fetch = |_: &str| -> LoadedImage {
            calls.fetch_add(1, Ordering::Relaxed);
            Err("should never be reached".into())
        };

        let result = load_image_with(
            "https://example.com/badge.svg",
            std::path::Path::new("/"),
            true,
            &fetch,
        );

        assert!(result.is_err(), "a remote image cannot load while offline");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "offline mode must not reach the network"
        );
    }

    /// One-pixel PNG. A real image, so a size check that never runs and a
    /// decoder that rejects everything fail for different reasons.
    const ONE_PIXEL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60,
        0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0x7A, 0x5E, 0xAB, 0x3F, 0x00, 0x00, 0x00, 0x00,
        0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    /// Serve `body` once on 127.0.0.1 and return its URL.
    fn serve_png(body: Vec<u8>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(header.as_bytes()).unwrap();
            // The client stops reading at the cap and closes the connection,
            // so writing the rest of the body fails: that is the point, not
            // an error to report.
            let _ = sock.write_all(&body);
        });
        format!("http://127.0.0.1:{port}/x.png")
    }

    #[test]
    fn an_oversized_remote_image_is_refused_for_its_size() {
        // The graphical backends stop at the shared cap. This one used to read
        // the whole body, so a document could pin as much memory as the server
        // sent.
        let url = serve_png(vec![0u8; crate::core::MAX_REMOTE_IMAGE_BYTES as usize + 1]);
        let err = load_image_from_http(&url).unwrap_err().to_string();
        assert!(
            err.to_lowercase().contains("too large"),
            "a body over the cap must be refused for its size, got: {err}"
        );
    }

    #[test]
    fn a_small_remote_png_still_loads() {
        let url = serve_png(ONE_PIXEL_PNG.to_vec());
        let img = load_image_from_http(&url).expect("a 1x1 png is within the cap");
        assert_eq!(img.width(), 1);
        assert_eq!(img.height(), 1);
    }

    #[test]
    fn a_remote_image_is_fetched_when_online() {
        // The other half of the contract: the refusal above is the flag, not a
        // backend that never fetches.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let fetch = |_: &str| -> LoadedImage {
            calls.fetch_add(1, Ordering::Relaxed);
            Err("no network in a test".into())
        };

        let _ = load_image_with(
            "https://example.com/badge.svg",
            std::path::Path::new("/"),
            false,
            &fetch,
        );

        assert_eq!(calls.load(Ordering::Relaxed), 1, "the fetch should be used");
    }

    #[test]
    fn only_a_bare_t_flips_the_theme() {
        // `gui` refuses a modifier on this binding, and the terminal has to
        // agree: Ctrl+T and Alt+T belong to whoever else wants them.
        assert!(is_theme_toggle(KeyCode::Char('t'), KeyModifiers::NONE));
        for modifier in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
        ] {
            assert!(
                !is_theme_toggle(KeyCode::Char('t'), modifier),
                "{modifier:?}+t must not flip the theme"
            );
        }
        assert!(!is_theme_toggle(KeyCode::Char('q'), KeyModifiers::NONE));
    }

    #[test]
    fn an_unlabelled_fence_is_painted_like_a_highlighted_one() {
        // The fallback used to be a bare green with no background, so the most
        // ordinary block of all — a fence with no language — sat unpainted
        // inside a painted frame.
        for code in ["plain text\n", "some code\n"] {
            for lang in ["", "wharrgarbl"] {
                for line in highlight_code(code, lang) {
                    for span in line {
                        assert!(
                            span.style.bg.is_some(),
                            "a {lang:?} fence must be painted like any other"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_help_bar_offers_the_theme_toggle_on_a_standard_terminal() {
        // 80 columns of terminal leave the bar about 48. A fixed string of all
        // six hints is 78, so the toggle used to be clipped away exactly where
        // most people would have looked for it.
        let bar = help_bar(48);
        assert!(
            bar.contains("t: theme"),
            "the theme toggle must survive a standard terminal: {bar:?}"
        );
    }

    #[test]
    fn the_help_bar_drops_whole_hints_and_never_overflows() {
        for columns in 0..100 {
            let bar = help_bar(columns);
            assert!(
                str_width(&bar) <= columns,
                "{columns} columns produced a bar of {}: {bar:?}",
                str_width(&bar)
            );
            // Whole hints only: anything shown must be shown in full.
            for hint in HELP_HINTS {
                let shown = bar.contains(hint);
                let partial = !shown
                    && hint
                        .split_once(':')
                        .is_some_and(|(key, _)| bar.contains(&format!("{key}:")));
                assert!(!partial, "{hint:?} is cut short in {bar:?}");
            }
        }
    }

    #[test]
    fn a_wide_terminal_gets_every_hint() {
        let bar = help_bar(200);
        for hint in HELP_HINTS {
            assert!(bar.contains(hint), "{hint:?} missing from {bar:?}");
        }
    }

    #[test]
    fn a_code_block_paints_a_rectangular_panel_at_the_frame_width() {
        // A syntect theme picks its foregrounds for its own background. Without
        // one painted behind them, `--theme light` is dark text on whatever the
        // terminal happens to be — which on a dark terminal is barely legible.
        //
        // The rectangle is only claimed at the frame's own width, which is what
        // this checks: the lines as built. A viewport narrower than the frame
        // folds them like any other line, and a source line longer than the
        // frame is deliberately left wider rather than truncated. What survives
        // both is the painting, which is the part that matters — see the test
        // below.
        let md = "```rust\nfn main() {\n    let x: u32 = 42;\n}\n```\n";
        let block: Vec<Line<'static>> = markdown_to_lines_with_images(md)
            .into_iter()
            .filter_map(|item| match item {
                ParsedLine::Text(line) => Some(line.line),
                _ => None,
            })
            .filter(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.starts_with('┌') || text.starts_with('│') || text.starts_with('└')
            })
            .collect();
        assert!(
            block.len() >= 5,
            "expected a frame and three code lines, got {}",
            block.len()
        );

        let expected = str_width(CODE_FRAME_BOTTOM);
        for line in &block {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(
                str_width(&text),
                expected,
                "every line of the block must be the frame's width, got {text:?}"
            );
            for span in &line.spans {
                assert!(
                    span.style.bg.is_some(),
                    "every span of the block must be painted, bare one in {text:?}"
                );
            }
        }
    }

    #[test]
    fn code_stays_painted_once_the_lines_are_folded() {
        // The panel is built at the frame's width, but it is drawn through
        // `wrap_line`. Folding must not hand a line back to the terminal's own
        // colours, or a narrow window would undo the legibility the painting is
        // there for.
        let md = "```rust\nfn main() { let a_rather_long_identifier = 42; }\n```\n";
        let block: Vec<Line<'static>> = markdown_to_lines_with_images(md)
            .into_iter()
            .filter_map(|item| match item {
                ParsedLine::Text(line) => Some(line.line),
                _ => None,
            })
            .filter(|line| {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                text.starts_with('│')
            })
            .collect();
        assert!(!block.is_empty(), "expected at least one code line");

        for width in [20, 30, 43] {
            for line in &block {
                let folded = wrap_line(line, width);
                assert!(folded.len() > 1 || line.width() <= width, "expected a fold");
                for piece in folded {
                    for span in piece.spans {
                        assert!(
                            span.content.trim().is_empty() || span.style.bg.is_some(),
                            "a fold at {width} columns lost the painting: {:?}",
                            span.content
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_code_block_is_syntax_highlighted() {
        let md = "```rust\nfn main() { let x: u32 = 1; }\n```\n";
        let used = colours(md);
        assert!(
            used.len() > 3,
            "a highlighted Rust block should use more than a couple of colours, got {used:?}"
        );
    }

    // #59, symptom 3: table cells are not aligned on column width.
    #[test]
    fn table_cells_are_padded_to_the_column_width() {
        let md = "| a | long header |\n|---|---|\n| 1 | 2 |\n";
        let lines: Vec<String> = rendered(md)
            .into_iter()
            .filter(|l| l.contains('1') || l.contains("long header"))
            .collect();
        assert!(
            lines.len() >= 2,
            "expected header and body rows, got {lines:?}"
        );
        // Deliberately not trimmed: the trailing padding *is* the alignment.
        let widths: std::collections::BTreeSet<usize> =
            lines.iter().map(|l| l.chars().count()).collect();
        assert_eq!(
            widths.len(),
            1,
            "every row of a table must be the same width once padded, got {lines:?}"
        );
    }

    // #59, symptom 4: footnotes are not rendered — the raw `[^1]` and `[^1]:`
    // markers reach the screen instead of being turned into a reference and a
    // note section.
    #[test]
    fn footnotes_are_rendered() {
        let md = "Some text[^1].\n\n[^1]: The note itself.\n";
        let lines = rendered(md);
        assert!(
            lines.iter().any(|l| l.contains("The note itself")),
            "the footnote body must appear, got {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("[^1]")),
            "the raw footnote syntax must not reach the screen, got {lines:?}"
        );
    }
}
